//! Privileged `$XDG_RUNTIME_DIR/tema-eis.sock` (`0600`) control protocol and listener.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{
            fs::PermissionsExt,
            net::{UnixListener, UnixStream},
        },
    },
    path::PathBuf,
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
};

use {
    serde::{Deserialize, Serialize},
    tema_ipc::{encode_line, LineBuffer},
};

use crate::{
    io_uring::{
        model::IoUringAction,
        ring::{AcceptCompleted, RecvmsgCompleted, RingId, SendmsgCompleted},
    },
    runner::{Dispatcher, Model, ModelAction, Redispatcher},
    seats::{self, SeatId},
    state::State,
};

use super::{
    client::{EisClient, EisClientId},
    BarrierSpec, EisSessionMode,
};

/// Maximum concurrent control connections accepted on `tema-eis.sock`.
const MAX_CONNECTIONS: usize = 64;

/// Default privileged EIS control socket path (`$XDG_RUNTIME_DIR/tema-eis.sock`).
pub fn default_socket_path() -> PathBuf {
    let runtime = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|dir| !dir.is_empty())
        .unwrap_or_else(|| "/tmp".to_string());
    PathBuf::from(runtime).join("tema-eis.sock")
}

/// Newline-delimited JSON control requests sent to `tema-eis.sock`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum EisControlRequest {
    CreateSession { mode: EisSessionMode, pointer: bool, keyboard: bool, transient_seat: bool },
    SetBarriers { session_id: u64, barriers: Vec<BarrierSpec> },
    EnableCapture { session_id: u64 },
    DisableCapture { session_id: u64 },
    ReleaseCapture { session_id: u64, cursor_pos: Option<(f64, f64)> },
    CloseSession { session_id: u64 },
}

/// Newline-delimited JSON replies and server-pushed capture events on `tema-eis.sock`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum EisControlReply {
    SessionCreated {
        session_id: u64,
    },
    BarriersSet {
        failed_barriers: Vec<u32>,
    },
    Ok,
    Error {
        message: String,
    },
    /// Server-pushed event when a barrier triggers capture on a Receiver session.
    CaptureActivated {
        session_id: u64,
        barrier_id: u32,
        activation_id: u32,
        cursor_pos: (f64, f64),
    },
    /// Server-pushed event when capture ends (escape key, lock, disconnect, or release).
    CaptureDeactivated {
        session_id: u64,
        activation_id: u32,
    },
}

#[derive(Debug)]
pub(crate) struct EisBindError {
    path: PathBuf,
    source: io::Error,
}

impl std::fmt::Display for EisBindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "bind EIS control socket {}: {}", self.path.display(), self.source)
    }
}

impl std::error::Error for EisBindError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

#[derive(Debug)]
pub(crate) enum EisControlServerAction {
    Start,
    NewConnection { fd: RawFd },
    RearmAccept,
    ConnectionClosed { id: EisControlConnId },
    Stop,
}

impl ModelAction for EisControlServerAction {}

/// Listener model for `$XDG_RUNTIME_DIR/tema-eis.sock`.
pub(crate) struct EisControlServer {
    listener: UnixListener,
    path: PathBuf,
    accept_op_id: Option<RingId>,
    accepting: bool,
    unlinked: bool,
    connections: BTreeSet<EisControlConnId>,
    next_id: u64,
    limit_warned: bool,
}

impl EisControlServer {
    pub(crate) fn new() -> Result<Box<Self>, EisBindError> {
        Self::bind(default_socket_path()).map(Box::new)
    }

    pub(crate) fn bind(path: impl Into<PathBuf>) -> Result<Self, EisBindError> {
        let path = path.into();
        if let Err(error) = std::fs::remove_file(&path) {
            if error.kind() != io::ErrorKind::NotFound {
                log::warn!("could not remove stale EIS control socket {}: {error}", path.display());
            }
        }
        let listener = UnixListener::bind(&path)
            .map_err(|source| EisBindError { path: path.clone(), source })?;
        if let Err(source) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        {
            let _ = std::fs::remove_file(&path);
            return Err(EisBindError { path, source });
        }
        log::info!("Listening on EIS control socket {}", path.display());
        Ok(Self {
            listener,
            path,
            accept_op_id: None,
            accepting: true,
            unlinked: false,
            connections: BTreeSet::new(),
            next_id: 1,
            limit_warned: false,
        })
    }

    fn dispatch_accept(&mut self, dispatcher: &mut Dispatcher) {
        if !self.accepting || self.accept_op_id.is_some() {
            return;
        }
        let accept_op_id = RingId::fresh();
        self.accept_op_id = Some(accept_op_id);
        dispatcher.dispatch(IoUringAction::Accept {
            id: Some(accept_op_id),
            fd: self.listener.as_raw_fd(),
            dispatch_to: Redispatcher::to::<Self>(|result| match result {
                Ok(AcceptCompleted { new_client, fd: _ }) => {
                    EisControlServerAction::NewConnection { fd: new_client }
                }
                Err(error) => {
                    log::error!("eis control accept failed: {error}");
                    EisControlServerAction::RearmAccept
                }
            }),
        });
    }

    fn connection_limit_reached(&mut self) -> bool {
        if self.connections.len() < MAX_CONNECTIONS {
            self.limit_warned = false;
            return false;
        }
        if !self.limit_warned {
            log::warn!(
                "eis control connection limit of {MAX_CONNECTIONS} reached, closing new connections"
            );
            self.limit_warned = true;
        }
        true
    }

    fn stop(&mut self, dispatcher: &mut Dispatcher) {
        self.accepting = false;
        if let Some(accept_op_id) = self.accept_op_id.take() {
            dispatcher.dispatch(IoUringAction::Cancel { target: accept_op_id });
        }
        for id in self.connections.iter().copied().collect::<Vec<_>>() {
            self.connections.remove(&id);
            dispatcher.stop_model(id);
        }
        self.unlink_socket();
    }

    fn unlink_socket(&mut self) {
        if self.unlinked {
            return;
        }
        self.unlinked = true;
        if let Err(error) = std::fs::remove_file(&self.path) {
            if error.kind() != io::ErrorKind::NotFound {
                log::warn!("could not unlink EIS control socket {}: {error}", self.path.display());
            }
        }
    }
}

impl Drop for EisControlServer {
    fn drop(&mut self) {
        self.unlink_socket();
    }
}

impl Model for EisControlServer {
    type State = State;
    type Action = EisControlServerAction;

    const START: Option<Self::Action> = Some(EisControlServerAction::Start);
    const STOP: Option<Self::Action> = Some(EisControlServerAction::Stop);

    fn process(
        &mut self,
        _state: &mut State,
        action: EisControlServerAction,
        dispatcher: &mut Dispatcher,
    ) -> std::result::Result<(), crate::runner::ModelFailure> {
        match action {
            EisControlServerAction::Start => self.dispatch_accept(dispatcher),
            EisControlServerAction::RearmAccept => {
                self.accept_op_id = None;
                self.dispatch_accept(dispatcher);
            }
            EisControlServerAction::NewConnection { fd } => {
                self.accept_op_id = None;
                let fd = adopt_fd(fd);
                if !self.accepting {
                    return Ok(());
                }
                self.dispatch_accept(dispatcher);
                if self.connection_limit_reached() {
                    return Ok(());
                }
                let id = EisControlConnId::from(self.next_id);
                self.next_id += 1;
                self.connections.insert(id);
                dispatcher.start_model(id, EisControlConn::new(id, fd));
            }
            EisControlServerAction::ConnectionClosed { id } => {
                if self.connections.remove(&id) {
                    dispatcher.stop_model(id);
                }
                if self.connections.len() < MAX_CONNECTIONS {
                    self.limit_warned = false;
                }
            }
            EisControlServerAction::Stop => self.stop(dispatcher),
        }
        Ok(())
    }
}

fn adopt_fd(fd: RawFd) -> OwnedFd {
    // SAFETY: the accept completion transferred ownership of this descriptor.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

model_instance_id!(pub(crate) EisControlConnId => EisControlConn);

struct OutgoingReply {
    bytes: Box<[u8]>,
    fds: Vec<Rc<OwnedFd>>,
}

#[derive(Debug)]
pub(crate) enum EisControlConnAction {
    Start,
    Received(std::io::Result<RecvmsgCompleted>),
    Sent(std::io::Result<SendmsgCompleted>),
    SendReply(EisControlReply),
    SessionClosed { session_id: u64 },
    Stop,
}

impl ModelAction for EisControlConnAction {}

fn next_session_id() -> u64 {
    static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);
    NEXT_SESSION_ID.fetch_add(1, Relaxed)
}

/// One client connection on `tema-eis.sock`.
pub(crate) struct EisControlConn {
    id: EisControlConnId,
    fd: OwnedFd,
    lines: LineBuffer,
    recvmsg_op_id: Option<RingId>,
    send_in_flight: bool,
    outgoing: VecDeque<OutgoingReply>,
    sessions: BTreeMap<u64, EisClientId>,
    closing: bool,
}

impl EisControlConn {
    pub(crate) fn new(id: EisControlConnId, fd: OwnedFd) -> Self {
        Self {
            id,
            fd,
            lines: LineBuffer::default(),
            recvmsg_op_id: None,
            send_in_flight: false,
            outgoing: VecDeque::new(),
            sessions: BTreeMap::new(),
            closing: false,
        }
    }

    fn arm_recv(&mut self, dispatcher: &mut Dispatcher) {
        if self.closing || self.recvmsg_op_id.is_some() {
            return;
        }
        let recvmsg_op_id = RingId::fresh();
        self.recvmsg_op_id = Some(recvmsg_op_id);
        dispatcher.dispatch(IoUringAction::Recvmsg {
            id: Some(recvmsg_op_id),
            fd: self.fd.as_raw_fd(),
            dispatch_to: Redispatcher::to_instance(self.id, EisControlConnAction::Received),
        });
    }

    fn enqueue_reply(
        &mut self,
        reply: &EisControlReply,
        fds: Vec<Rc<OwnedFd>>,
        dispatcher: &mut Dispatcher,
    ) {
        if self.closing {
            return;
        }
        let outgoing = OutgoingReply { bytes: encode_line(reply).into_boxed_slice(), fds };
        if self.send_in_flight {
            self.outgoing.push_back(outgoing);
        } else {
            self.submit_send(outgoing, dispatcher);
        }
    }

    fn submit_send(&mut self, outgoing: OutgoingReply, dispatcher: &mut Dispatcher) {
        self.send_in_flight = true;
        dispatcher.dispatch(IoUringAction::Sendmsg {
            id: None,
            fd: self.fd.as_raw_fd(),
            buffer: outgoing.bytes,
            fds: outgoing.fds,
            dispatch_to: Redispatcher::to_instance(self.id, EisControlConnAction::Sent),
        });
    }

    fn ingest(&mut self, state: &mut State, bytes: &[u8], dispatcher: &mut Dispatcher) -> bool {
        self.lines.push(bytes);
        loop {
            match self.lines.next_line() {
                Ok(None) => return true,
                Ok(Some(line)) => self.handle_line(state, &line, dispatcher),
                Err(error) => {
                    log::warn!("eis control connection {:?} closed: {error}", self.id);
                    return false;
                }
            }
        }
    }

    fn handle_line(&mut self, state: &mut State, line: &str, dispatcher: &mut Dispatcher) {
        let req = match serde_json::from_str::<EisControlRequest>(line) {
            Ok(req) => req,
            Err(error) => {
                let reply = EisControlReply::Error { message: format!("invalid request: {error}") };
                self.enqueue_reply(&reply, Vec::new(), dispatcher);
                return;
            }
        };
        match req {
            EisControlRequest::CreateSession { mode, pointer, keyboard, transient_seat } => {
                self.handle_create_session(
                    state,
                    mode,
                    pointer,
                    keyboard,
                    transient_seat,
                    dispatcher,
                );
            }
            EisControlRequest::CloseSession { session_id } => {
                self.handle_close_session(state, session_id, dispatcher);
            }
            EisControlRequest::SetBarriers { session_id, barriers } => {
                let reply = if !self.sessions.contains_key(&session_id) {
                    EisControlReply::Error { message: format!("unknown EIS session {session_id}") }
                } else {
                    match crate::eis::barriers::set_barriers(state, session_id, &barriers) {
                        Ok(failed_barriers) => EisControlReply::BarriersSet { failed_barriers },
                        Err(message) => EisControlReply::Error { message },
                    }
                };
                self.enqueue_reply(&reply, Vec::new(), dispatcher);
            }
            EisControlRequest::EnableCapture { session_id } => {
                let reply = if !self.sessions.contains_key(&session_id) {
                    EisControlReply::Error { message: format!("unknown EIS session {session_id}") }
                } else {
                    match crate::eis::barriers::enable_capture(state, session_id) {
                        Ok(()) => EisControlReply::Ok,
                        Err(message) => EisControlReply::Error { message },
                    }
                };
                self.enqueue_reply(&reply, Vec::new(), dispatcher);
            }
            EisControlRequest::DisableCapture { session_id } => {
                if !self.sessions.contains_key(&session_id) {
                    let reply = EisControlReply::Error {
                        message: format!("unknown EIS session {session_id}"),
                    };
                    self.enqueue_reply(&reply, Vec::new(), dispatcher);
                } else if let Err(message) =
                    crate::eis::barriers::disable_capture(state, session_id, dispatcher)
                {
                    let reply = EisControlReply::Error { message };
                    self.enqueue_reply(&reply, Vec::new(), dispatcher);
                } else {
                    // Dispatch via the model queue so any CaptureDeactivated queued by
                    // disable_capture/release_capture is sent before Ok.
                    dispatcher
                        .dispatch_to(self.id, EisControlConnAction::SendReply(EisControlReply::Ok));
                }
            }
            EisControlRequest::ReleaseCapture { session_id, cursor_pos } => {
                if !self.sessions.contains_key(&session_id) {
                    let reply = EisControlReply::Error {
                        message: format!("unknown EIS session {session_id}"),
                    };
                    self.enqueue_reply(&reply, Vec::new(), dispatcher);
                } else if !crate::eis::barriers::is_receiver_session(state, session_id) {
                    let reply = EisControlReply::Error {
                        message: format!("EIS session {session_id} is not a receiver"),
                    };
                    self.enqueue_reply(&reply, Vec::new(), dispatcher);
                } else if cursor_pos.is_some_and(|(x, y)| !x.is_finite() || !y.is_finite()) {
                    let reply =
                        EisControlReply::Error { message: "non-finite cursor_pos".to_string() };
                    self.enqueue_reply(&reply, Vec::new(), dispatcher);
                } else {
                    crate::eis::barriers::release_capture(
                        state, session_id, cursor_pos, dispatcher,
                    );
                    // Dispatch via the model queue so CaptureDeactivated is sent before Ok.
                    dispatcher
                        .dispatch_to(self.id, EisControlConnAction::SendReply(EisControlReply::Ok));
                }
            }
        }
    }

    fn handle_create_session(
        &mut self,
        state: &mut State,
        mode: EisSessionMode,
        pointer: bool,
        keyboard: bool,
        transient_seat: bool,
        dispatcher: &mut Dispatcher,
    ) {
        let session_id = next_session_id();
        let seat_id = if transient_seat {
            match seats::create_eis_transient_seat(state, dispatcher, session_id) {
                Ok(seat_id) => seat_id,
                Err(err) => {
                    let reply = EisControlReply::Error {
                        message: format!("cannot create EIS transient seat: {err:?}"),
                    };
                    self.enqueue_reply(&reply, Vec::new(), dispatcher);
                    return;
                }
            }
        } else {
            SeatId::SEAT0
        };

        let (server_stream, client_stream) = match UnixStream::pair() {
            Ok(pair) => pair,
            Err(err) => {
                if transient_seat {
                    seats::remove_eis_transient_seat(state, dispatcher, seat_id);
                }
                let reply = EisControlReply::Error { message: format!("socketpair failed: {err}") };
                self.enqueue_reply(&reply, Vec::new(), dispatcher);
                return;
            }
        };

        if let Err(err) = client_stream.set_nonblocking(true) {
            if transient_seat {
                seats::remove_eis_transient_seat(state, dispatcher, seat_id);
            }
            let reply =
                EisControlReply::Error { message: format!("set_nonblocking failed: {err}") };
            self.enqueue_reply(&reply, Vec::new(), dispatcher);
            return;
        }

        let client_id = EisClientId::from(session_id);
        let eis_client = match EisClient::new(
            client_id,
            session_id,
            self.id,
            mode,
            pointer,
            keyboard,
            seat_id,
            transient_seat,
            server_stream,
        ) {
            Ok(client) => client,
            Err(err) => {
                if transient_seat {
                    seats::remove_eis_transient_seat(state, dispatcher, seat_id);
                }
                let reply = EisControlReply::Error {
                    message: format!("failed to create EIS client: {err}"),
                };
                self.enqueue_reply(&reply, Vec::new(), dispatcher);
                return;
            }
        };

        self.sessions.insert(session_id, client_id);
        crate::eis::barriers::register_session(
            state, session_id, self.id, client_id, seat_id, mode,
        );
        dispatcher.start_model(client_id, eis_client);
        let peer_fd = Rc::new(OwnedFd::from(client_stream));
        self.enqueue_reply(
            &EisControlReply::SessionCreated { session_id },
            vec![peer_fd],
            dispatcher,
        );
    }

    fn handle_close_session(
        &mut self,
        state: &mut State,
        session_id: u64,
        dispatcher: &mut Dispatcher,
    ) {
        let reply = if let Some(client_id) = self.sessions.remove(&session_id) {
            crate::eis::barriers::unregister_session(state, session_id, dispatcher);
            dispatcher.stop_model(client_id);
            EisControlReply::Ok
        } else {
            EisControlReply::Error { message: format!("unknown EIS session {session_id}") }
        };
        self.enqueue_reply(&reply, Vec::new(), dispatcher);
    }

    fn close(&mut self, state: &mut State, dispatcher: &mut Dispatcher) {
        let notify = !self.closing;
        self.halt(state, dispatcher);
        if notify {
            dispatcher.dispatch(EisControlServerAction::ConnectionClosed { id: self.id });
        }
    }

    fn halt(&mut self, state: &mut State, dispatcher: &mut Dispatcher) {
        self.closing = true;
        self.outgoing.clear();
        self.send_in_flight = false;
        if let Some(recvmsg_op_id) = self.recvmsg_op_id.take() {
            dispatcher.dispatch(IoUringAction::Cancel { target: recvmsg_op_id });
        }
        for (session_id, client_id) in std::mem::take(&mut self.sessions) {
            crate::eis::barriers::unregister_session(state, session_id, dispatcher);
            dispatcher.stop_model(client_id);
        }
    }
}

impl Model for EisControlConn {
    type State = State;
    type Action = EisControlConnAction;

    const START: Option<Self::Action> = Some(EisControlConnAction::Start);
    const STOP: Option<Self::Action> = Some(EisControlConnAction::Stop);

    fn process(
        &mut self,
        state: &mut State,
        action: Self::Action,
        dispatcher: &mut Dispatcher,
    ) -> std::result::Result<(), crate::runner::ModelFailure> {
        match action {
            EisControlConnAction::Start => self.arm_recv(dispatcher),
            EisControlConnAction::Received(result) => {
                self.recvmsg_op_id = None;
                if self.closing {
                    return Ok(());
                }
                let completed = match result {
                    Ok(completed) => completed,
                    Err(error) => {
                        log::warn!("eis control connection {:?} recv failed: {error}", self.id);
                        self.close(state, dispatcher);
                        return Ok(());
                    }
                };
                if completed.buffer.is_empty() {
                    log::debug!("eis control connection {:?} closed", self.id);
                    self.close(state, dispatcher);
                    return Ok(());
                }
                if !self.ingest(state, &completed.buffer, dispatcher) {
                    self.close(state, dispatcher);
                    return Ok(());
                }
                self.arm_recv(dispatcher);
            }
            EisControlConnAction::Sent(result) => {
                self.send_in_flight = false;
                if self.closing {
                    return Ok(());
                }
                if let Err(error) = result {
                    log::warn!("eis control connection {:?} send failed: {error}", self.id);
                    self.close(state, dispatcher);
                    return Ok(());
                }
                if let Some(outgoing) = self.outgoing.pop_front() {
                    self.submit_send(outgoing, dispatcher);
                }
            }
            EisControlConnAction::SendReply(reply) => {
                self.enqueue_reply(&reply, Vec::new(), dispatcher);
            }
            EisControlConnAction::SessionClosed { session_id } => {
                self.sessions.remove(&session_id);
                crate::eis::barriers::unregister_session(state, session_id, dispatcher);
            }
            EisControlConnAction::Stop => self.halt(state, dispatcher),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        io::Write,
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
            unix::{fs::PermissionsExt, net::UnixStream},
        },
        path::PathBuf,
        rc::Rc,
        sync::atomic::{AtomicU64, Ordering::Relaxed},
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    use reis::{
        ei,
        event::{EiEvent, EiEventConverter},
        handshake::EiHandshaker,
        request::DeviceCapability,
        PendingRequestResult,
    };

    use {
        super::*,
        crate::{
            io_uring::model::IoUringState,
            runner::{Model, ModelAction, Runner, ShutdownReason},
            test_support::{state_for_tests, test_output_drm0_wh},
        },
    };

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "tema-eis-test-{}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Relaxed),
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn assert_json_round_trip<T>(value: &T, expected_json: &str)
    where
        T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
    {
        let serialized = serde_json::to_string(value).unwrap();
        assert_eq!(serialized, expected_json);
        let parsed: T = serde_json::from_str(&serialized).unwrap();
        assert_eq!(&parsed, value);
    }

    #[test]
    fn request_variants_round_trip_json() {
        assert_json_round_trip(
            &EisControlRequest::CreateSession {
                mode: EisSessionMode::Sender,
                pointer: true,
                keyboard: false,
                transient_seat: true,
            },
            r#"{"cmd":"create_session","mode":"sender","pointer":true,"keyboard":false,"transient_seat":true}"#,
        );
        assert_json_round_trip(
            &EisControlRequest::SetBarriers {
                session_id: 7,
                barriers: vec![BarrierSpec { id: 1, x1: 0, y1: 0, x2: 0, y2: 1080 }],
            },
            r#"{"cmd":"set_barriers","session_id":7,"barriers":[{"id":1,"x1":0,"y1":0,"x2":0,"y2":1080}]}"#,
        );
        assert_json_round_trip(
            &EisControlRequest::EnableCapture { session_id: 7 },
            r#"{"cmd":"enable_capture","session_id":7}"#,
        );
        assert_json_round_trip(
            &EisControlRequest::DisableCapture { session_id: 7 },
            r#"{"cmd":"disable_capture","session_id":7}"#,
        );
        assert_json_round_trip(
            &EisControlRequest::ReleaseCapture { session_id: 7, cursor_pos: Some((12.5, 34.0)) },
            r#"{"cmd":"release_capture","session_id":7,"cursor_pos":[12.5,34.0]}"#,
        );
        assert_json_round_trip(
            &EisControlRequest::ReleaseCapture { session_id: 7, cursor_pos: None },
            r#"{"cmd":"release_capture","session_id":7,"cursor_pos":null}"#,
        );
        assert_json_round_trip(
            &EisControlRequest::CloseSession { session_id: 7 },
            r#"{"cmd":"close_session","session_id":7}"#,
        );
    }

    #[test]
    fn reply_variants_round_trip_json() {
        assert_json_round_trip(
            &EisControlReply::SessionCreated { session_id: 9 },
            r#"{"reply":"session_created","session_id":9}"#,
        );
        assert_json_round_trip(
            &EisControlReply::BarriersSet { failed_barriers: vec![2, 5] },
            r#"{"reply":"barriers_set","failed_barriers":[2,5]}"#,
        );
        assert_json_round_trip(&EisControlReply::Ok, r#"{"reply":"ok"}"#);
        assert_json_round_trip(
            &EisControlReply::Error { message: "boom".into() },
            r#"{"reply":"error","message":"boom"}"#,
        );
        assert_json_round_trip(
            &EisControlReply::CaptureActivated {
                session_id: 3,
                barrier_id: 1,
                activation_id: 5,
                cursor_pos: (1919.5, 500.0),
            },
            r#"{"reply":"capture_activated","session_id":3,"barrier_id":1,"activation_id":5,"cursor_pos":[1919.5,500.0]}"#,
        );
        assert_json_round_trip(
            &EisControlReply::CaptureDeactivated { session_id: 3, activation_id: 5 },
            r#"{"reply":"capture_deactivated","session_id":3,"activation_id":5}"#,
        );
    }

    #[test]
    fn server_binds_with_0600_and_unlinks_on_drop() {
        let dir = TempDir::new();
        let sock = dir.path.join("tema-eis.sock");
        {
            let server = EisControlServer::bind(&sock).unwrap();
            let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            drop(server);
        }
        assert!(!sock.exists());
    }

    #[test]
    fn conn_queues_replies_and_closes_on_eof() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let (a, _b) = UnixStream::pair().unwrap();
        let fd: OwnedFd = a.into();
        let raw_fd = fd.as_raw_fd();
        let mut conn = EisControlConn::new(EisControlConnId::from(1), fd);

        conn.process(&mut state, EisControlConnAction::Start, &mut dispatcher)
            .unwrap();
        assert!(dispatcher.test_has_queued_action::<IoUringAction>(|action| matches!(
            action,
            IoUringAction::Recvmsg { fd, .. } if *fd == raw_fd
        )));

        let req = encode_line(&EisControlRequest::EnableCapture { session_id: 1 });
        conn.process(
            &mut state,
            EisControlConnAction::Received(Ok(RecvmsgCompleted {
                fd: raw_fd,
                buffer: req.into_boxed_slice(),
                fds: Vec::new(),
            })),
            &mut dispatcher,
        )
        .unwrap();
        assert!(conn.send_in_flight);

        // Second reply while the first send is in flight stays queued until Sent arrives.
        conn.process(
            &mut state,
            EisControlConnAction::SendReply(EisControlReply::Ok),
            &mut dispatcher,
        )
        .unwrap();
        assert_eq!(conn.outgoing.len(), 1);

        conn.process(
            &mut state,
            EisControlConnAction::Sent(Ok(SendmsgCompleted { fd: raw_fd })),
            &mut dispatcher,
        )
        .unwrap();
        assert!(conn.send_in_flight);
        assert!(conn.outgoing.is_empty());

        // Empty Recvmsg buffer indicates EOF.
        conn.process(
            &mut state,
            EisControlConnAction::Received(Ok(RecvmsgCompleted {
                fd: raw_fd,
                buffer: Box::new([]),
                fds: Vec::new(),
            })),
            &mut dispatcher,
        )
        .unwrap();
        assert!(conn.closing);
        assert!(dispatcher.test_has_queued_action::<EisControlServerAction>(|action| matches!(
            action,
            EisControlServerAction::ConnectionClosed { id } if *id == EisControlConnId::from(1)
        )));
    }

    #[test]
    fn create_session_spawns_eis_client_with_fd_and_close_stops_it() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let (a, _b) = UnixStream::pair().unwrap();
        let fd: OwnedFd = a.into();
        let raw_fd = fd.as_raw_fd();
        let mut conn = EisControlConn::new(EisControlConnId::from(7), fd);

        conn.process(&mut state, EisControlConnAction::Start, &mut dispatcher)
            .unwrap();

        let req = encode_line(&EisControlRequest::CreateSession {
            mode: EisSessionMode::Sender,
            pointer: true,
            keyboard: true,
            transient_seat: true,
        });
        conn.process(
            &mut state,
            EisControlConnAction::Received(Ok(RecvmsgCompleted {
                fd: raw_fd,
                buffer: req.into_boxed_slice(),
                fds: Vec::new(),
            })),
            &mut dispatcher,
        )
        .unwrap();

        assert_eq!(conn.sessions.len(), 1);
        let session_id = *conn.sessions.keys().next().unwrap();
        assert_eq!(state.seats.transient_count(), 1);
        assert!(dispatcher.test_has_queued_action::<IoUringAction>(|action| matches!(
            action,
            IoUringAction::Sendmsg { fd, fds, buffer, .. }
                if *fd == raw_fd
                    && fds.len() == 1
                    && serde_json::from_slice::<EisControlReply>(buffer).ok()
                        == Some(EisControlReply::SessionCreated { session_id })
        )));

        // Drain Sent so next reply submits immediately.
        conn.process(
            &mut state,
            EisControlConnAction::Sent(Ok(SendmsgCompleted { fd: raw_fd })),
            &mut dispatcher,
        )
        .unwrap();

        // CloseSession removes session and replies Ok.
        let close_req = encode_line(&EisControlRequest::CloseSession { session_id });
        conn.process(
            &mut state,
            EisControlConnAction::Received(Ok(RecvmsgCompleted {
                fd: raw_fd,
                buffer: close_req.into_boxed_slice(),
                fds: Vec::new(),
            })),
            &mut dispatcher,
        )
        .unwrap();
        assert!(conn.sessions.is_empty());
        assert!(dispatcher.test_has_queued_action::<IoUringAction>(|action| matches!(
            action,
            IoUringAction::Sendmsg { fd, fds, buffer, .. }
                if *fd == raw_fd
                    && fds.is_empty()
                    && serde_json::from_slice::<EisControlReply>(buffer).ok()
                        == Some(EisControlReply::Ok)
        )));
    }

    #[test]
    fn control_conn_eof_stops_all_owned_sessions() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let (a, _b) = UnixStream::pair().unwrap();
        let fd: OwnedFd = a.into();
        let raw_fd = fd.as_raw_fd();
        let mut conn = EisControlConn::new(EisControlConnId::from(8), fd);

        let req = encode_line(&EisControlRequest::CreateSession {
            mode: EisSessionMode::Receiver,
            pointer: true,
            keyboard: false,
            transient_seat: false,
        });
        conn.process(
            &mut state,
            EisControlConnAction::Received(Ok(RecvmsgCompleted {
                fd: raw_fd,
                buffer: req.into_boxed_slice(),
                fds: Vec::new(),
            })),
            &mut dispatcher,
        )
        .unwrap();
        assert_eq!(conn.sessions.len(), 1);

        conn.process(
            &mut state,
            EisControlConnAction::Received(Ok(RecvmsgCompleted {
                fd: raw_fd,
                buffer: Box::new([]),
                fds: Vec::new(),
            })),
            &mut dispatcher,
        )
        .unwrap();
        assert!(conn.closing);
        assert!(conn.sessions.is_empty());
    }

    #[test]
    fn control_barrier_commands_wire_into_state_and_release_capture() {
        let mut state = state_for_tests();
        state.insert_output(crate::test_support::test_output_drm0_wh(1920, 1080));
        let mut dispatcher = Dispatcher::default();
        let (a, _b) = UnixStream::pair().unwrap();
        let fd: OwnedFd = a.into();
        let raw_fd = fd.as_raw_fd();
        let mut conn = EisControlConn::new(EisControlConnId::from(9), fd);

        let create = encode_line(&EisControlRequest::CreateSession {
            mode: EisSessionMode::Receiver,
            pointer: true,
            keyboard: true,
            transient_seat: false,
        });
        conn.process(
            &mut state,
            EisControlConnAction::Received(Ok(RecvmsgCompleted {
                fd: raw_fd,
                buffer: create.into_boxed_slice(),
                fds: Vec::new(),
            })),
            &mut dispatcher,
        )
        .unwrap();
        conn.process(
            &mut state,
            EisControlConnAction::Sent(Ok(SendmsgCompleted { fd: raw_fd })),
            &mut dispatcher,
        )
        .unwrap();
        let session_id = *conn.sessions.keys().next().unwrap();

        let set_barriers = encode_line(&EisControlRequest::SetBarriers {
            session_id,
            barriers: vec![BarrierSpec { id: 1, x1: 0, y1: 0, x2: 0, y2: 1080 }],
        });
        conn.process(
            &mut state,
            EisControlConnAction::Received(Ok(RecvmsgCompleted {
                fd: raw_fd,
                buffer: set_barriers.into_boxed_slice(),
                fds: Vec::new(),
            })),
            &mut dispatcher,
        )
        .unwrap();
        conn.process(
            &mut state,
            EisControlConnAction::Sent(Ok(SendmsgCompleted { fd: raw_fd })),
            &mut dispatcher,
        )
        .unwrap();

        let enable = encode_line(&EisControlRequest::EnableCapture { session_id });
        conn.process(
            &mut state,
            EisControlConnAction::Received(Ok(RecvmsgCompleted {
                fd: raw_fd,
                buffer: enable.into_boxed_slice(),
                fds: Vec::new(),
            })),
            &mut dispatcher,
        )
        .unwrap();
        conn.process(
            &mut state,
            EisControlConnAction::Sent(Ok(SendmsgCompleted { fd: raw_fd })),
            &mut dispatcher,
        )
        .unwrap();

        state.seats[SeatId::SEAT0].pointer_pos = (5.0, 400.0);
        crate::seat::handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            SeatId::SEAT0,
            -10.0,
            0.0,
            -10.0,
            0.0,
            1,
            1000,
        );
        assert!(crate::eis::barriers::is_capturing(&state, SeatId::SEAT0));
        let _ = dispatcher.test_take_actions_for::<EisControlConnAction, _>(conn.id);

        let release = encode_line(&EisControlRequest::ReleaseCapture {
            session_id,
            cursor_pos: Some((150.0, 250.0)),
        });
        conn.process(
            &mut state,
            EisControlConnAction::Received(Ok(RecvmsgCompleted {
                fd: raw_fd,
                buffer: release.into_boxed_slice(),
                fds: Vec::new(),
            })),
            &mut dispatcher,
        )
        .unwrap();
        assert!(!crate::eis::barriers::is_capturing(&state, SeatId::SEAT0));
        assert_eq!(state.seats[SeatId::SEAT0].pointer_position(), (150.0, 250.0));
        let actions = dispatcher.test_take_actions_for::<EisControlConnAction, _>(conn.id);
        assert_eq!(actions.len(), 2);
        assert!(matches!(
            &actions[0],
            EisControlConnAction::SendReply(EisControlReply::CaptureDeactivated {
                session_id: sid,
                ..
            }) if *sid == session_id
        ));
        assert!(matches!(&actions[1], EisControlConnAction::SendReply(EisControlReply::Ok)));

        // Re-trigger capture and verify DisableCapture also queues CaptureDeactivated before Ok.
        state.seats[SeatId::SEAT0].pointer_pos = (5.0, 400.0);
        crate::seat::handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            SeatId::SEAT0,
            -10.0,
            0.0,
            -10.0,
            0.0,
            2,
            2000,
        );
        assert!(crate::eis::barriers::is_capturing(&state, SeatId::SEAT0));
        let _ = dispatcher.test_take_actions_for::<EisControlConnAction, _>(conn.id);

        let disable = encode_line(&EisControlRequest::DisableCapture { session_id });
        conn.process(
            &mut state,
            EisControlConnAction::Received(Ok(RecvmsgCompleted {
                fd: raw_fd,
                buffer: disable.into_boxed_slice(),
                fds: Vec::new(),
            })),
            &mut dispatcher,
        )
        .unwrap();
        assert!(!crate::eis::barriers::is_capturing(&state, SeatId::SEAT0));
        let actions = dispatcher.test_take_actions_for::<EisControlConnAction, _>(conn.id);
        assert_eq!(actions.len(), 2);
        assert!(matches!(
            &actions[0],
            EisControlConnAction::SendReply(EisControlReply::CaptureDeactivated {
                session_id: sid,
                ..
            }) if *sid == session_id
        ));
        assert!(matches!(&actions[1], EisControlConnAction::SendReply(EisControlReply::Ok)));
    }

    #[test]
    fn control_set_barriers_returns_barriers_set_with_failed_ids() {
        let mut state = state_for_tests();
        state.insert_output(crate::test_support::test_output_drm0_wh(1920, 1080));
        let mut dispatcher = Dispatcher::default();
        let (a, _b) = UnixStream::pair().unwrap();
        let fd: OwnedFd = a.into();
        let raw_fd = fd.as_raw_fd();
        let mut conn = EisControlConn::new(EisControlConnId::from(10), fd);

        let create = encode_line(&EisControlRequest::CreateSession {
            mode: EisSessionMode::Receiver,
            pointer: true,
            keyboard: true,
            transient_seat: false,
        });
        conn.process(
            &mut state,
            EisControlConnAction::Received(Ok(RecvmsgCompleted {
                fd: raw_fd,
                buffer: create.into_boxed_slice(),
                fds: Vec::new(),
            })),
            &mut dispatcher,
        )
        .unwrap();
        conn.process(
            &mut state,
            EisControlConnAction::Sent(Ok(SendmsgCompleted { fd: raw_fd })),
            &mut dispatcher,
        )
        .unwrap();
        let session_id = *conn.sessions.keys().next().unwrap();

        let set_barriers = encode_line(&EisControlRequest::SetBarriers {
            session_id,
            barriers: vec![
                BarrierSpec { id: 1, x1: 0, y1: 0, x2: 0, y2: 1080 },
                BarrierSpec { id: 2, x1: 500, y1: 0, x2: 500, y2: 1080 },
                BarrierSpec { id: 3, x1: 0, y1: 0, x2: 100, y2: 100 },
            ],
        });
        conn.process(
            &mut state,
            EisControlConnAction::Received(Ok(RecvmsgCompleted {
                fd: raw_fd,
                buffer: set_barriers.into_boxed_slice(),
                fds: Vec::new(),
            })),
            &mut dispatcher,
        )
        .unwrap();
        assert!(dispatcher.test_has_queued_action::<IoUringAction>(|action| matches!(
            action,
            IoUringAction::Sendmsg { fd, fds, buffer, .. }
                if *fd == raw_fd
                    && fds.is_empty()
                    && serde_json::from_slice::<EisControlReply>(buffer).ok()
                        == Some(EisControlReply::BarriersSet { failed_barriers: vec![2, 3] })
        )));
    }

    #[derive(Debug)]
    enum ShutdownTriggerAction {
        Triggered,
    }

    impl ModelAction for ShutdownTriggerAction {}

    struct ShutdownTrigger {
        read_fd: OwnedFd,
        transient_count_on_shutdown: Rc<Cell<usize>>,
    }

    impl Model for ShutdownTrigger {
        type State = State;
        type Action = ShutdownTriggerAction;

        fn process(
            &mut self,
            state: &mut State,
            action: Self::Action,
            dispatcher: &mut Dispatcher,
        ) -> std::result::Result<(), crate::runner::ModelFailure> {
            match action {
                ShutdownTriggerAction::Triggered => {
                    let mut byte = [0u8; 1];
                    let _ = unsafe {
                        libc::read(self.read_fd.as_raw_fd(), byte.as_mut_ptr().cast(), 1)
                    };
                    self.transient_count_on_shutdown
                        .set(state.seats.transient_count());
                    dispatcher.request_shutdown(ShutdownReason::Quit);
                }
            }
            Ok(())
        }
    }

    fn send_control_request(stream: &mut UnixStream, req: &EisControlRequest) {
        let bytes = encode_line(req);
        stream.write_all(&bytes).unwrap();
    }

    fn recv_control_reply(
        stream: &UnixStream,
        pending_bytes: &mut Vec<u8>,
        pending_fds: &mut Vec<OwnedFd>,
    ) -> (EisControlReply, Vec<OwnedFd>) {
        loop {
            if let Some(pos) = pending_bytes.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = pending_bytes.drain(..=pos).collect();
                let reply: EisControlReply = serde_json::from_slice(&line).unwrap();
                let fds = std::mem::take(pending_fds);
                return (reply, fds);
            }

            let mut buf = [0u8; 4096];
            let mut cmsg_buf =
                vec![0u8; unsafe { libc::CMSG_SPACE(8 * size_of::<RawFd>() as u32) } as usize];
            let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cmsg_buf.as_mut_ptr().cast();
            msg.msg_controllen = cmsg_buf.len();

            let n = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
            assert!(n >= 0, "recvmsg failed: {}", io::Error::last_os_error());
            assert!(n > 0, "unexpected EOF waiting for EIS control reply");
            pending_bytes.extend_from_slice(&buf[..n as usize]);

            let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
            while !cmsg.is_null() {
                unsafe {
                    if (*cmsg).cmsg_level == libc::SOL_SOCKET
                        && (*cmsg).cmsg_type == libc::SCM_RIGHTS
                    {
                        let data_ptr = libc::CMSG_DATA(cmsg);
                        let hdr_len = libc::CMSG_LEN(0) as usize;
                        let payload_len = ((*cmsg).cmsg_len as usize).saturating_sub(hdr_len);
                        let fd_count = payload_len / size_of::<RawFd>();
                        for idx in 0..fd_count {
                            let mut raw_fd: RawFd = -1;
                            std::ptr::copy_nonoverlapping(
                                data_ptr.add(idx * size_of::<RawFd>()),
                                (&mut raw_fd as *mut RawFd).cast(),
                                size_of::<RawFd>(),
                            );
                            if raw_fd >= 0 {
                                pending_fds.push(OwnedFd::from_raw_fd(raw_fd));
                            }
                        }
                    }
                    cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
                }
            }
        }
    }

    fn poll_readable(fd: RawFd, timeout: Duration) {
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout.as_millis() as i32) };
        assert!(rc > 0, "poll timed out or failed: rc={rc} err={}", io::Error::last_os_error());
    }

    fn complete_ei_handshake_and_sync(
        fd: OwnedFd,
        context_type: ei::handshake::ContextType,
    ) -> (ei::Context, EiEventConverter, RawFd) {
        let raw_fd = fd.as_raw_fd();
        let stream = UnixStream::from(fd);
        stream.set_nonblocking(true).unwrap();
        let ctx = ei::Context::new(stream).unwrap();
        let mut handshaker = EiHandshaker::new("e2e-client", context_type);
        let mut conv: Option<EiEventConverter> = None;
        let synced = Rc::new(Cell::new(false));
        let mut sync_sent = false;
        let deadline = Instant::now() + Duration::from_secs(5);

        while !synced.get() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "EI handshake/sync timed out");
            match ctx.read() {
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    poll_readable(raw_fd, remaining);
                    continue;
                }
                Err(err) => panic!("unexpected EI read error during handshake: {err}"),
            }
            while let Some(pending) = ctx.pending_event() {
                let event = match pending {
                    PendingRequestResult::Request(event) => event,
                    other => panic!("unexpected EI pending event: {other:?}"),
                };
                if let Some(c) = &mut conv {
                    c.handle_event(event).unwrap();
                } else if let Some(resp) = handshaker.handle_event(event).unwrap() {
                    conv = Some(EiEventConverter::new(&ctx, resp));
                }
            }
            let _ = ctx.flush();

            if let Some(c) = &mut conv {
                while let Some(ev) = c.next_event() {
                    match ev {
                        EiEvent::SeatAdded(added) => {
                            added.seat.bind_capabilities(
                                DeviceCapability::Pointer | DeviceCapability::Keyboard,
                            );
                        }
                        EiEvent::DeviceResumed(_) if !sync_sent => {
                            sync_sent = true;
                            let cb = c.connection().connection().sync(1);
                            let flag = synced.clone();
                            c.add_callback_handler(cb, move |_| flag.set(true));
                        }
                        EiEvent::Disconnected(disc) => {
                            panic!("unexpected EI disconnect during handshake: {disc:?}");
                        }
                        _ => {}
                    }
                }
                let _ = ctx.flush();
            }
        }

        (ctx, conv.unwrap(), raw_fd)
    }

    fn wait_for_ei_disconnect(ctx: &ei::Context, conv: &mut EiEventConverter, raw_fd: RawFd) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for EI session teardown");
            match ctx.read() {
                Ok(_) => {
                    while let Some(PendingRequestResult::Request(event)) = ctx.pending_event() {
                        if conv.handle_event(event).is_err() {
                            return;
                        }
                    }
                    while let Some(ev) = conv.next_event() {
                        if matches!(ev, EiEvent::Disconnected(_)) {
                            return;
                        }
                    }
                    poll_readable(raw_fd, remaining);
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    poll_readable(raw_fd, remaining);
                }
                Err(_) => return,
            }
        }
    }

    #[test]
    fn end_to_end_control_socket_scm_rights_capture_commands_and_disconnect_cleanup() {
        let Ok(ring) = IoUringState::try_new() else {
            return;
        };
        let dir = TempDir::new();
        let sock = dir.path.join("tema-eis.sock");
        let server = EisControlServer::bind(&sock).unwrap();

        let mut pipe_fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let shutdown_read = unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) };
        let shutdown_read_raw = shutdown_read.as_raw_fd();
        let mut shutdown_write = unsafe { std::fs::File::from_raw_fd(pipe_fds[1]) };

        let transient_count_on_shutdown = Rc::new(Cell::new(usize::MAX));
        let mut state = state_for_tests();
        state.insert_output(test_output_drm0_wh(1920, 1080));

        let mut runner = Runner::with_state(state);
        runner.add_model(Box::new(ring));
        runner.add_model(Box::new(server));
        runner.add_model(Box::new(ShutdownTrigger {
            read_fd: shutdown_read,
            transient_count_on_shutdown: transient_count_on_shutdown.clone(),
        }));

        let mut dispatcher = Dispatcher::default();
        dispatcher.start::<EisControlServer>();
        dispatcher.dispatch(IoUringAction::Poll {
            id: None,
            fd: shutdown_read_raw,
            dispatch_to: Redispatcher::to::<ShutdownTrigger>(|_| ShutdownTriggerAction::Triggered),
        });

        let sock_client = sock.clone();
        let client_handle = std::thread::spawn(move || {
            let mut ctrl = UnixStream::connect(&sock_client).unwrap();
            ctrl.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            ctrl.set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut pending_bytes = Vec::new();
            let mut pending_fds = Vec::new();

            // 1. CreateSession (Receiver) -> SessionCreated + working SCM_RIGHTS EIS FD.
            send_control_request(
                &mut ctrl,
                &EisControlRequest::CreateSession {
                    mode: EisSessionMode::Receiver,
                    pointer: true,
                    keyboard: true,
                    transient_seat: false,
                },
            );
            let (reply, mut fds) = recv_control_reply(&ctrl, &mut pending_bytes, &mut pending_fds);
            let session_1 = match reply {
                EisControlReply::SessionCreated { session_id } => session_id,
                other => panic!("expected SessionCreated, got {other:?}"),
            };
            assert_eq!(fds.len(), 1);
            let (ei_ctx_1, mut ei_conv_1, ei_raw_1) = complete_ei_handshake_and_sync(
                fds.pop().unwrap(),
                ei::handshake::ContextType::Receiver,
            );

            // 2. SetBarriers + EnableCapture + DisableCapture + CloseSession round-trip.
            send_control_request(
                &mut ctrl,
                &EisControlRequest::SetBarriers {
                    session_id: session_1,
                    barriers: vec![BarrierSpec { id: 1, x1: 0, y1: 0, x2: 0, y2: 1080 }],
                },
            );
            let (reply, fds) = recv_control_reply(&ctrl, &mut pending_bytes, &mut pending_fds);
            assert_eq!(reply, EisControlReply::BarriersSet { failed_barriers: Vec::new() });
            assert!(fds.is_empty());

            for req in [
                EisControlRequest::EnableCapture { session_id: session_1 },
                EisControlRequest::DisableCapture { session_id: session_1 },
                EisControlRequest::CloseSession { session_id: session_1 },
            ] {
                send_control_request(&mut ctrl, &req);
                let (reply, fds) = recv_control_reply(&ctrl, &mut pending_bytes, &mut pending_fds);
                assert_eq!(reply, EisControlReply::Ok);
                assert!(fds.is_empty());
            }
            wait_for_ei_disconnect(&ei_ctx_1, &mut ei_conv_1, ei_raw_1);
            drop(ei_ctx_1);

            // Closed session is no longer registered.
            send_control_request(
                &mut ctrl,
                &EisControlRequest::EnableCapture { session_id: session_1 },
            );
            let (err_reply, _) = recv_control_reply(&ctrl, &mut pending_bytes, &mut pending_fds);
            assert!(matches!(err_reply, EisControlReply::Error { .. }));

            // 3. CreateSession (Sender + transient_seat) and drop control socket to verify teardown.
            send_control_request(
                &mut ctrl,
                &EisControlRequest::CreateSession {
                    mode: EisSessionMode::Sender,
                    pointer: true,
                    keyboard: false,
                    transient_seat: true,
                },
            );
            let (reply2, mut fds2) =
                recv_control_reply(&ctrl, &mut pending_bytes, &mut pending_fds);
            assert!(matches!(reply2, EisControlReply::SessionCreated { .. }));
            assert_eq!(fds2.len(), 1);
            let (ei_ctx_2, mut ei_conv_2, ei_raw_2) = complete_ei_handshake_and_sync(
                fds2.pop().unwrap(),
                ei::handshake::ContextType::Sender,
            );

            drop(ctrl);
            wait_for_ei_disconnect(&ei_ctx_2, &mut ei_conv_2, ei_raw_2);
            drop(ei_ctx_2);

            shutdown_write.write_all(&[1]).unwrap();
        });

        let outcome = runner.run(dispatcher);
        client_handle.join().unwrap();

        assert_eq!(outcome.code, 0);
        assert_eq!(transient_count_on_shutdown.get(), 0);
        assert!(!runner.test_has_model::<EisControlServer>());
        assert!(!sock.exists());
    }
}
