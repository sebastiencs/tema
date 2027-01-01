use std::{
    cmp::Ordering,
    collections::{BTreeMap, VecDeque},
    fmt,
    hash::{Hash, Hasher},
    io,
    marker::PhantomData,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    rc::Rc,
    time::{Duration, Instant},
};

use {
    rustix::time::{Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, Timespec},
    tema_runner::{
        io_uring::{
            model::IoUringAction,
            ring::{ReadWriteCompleted, RecvmsgCompleted, RingId, SendmsgCompleted},
        },
        Dispatcher, Model, ModelAction, ModelFailure, ModelInstanceId, Redispatcher, RunnerState,
    },
};

use crate::{
    address::{connect_any, connect_unix, resolve_bus_addresses, BusAddress, BusKind},
    blocking::{maybe_shrink_read_buffers, DbusError, ReceivedMessage},
    handshake::{perform_handshake, HandshakeResult},
    wire::{Message, MessageType, Value, FLAG_NO_REPLY_EXPECTED},
};

pub type CallResult = Result<ReceivedMessage, DbusError>;

const MAX_SCM_RIGHTS_FDS: usize = 253;

/// Identifier for a [`DbusConnection`] model instance inside a `Runner<S>`.
pub struct DbusConnectionId<S: RunnerState>(u64, PhantomData<fn() -> S>);

impl<S: RunnerState> Copy for DbusConnectionId<S> {}

impl<S: RunnerState> Clone for DbusConnectionId<S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<S: RunnerState> fmt::Debug for DbusConnectionId<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("DbusConnectionId").field(&self.0).finish()
    }
}

impl<S: RunnerState> PartialEq for DbusConnectionId<S> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<S: RunnerState> Eq for DbusConnectionId<S> {}

impl<S: RunnerState> PartialOrd for DbusConnectionId<S> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<S: RunnerState> Ord for DbusConnectionId<S> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp(&other.0)
    }
}

impl<S: RunnerState> Hash for DbusConnectionId<S> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl<S: RunnerState> DbusConnectionId<S> {
    pub const fn new(raw: u64) -> Self {
        Self(raw, PhantomData)
    }
}

impl<S: RunnerState> ModelInstanceId for DbusConnectionId<S> {
    type Model = DbusConnection<S>;

    fn into_raw(self) -> u64 {
        self.0
    }
}

/// Callback targets for inbound D-Bus signals, method calls, and disconnect notifications.
#[derive(Clone)]
pub struct DbusCallbacks {
    pub on_signal: Redispatcher<ReceivedMessage>,
    pub on_method_call: Redispatcher<ReceivedMessage>,
    pub on_disconnect: Redispatcher<DbusError>,
}

impl Default for DbusCallbacks {
    fn default() -> Self {
        Self {
            on_signal: Redispatcher::None,
            on_method_call: Redispatcher::None,
            on_disconnect: Redispatcher::None,
        }
    }
}

/// Actions accepted by [`DbusConnection`].
pub enum DbusAction {
    Start,
    Call {
        msg: Message,
        fds: Vec<OwnedFd>,
        timeout: Duration,
        dispatch_to: Redispatcher<CallResult>,
    },
    Send {
        msg: Message,
        fds: Vec<OwnedFd>,
    },
    Stop,
    #[doc(hidden)]
    IoRecv(io::Result<RecvmsgCompleted>),
    #[doc(hidden)]
    IoWriteDone(io::Result<()>),
    #[doc(hidden)]
    IoTimerFired(RingId, io::Result<ReadWriteCompleted>),
}

impl ModelAction for DbusAction {}

struct PendingCall {
    deadline: Instant,
    dispatch_to: Redispatcher<CallResult>,
}

struct OutboundFrame {
    bytes: Box<[u8]>,
    fds: Vec<Rc<OwnedFd>>,
}

/// Asynchronous D-Bus connection driven by `tema_runner::IoUringState` and a single `timerfd`.
pub struct DbusConnection<S: RunnerState> {
    id: DbusConnectionId<S>,
    stream: UnixStream,
    timer_fd: OwnedFd,
    unique_name: String,
    unix_fds_supported: bool,
    next_serial: u32,
    read_buf: Vec<u8>,
    read_fds: VecDeque<OwnedFd>,
    callbacks: DbusCallbacks,
    pending: BTreeMap<u32, PendingCall>,
    send_queue: VecDeque<OutboundFrame>,
    recv_id: Option<RingId>,
    write_id: Option<RingId>,
    timer_read_id: Option<RingId>,
    armed_deadline: Option<Instant>,
    stopped: bool,
    disconnected: bool,
}

impl<S: RunnerState> DbusConnection<S> {
    /// Wraps a completed [`HandshakeResult`] into a `DbusConnection`.
    pub fn from_handshake(
        id: DbusConnectionId<S>,
        hs: HandshakeResult,
        callbacks: DbusCallbacks,
    ) -> io::Result<Self> {
        // Blocking mode lets io_uring arm internal POLLIN/POLLOUT rather than failing with -EAGAIN.
        hs.stream.set_nonblocking(false)?;
        let timer_fd =
            rustix::time::timerfd_create(TimerfdClockId::Monotonic, TimerfdFlags::CLOEXEC)
                .map_err(io::Error::from)?;
        Ok(Self {
            id,
            stream: hs.stream,
            timer_fd,
            unique_name: hs.unique_name,
            unix_fds_supported: hs.unix_fds_supported,
            next_serial: 2,
            read_buf: hs.buffered_bytes,
            read_fds: hs.buffered_fds,
            callbacks,
            pending: BTreeMap::new(),
            send_queue: VecDeque::new(),
            recv_id: None,
            write_id: None,
            timer_read_id: None,
            armed_deadline: None,
            stopped: false,
            disconnected: false,
        })
    }

    /// Connects to the D-Bus bus identified by `kind` and completes the SASL + `Hello` handshake.
    pub fn connect(
        id: DbusConnectionId<S>,
        kind: BusKind,
        handshake_timeout: Duration,
        callbacks: DbusCallbacks,
    ) -> Result<Self, DbusError> {
        let addrs = resolve_bus_addresses(kind)?;
        let stream = connect_any(&addrs)?;
        let hs = perform_handshake(stream, handshake_timeout)?;
        Ok(Self::from_handshake(id, hs, callbacks)?)
    }

    /// Connects to a specific [`BusAddress`] and completes the SASL + `Hello` handshake.
    pub fn connect_address(
        id: DbusConnectionId<S>,
        addr: &BusAddress,
        handshake_timeout: Duration,
        callbacks: DbusCallbacks,
    ) -> Result<Self, DbusError> {
        let stream = connect_unix(addr)?;
        let hs = perform_handshake(stream, handshake_timeout)?;
        Ok(Self::from_handshake(id, hs, callbacks)?)
    }

    /// Returns this connection's instance identifier.
    pub fn id(&self) -> DbusConnectionId<S> {
        self.id
    }

    /// Returns the unique bus name assigned during `Hello` (e.g. `:1.42`).
    pub fn unique_name(&self) -> &str {
        &self.unique_name
    }

    /// Returns whether `NEGOTIATE_UNIX_FD` succeeded during the handshake.
    pub fn unix_fds_supported(&self) -> bool {
        self.unix_fds_supported
    }

    fn alloc_serial(&mut self) -> u32 {
        let serial = self.next_serial;
        self.next_serial = self.next_serial.wrapping_add(1);
        if self.next_serial == 0 {
            self.next_serial = 1;
        }
        serial
    }

    fn arm_recv(&mut self, dispatcher: &mut Dispatcher<S>) {
        if self.stopped || self.disconnected || self.recv_id.is_some() {
            return;
        }
        let id = RingId::fresh();
        self.recv_id = Some(id);
        dispatcher.dispatch(IoUringAction::Recvmsg {
            id: Some(id),
            fd: self.stream.as_raw_fd(),
            dispatch_to: Redispatcher::to_instance(self.id, DbusAction::IoRecv),
        });
    }

    fn flush_next_write(&mut self, dispatcher: &mut Dispatcher<S>) {
        if self.write_id.is_some() || self.stopped || self.disconnected {
            return;
        }
        let Some(OutboundFrame { bytes, fds }) = self.send_queue.pop_front() else {
            return;
        };
        let id = RingId::fresh();
        self.write_id = Some(id);
        dispatcher.dispatch(IoUringAction::Sendmsg {
            id: Some(id),
            fd: self.stream.as_raw_fd(),
            buffer: bytes,
            fds,
            dispatch_to: Redispatcher::to_instance(self.id, |r: io::Result<SendmsgCompleted>| {
                DbusAction::IoWriteDone(r.map(|_| ()))
            }),
        });
    }

    fn drain_frames(&mut self, dispatcher: &mut Dispatcher<S>) {
        loop {
            let len = match Message::peek_frame_len(&self.read_buf) {
                Ok(None) => break,
                Ok(Some(len)) if self.read_buf.len() < len => break,
                Ok(Some(len)) => len,
                Err(err) => {
                    self.handle_disconnect(DbusError::Wire(err), dispatcher);
                    break;
                }
            };

            let msg = match Message::decode(&self.read_buf[..len]) {
                Ok((msg, _)) => msg,
                Err(err) => {
                    self.handle_disconnect(DbusError::Wire(err), dispatcher);
                    break;
                }
            };
            self.read_buf.drain(..len);
            let fds =
                match crate::io::take_fds(&mut self.read_fds, msg.unix_fds.unwrap_or(0) as usize) {
                    Ok(fds) => fds,
                    Err(err) => {
                        self.handle_disconnect(DbusError::Wire(err), dispatcher);
                        break;
                    }
                };

            let received = ReceivedMessage { msg, fds };
            match received.msg.kind {
                MessageType::MethodReturn => {
                    if let Some(serial) = received.msg.reply_serial {
                        if let Some(pending) = self.pending.remove(&serial) {
                            self.sync_timer(dispatcher);
                            dispatcher.redispatch_to(pending.dispatch_to, Ok(received));
                        }
                    }
                }
                MessageType::Error => {
                    if let Some(serial) = received.msg.reply_serial {
                        if let Some(pending) = self.pending.remove(&serial) {
                            self.sync_timer(dispatcher);
                            let name = received.msg.error_name.unwrap_or_default();
                            let message = match received.msg.body.into_iter().next() {
                                Some(Value::String(s)) => s,
                                _ => String::new(),
                            };
                            dispatcher.redispatch_to(
                                pending.dispatch_to,
                                Err(DbusError::RemoteError { name, message }),
                            );
                        }
                    }
                }
                MessageType::Signal => {
                    dispatcher.redispatch_to(self.callbacks.on_signal.clone(), received);
                }
                MessageType::MethodCall => {
                    dispatcher.redispatch_to(self.callbacks.on_method_call.clone(), received);
                }
            }
        }
        maybe_shrink_read_buffers(&mut self.read_buf, &mut self.read_fds);
    }

    fn sweep_expired(&mut self, dispatcher: &mut Dispatcher<S>) {
        let now = Instant::now();
        let expired: Vec<u32> = self
            .pending
            .iter()
            .filter_map(|(&serial, pending)| (pending.deadline <= now).then_some(serial))
            .collect();
        for serial in expired {
            if let Some(pending) = self.pending.remove(&serial) {
                dispatcher.redispatch_to(pending.dispatch_to, Err(DbusError::TimedOut));
            }
        }
    }

    fn disarm_timer(&mut self) {
        if self.armed_deadline.is_none() {
            return;
        }
        let zero = Itimerspec {
            it_interval: Timespec::default(),
            it_value: Timespec::default(),
        };
        if let Err(err) =
            rustix::time::timerfd_settime(&self.timer_fd, TimerfdTimerFlags::empty(), &zero)
        {
            log::warn!("D-Bus timerfd disarm failed: {err}");
        }
        self.armed_deadline = None;
    }

    fn sync_timer(&mut self, dispatcher: &mut Dispatcher<S>) {
        loop {
            let Some(earliest) = self.pending.values().map(|p| p.deadline).min() else {
                self.disarm_timer();
                break;
            };
            let now = Instant::now();
            if earliest <= now {
                self.sweep_expired(dispatcher);
                continue;
            }
            if self.armed_deadline != Some(earliest) {
                let wait = earliest
                    .saturating_duration_since(now)
                    .max(Duration::from_micros(1));
                let spec = Itimerspec {
                    it_interval: Timespec::default(),
                    it_value: duration_to_timespec(wait),
                };
                if let Err(err) =
                    rustix::time::timerfd_settime(&self.timer_fd, TimerfdTimerFlags::empty(), &spec)
                {
                    log::warn!("D-Bus timerfd_settime failed: {err}");
                    self.armed_deadline = None;
                    break;
                }
                self.armed_deadline = Some(earliest);
            }
            if self.timer_read_id.is_none() {
                let id = RingId::fresh();
                self.timer_read_id = Some(id);
                dispatcher.dispatch(IoUringAction::Read {
                    id: Some(id),
                    fd: self.timer_fd.as_raw_fd(),
                    offset: 0,
                    length: 8,
                    dispatch_to: Redispatcher::to_instance(self.id, move |res| {
                        DbusAction::IoTimerFired(id, res)
                    }),
                });
            }
            break;
        }
    }

    fn cancel_active_io(&mut self, dispatcher: &mut Dispatcher<S>) {
        for target in [self.recv_id.take(), self.write_id.take(), self.timer_read_id.take()]
            .into_iter()
            .flatten()
        {
            dispatcher.dispatch(IoUringAction::Cancel { target });
        }
        self.disarm_timer();
        self.send_queue.clear();
        self.read_buf.clear();
        self.read_buf.shrink_to(0);
        self.read_fds.clear();
        self.read_fds.shrink_to(0);
    }

    fn fail_all_pending(&mut self, dispatcher: &mut Dispatcher<S>) {
        let pending = std::mem::take(&mut self.pending);
        for (_, call) in pending {
            dispatcher.redispatch_to(call.dispatch_to, Err(DbusError::Closed));
        }
    }

    fn handle_disconnect(&mut self, err: DbusError, dispatcher: &mut Dispatcher<S>) {
        if self.disconnected || self.stopped {
            return;
        }
        self.disconnected = true;
        self.cancel_active_io(dispatcher);
        self.fail_all_pending(dispatcher);
        dispatcher.redispatch_to(self.callbacks.on_disconnect.clone(), err);
    }
}

fn duration_to_timespec(duration: Duration) -> Timespec {
    let tv_sec = duration.as_secs().min(i64::MAX as u64) as i64;
    let tv_nsec = duration.subsec_nanos() as _;
    Timespec { tv_sec, tv_nsec }
}

impl<S: RunnerState> Model for DbusConnection<S> {
    type State = S;
    type Action = DbusAction;
    const START: Option<Self::Action> = Some(DbusAction::Start);
    const STOP: Option<Self::Action> = Some(DbusAction::Stop);

    fn process(
        &mut self,
        _state: &mut S,
        action: Self::Action,
        dispatcher: &mut Dispatcher<S>,
    ) -> Result<(), ModelFailure> {
        match action {
            DbusAction::IoRecv(res) => {
                self.recv_id = None;
                if self.stopped || self.disconnected {
                    return Ok(());
                }
                match res {
                    Err(err) => self.handle_disconnect(DbusError::Io(err), dispatcher),
                    Ok(RecvmsgCompleted { buffer, fds, .. }) => {
                        if buffer.is_empty() {
                            self.handle_disconnect(DbusError::Closed, dispatcher);
                        } else {
                            self.read_buf.extend_from_slice(&buffer);
                            self.read_fds.extend(fds);
                            self.drain_frames(dispatcher);
                            if !self.stopped && !self.disconnected {
                                self.arm_recv(dispatcher);
                            }
                        }
                    }
                }
            }
            DbusAction::IoWriteDone(res) => {
                self.write_id = None;
                if self.stopped || self.disconnected {
                    return Ok(());
                }
                match res {
                    Ok(()) => self.flush_next_write(dispatcher),
                    Err(err) => self.handle_disconnect(DbusError::Io(err), dispatcher),
                }
            }
            DbusAction::IoTimerFired(id, res) => {
                if self.stopped || self.disconnected {
                    if self.timer_read_id == Some(id) {
                        self.timer_read_id = None;
                    }
                    return Ok(());
                }
                if self.timer_read_id != Some(id) {
                    return Ok(());
                }
                self.timer_read_id = None;
                self.armed_deadline = None;
                match res {
                    Ok(_) => {
                        self.sweep_expired(dispatcher);
                        self.sync_timer(dispatcher);
                    }
                    Err(err) => {
                        log::warn!("D-Bus timerfd read failed: {err}");
                        if !self.pending.is_empty() {
                            self.sync_timer(dispatcher);
                        }
                    }
                }
            }
            DbusAction::Start => {
                if self.stopped || self.disconnected || self.recv_id.is_some() {
                    return Ok(());
                }
                self.drain_frames(dispatcher);
                if !self.stopped && !self.disconnected {
                    self.arm_recv(dispatcher);
                }
            }
            DbusAction::Call { mut msg, fds, timeout, dispatch_to } => {
                if self.stopped || self.disconnected {
                    dispatcher.redispatch_to(dispatch_to, Err(DbusError::Closed));
                    return Ok(());
                }
                if !fds.is_empty() && !self.unix_fds_supported {
                    dispatcher.redispatch_to(dispatch_to, Err(DbusError::UnixFdsNotSupported));
                    return Ok(());
                }
                if fds.len() > MAX_SCM_RIGHTS_FDS {
                    dispatcher.redispatch_to(
                        dispatch_to,
                        Err(DbusError::Io(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "too many file descriptors",
                        ))),
                    );
                    return Ok(());
                }
                msg.flags &= !FLAG_NO_REPLY_EXPECTED;
                let serial = self.alloc_serial();
                msg.set_serial(serial);
                msg.unix_fds = (!fds.is_empty()).then_some(fds.len() as u32);
                let bytes = match msg.encode() {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        dispatcher.redispatch_to(dispatch_to, Err(DbusError::Wire(err)));
                        return Ok(());
                    }
                };
                let deadline = Instant::now() + timeout;
                self.pending
                    .insert(serial, PendingCall { deadline, dispatch_to });
                self.send_queue.push_back(OutboundFrame {
                    bytes: bytes.into_boxed_slice(),
                    fds: fds.into_iter().map(Rc::new).collect(),
                });
                self.flush_next_write(dispatcher);
                self.sync_timer(dispatcher);
            }
            DbusAction::Send { mut msg, fds } => {
                if self.stopped || self.disconnected {
                    return Ok(());
                }
                if !fds.is_empty() && (!self.unix_fds_supported || fds.len() > MAX_SCM_RIGHTS_FDS) {
                    log::warn!(
                        "dropping outbound D-Bus message with {} FDs (unix_fds_supported={})",
                        fds.len(),
                        self.unix_fds_supported
                    );
                    return Ok(());
                }
                let serial = self.alloc_serial();
                msg.set_serial(serial);
                msg.unix_fds = (!fds.is_empty()).then_some(fds.len() as u32);
                let bytes = match msg.encode() {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        log::warn!("failed to encode outbound D-Bus message: {err}");
                        return Ok(());
                    }
                };
                self.send_queue.push_back(OutboundFrame {
                    bytes: bytes.into_boxed_slice(),
                    fds: fds.into_iter().map(Rc::new).collect(),
                });
                self.flush_next_write(dispatcher);
            }
            DbusAction::Stop => {
                if !self.stopped {
                    self.stopped = true;
                    self.cancel_active_io(dispatcher);
                    self.fail_all_pending(dispatcher);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        collections::VecDeque,
        io::{Read, Write},
        os::{
            fd::{AsFd, OwnedFd},
            unix::net::UnixStream,
        },
        rc::Rc,
        time::{Duration, Instant},
    };

    use tema_runner::{
        io_uring::model::IoUringState, DefaultShutdown, Dispatcher, Model, ModelAction,
        ModelFailure, Redispatcher, Runner, RunnerState, ShutdownReason,
    };

    use {
        super::{CallResult, DbusAction, DbusCallbacks, DbusConnection, DbusConnectionId},
        crate::{
            blocking::{
                maybe_shrink_read_buffers, DbusError, ReceivedMessage, READ_BUF_SHRINK_TARGET,
                READ_BUF_SHRINK_THRESHOLD, READ_FDS_SHRINK_THRESHOLD,
            },
            handshake::HandshakeResult,
            wire::{Message, Value},
        },
    };

    struct TestState;

    impl RunnerState for TestState {
        type Shutdown = DefaultShutdown;
    }

    #[derive(Default)]
    struct RecordedEvents {
        calls: Vec<CallResult>,
        signals: Vec<ReceivedMessage>,
        method_calls: Vec<ReceivedMessage>,
        disconnects: Vec<DbusError>,
    }

    enum SinkAction {
        CallDone(CallResult),
        Signal(ReceivedMessage),
        MethodCall(ReceivedMessage),
        Disconnect(DbusError),
        Quit,
    }

    impl ModelAction for SinkAction {}

    struct TestSinkModel {
        recorded: Rc<RefCell<RecordedEvents>>,
        expected_calls: usize,
        expected_signals: usize,
        expected_disconnects: usize,
    }

    impl TestSinkModel {
        fn check_quit(&self, dispatcher: &mut Dispatcher<TestState>) {
            let rec = self.recorded.borrow();
            if rec.calls.len() >= self.expected_calls
                && rec.signals.len() >= self.expected_signals
                && rec.disconnects.len() >= self.expected_disconnects
            {
                dispatcher.request_shutdown(ShutdownReason::Quit);
            }
        }
    }

    impl Model for TestSinkModel {
        type State = TestState;
        type Action = SinkAction;

        fn process(
            &mut self,
            _state: &mut TestState,
            action: SinkAction,
            dispatcher: &mut Dispatcher<TestState>,
        ) -> Result<(), ModelFailure> {
            {
                let mut rec = self.recorded.borrow_mut();
                match action {
                    SinkAction::CallDone(res) => rec.calls.push(res),
                    SinkAction::Signal(msg) => rec.signals.push(msg),
                    SinkAction::MethodCall(msg) => rec.method_calls.push(msg),
                    SinkAction::Disconnect(err) => rec.disconnects.push(err),
                    SinkAction::Quit => {
                        dispatcher.request_shutdown(ShutdownReason::Quit);
                        return Ok(());
                    }
                }
            }
            self.check_quit(dispatcher);
            Ok(())
        }
    }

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

    fn callbacks() -> DbusCallbacks {
        DbusCallbacks {
            on_signal: Redispatcher::to::<TestSinkModel>(SinkAction::Signal),
            on_method_call: Redispatcher::to::<TestSinkModel>(SinkAction::MethodCall),
            on_disconnect: Redispatcher::to::<TestSinkModel>(SinkAction::Disconnect),
        }
    }

    fn setup_runner(
        expected_calls: usize,
        expected_signals: usize,
        expected_disconnects: usize,
        buffered_bytes: Vec<u8>,
        buffered_fds: VecDeque<OwnedFd>,
    ) -> Option<(
        Runner<TestState>,
        Dispatcher<TestState>,
        DbusConnectionId<TestState>,
        UnixStream,
        Rc<RefCell<RecordedEvents>>,
    )> {
        let Ok(ring) = IoUringState::<TestState>::try_new() else {
            return None;
        };
        let (client_stream, server_stream) = UnixStream::pair().unwrap();
        let id = DbusConnectionId::new(1);
        let conn = DbusConnection::from_handshake(
            id,
            HandshakeResult {
                stream: client_stream,
                unique_name: ":1.50".to_string(),
                unix_fds_supported: true,
                buffered_bytes,
                buffered_fds,
            },
            callbacks(),
        )
        .unwrap();
        assert_eq!(conn.id(), id);
        assert_eq!(conn.unique_name(), ":1.50");
        assert!(conn.unix_fds_supported());

        let recorded = Rc::new(RefCell::new(RecordedEvents::default()));
        let sink = TestSinkModel {
            recorded: recorded.clone(),
            expected_calls,
            expected_signals,
            expected_disconnects,
        };

        let mut runner = Runner::with_state(TestState);
        runner.add_model(Box::new(ring));
        runner.add_model(Box::new(sink));
        let mut dispatcher = Dispatcher::default();
        dispatcher.start_model(id, conn);
        Some((runner, dispatcher, id, server_stream, recorded))
    }

    #[test]
    fn concurrent_calls_complete_out_of_order_and_timed_out_call_does_not_block_fast_call() {
        let Some((mut runner, mut dispatcher, id, mut server, recorded)) =
            setup_runner(2, 0, 0, Vec::new(), VecDeque::new())
        else {
            return;
        };

        let server_thread = std::thread::spawn(move || {
            let slow = read_frame(&mut server);
            assert_eq!(slow.member(), Some("Slow"));
            let fast = read_frame(&mut server);
            assert_eq!(fast.member(), Some("Fast"));

            let fast_reply =
                Message::method_return(fast.serial(), Some(":1.50".into())).arg("fast-ok");
            server.write_all(&fast_reply.encode().unwrap()).unwrap();
            // Keep `server` alive until the 50ms timeout fires on `slow`, then exit cleanly.
            std::thread::sleep(Duration::from_millis(120));
        });

        dispatcher.dispatch_to(
            id,
            DbusAction::Call {
                msg: Message::method_call("org.example.Svc", "/obj", "org.example.Iface", "Slow"),
                fds: Vec::new(),
                timeout: Duration::from_millis(50),
                dispatch_to: Redispatcher::to::<TestSinkModel>(SinkAction::CallDone),
            },
        );
        dispatcher.dispatch_to(
            id,
            DbusAction::Call {
                msg: Message::method_call("org.example.Svc", "/obj", "org.example.Iface", "Fast"),
                fds: Vec::new(),
                timeout: Duration::from_secs(2),
                dispatch_to: Redispatcher::to::<TestSinkModel>(SinkAction::CallDone),
            },
        );

        let outcome = runner.run(dispatcher);
        assert_eq!(outcome.code, 0);
        server_thread.join().unwrap();

        let rec = recorded.borrow();
        assert_eq!(rec.calls.len(), 2);
        let fast_res = rec.calls[0]
            .as_ref()
            .expect("fast call should complete first");
        assert_eq!(fast_res.msg.body(), &[Value::String("fast-ok".to_string())]);
        assert!(matches!(rec.calls[1], Err(DbusError::TimedOut)));
    }

    #[test]
    fn inbound_and_outbound_scm_rights_round_trip_over_io_uring() {
        let Some((mut runner, mut dispatcher, id, server, recorded)) =
            setup_runner(1, 0, 0, Vec::new(), VecDeque::new())
        else {
            return;
        };

        let (tx_out, mut rx_out) = UnixStream::pair().unwrap();
        let out_fd: OwnedFd = tx_out.into();

        let server_thread = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut recv_fds = VecDeque::new();
            let mut raw_bytes = Vec::new();
            let frame_len = loop {
                if let Some(len) = Message::peek_frame_len(&raw_bytes).unwrap() {
                    if raw_bytes.len() >= len {
                        break len;
                    }
                }
                let n = crate::io::recvmsg_once(server.as_fd(), &mut buf, &mut recv_fds).unwrap();
                assert!(n > 0);
                raw_bytes.extend_from_slice(&buf[..n]);
            };
            let (req, _) = Message::decode(&raw_bytes[..frame_len]).unwrap();
            assert_eq!(req.member(), Some("PassFd"));
            assert_eq!(req.unix_fds, Some(1));
            assert_eq!(recv_fds.len(), 1);
            let mut received_stream = UnixStream::from(recv_fds.pop_front().unwrap());
            received_stream.write_all(b"ping-fd").unwrap();
            let mut check = [0u8; 7];
            rx_out.read_exact(&mut check).unwrap();
            assert_eq!(&check, b"ping-fd");

            let (mut reply_write, reply_read) = UnixStream::pair().unwrap();
            reply_write.write_all(b"pong-fd").unwrap();
            let reply_fd: OwnedFd = reply_read.into();
            let reply = Message::method_return(req.serial(), Some(":1.50".into()))
                .with_unix_fds(1)
                .arg(Value::UnixFd(0));
            let reply_bytes = reply.encode().unwrap();
            let borrowed = [reply_fd.as_fd()];
            crate::io::write_all_with_fds(server.as_fd(), &reply_bytes, &borrowed, None).unwrap();
        });

        dispatcher.dispatch_to(
            id,
            DbusAction::Call {
                msg: Message::method_call("org.example.Svc", "/obj", "org.example.Iface", "PassFd")
                    .arg(Value::UnixFd(0)),
                fds: vec![out_fd],
                timeout: Duration::from_secs(2),
                dispatch_to: Redispatcher::to::<TestSinkModel>(SinkAction::CallDone),
            },
        );

        let outcome = runner.run(dispatcher);
        assert_eq!(outcome.code, 0);
        server_thread.join().unwrap();

        let mut rec = recorded.borrow_mut();
        assert_eq!(rec.calls.len(), 1);
        let reply = rec.calls[0].as_mut().expect("reply should succeed");
        assert_eq!(reply.msg.body(), &[Value::UnixFd(0)]);
        assert_eq!(reply.fds.len(), 1);
        let mut reply_stream = UnixStream::from(reply.fds.pop().unwrap());
        let mut buf = [0u8; 7];
        reply_stream.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"pong-fd");
    }

    #[test]
    fn coalesced_signal_from_handshake_and_peer_eof_disconnect_callback() {
        let coalesced =
            Message::signal("/org/freedesktop/DBus", "org.freedesktop.DBus", "NameAcquired")
                .arg(":1.50")
                .encode()
                .unwrap();

        let Some((mut runner, mut dispatcher, id, server, recorded)) =
            setup_runner(1, 1, 1, coalesced, VecDeque::new())
        else {
            return;
        };

        let server_thread = std::thread::spawn(move || {
            let mut s = server;
            let _req = read_frame(&mut s);
            drop(s);
        });

        dispatcher.dispatch_to(
            id,
            DbusAction::Call {
                msg: Message::method_call(
                    "org.example.Svc",
                    "/obj",
                    "org.example.Iface",
                    "NeverReplies",
                ),
                fds: Vec::new(),
                timeout: Duration::from_secs(5),
                dispatch_to: Redispatcher::to::<TestSinkModel>(SinkAction::CallDone),
            },
        );

        let outcome = runner.run(dispatcher);
        assert_eq!(outcome.code, 0);
        server_thread.join().unwrap();

        let rec = recorded.borrow();
        assert_eq!(rec.signals.len(), 1);
        assert_eq!(rec.signals[0].msg.member(), Some("NameAcquired"));
        assert_eq!(rec.signals[0].msg.body(), &[Value::String(":1.50".to_string())]);
        assert_eq!(rec.calls.len(), 1);
        assert!(matches!(rec.calls[0], Err(DbusError::Closed)));
        assert_eq!(rec.disconnects.len(), 1);
        assert!(matches!(rec.disconnects[0], DbusError::Closed));
    }

    #[test]
    fn stop_cancels_in_flight_ops_and_exits_runner_immediately() {
        let Some((mut runner, mut dispatcher, id, _server, recorded)) =
            setup_runner(1, 0, 0, Vec::new(), VecDeque::new())
        else {
            return;
        };

        dispatcher.dispatch_to(
            id,
            DbusAction::Call {
                msg: Message::method_call("org.example.Svc", "/obj", "org.example.Iface", "Hang"),
                fds: Vec::new(),
                timeout: Duration::from_secs(60),
                dispatch_to: Redispatcher::to::<TestSinkModel>(SinkAction::CallDone),
            },
        );
        dispatcher.dispatch_to(id, DbusAction::Stop);
        dispatcher.dispatch(SinkAction::Quit);

        let start = Instant::now();
        let outcome = runner.run(dispatcher);
        assert_eq!(outcome.code, 0);
        assert!(start.elapsed() < Duration::from_secs(1));

        let rec = recorded.borrow();
        assert_eq!(rec.calls.len(), 1);
        assert!(matches!(rec.calls[0], Err(DbusError::Closed)));
        assert!(rec.disconnects.is_empty());
    }

    #[test]
    fn remote_error_and_inbound_method_call_dispatch() {
        let Some((mut runner, mut dispatcher, id, mut server, recorded)) =
            setup_runner(2, 1, 1, Vec::new(), VecDeque::new())
        else {
            return;
        };

        let server_thread = std::thread::spawn(move || {
            let req1 = read_frame(&mut server);
            let req2 = read_frame(&mut server);
            let sent_sig = read_frame(&mut server);
            assert_eq!(sent_sig.member(), Some("OutboundPing"));
            assert!(sent_sig.serial() > req2.serial());

            let sig = Message::signal("/obj", "org.example.Iface", "Changed").arg("ok");
            let inbound_call =
                Message::method_call(":1.50", "/obj", "org.example.Peer", "Notify").arg(99u32);
            let err_reply = Message::error(req1.serial(), "org.example.Boom", Some(":1.50".into()))
                .arg("failed");
            let ok_reply = Message::method_return(req2.serial(), Some(":1.50".into())).arg(7u32);
            server.write_all(&sig.encode().unwrap()).unwrap();
            server.write_all(&inbound_call.encode().unwrap()).unwrap();
            server.write_all(&err_reply.encode().unwrap()).unwrap();
            server.write_all(&ok_reply.encode().unwrap()).unwrap();
            drop(server);
        });

        dispatcher.dispatch_to(
            id,
            DbusAction::Call {
                msg: Message::method_call("org.example.Svc", "/obj", "org.example.Iface", "Fail"),
                fds: Vec::new(),
                timeout: Duration::from_secs(2),
                dispatch_to: Redispatcher::to::<TestSinkModel>(SinkAction::CallDone),
            },
        );
        dispatcher.dispatch_to(
            id,
            DbusAction::Call {
                msg: Message::method_call("org.example.Svc", "/obj", "org.example.Iface", "Ok"),
                fds: Vec::new(),
                timeout: Duration::from_secs(2),
                dispatch_to: Redispatcher::to::<TestSinkModel>(SinkAction::CallDone),
            },
        );
        dispatcher.dispatch_to(
            id,
            DbusAction::Send {
                msg: Message::signal("/obj", "org.example.Iface", "OutboundPing"),
                fds: Vec::new(),
            },
        );

        let outcome = runner.run(dispatcher);
        assert_eq!(outcome.code, 0);
        server_thread.join().unwrap();

        let rec = recorded.borrow();
        assert_eq!(rec.signals.len(), 1);
        assert_eq!(rec.method_calls.len(), 1);
        assert_eq!(rec.method_calls[0].msg.member(), Some("Notify"));
        assert!(matches!(
            rec.calls[0],
            Err(DbusError::RemoteError { ref name, ref message })
                if name == "org.example.Boom" && message == "failed"
        ));
        assert_eq!(rec.calls[1].as_ref().unwrap().msg.body(), &[Value::Uint32(7)]);
        assert_eq!(rec.disconnects.len(), 1);
    }

    #[test]
    fn maybe_shrink_read_buffers_shrinks_only_when_empty_and_oversized() {
        // Non-empty buffers are never shrunk even when oversized.
        let mut buf = Vec::with_capacity(READ_BUF_SHRINK_THRESHOLD + 4096);
        buf.push(1);
        let non_empty_cap = buf.capacity();
        let (tx, _rx) = UnixStream::pair().unwrap();
        let mut fds = VecDeque::with_capacity(READ_FDS_SHRINK_THRESHOLD + 8);
        fds.push_back(OwnedFd::from(tx));
        let non_empty_fds_cap = fds.capacity();

        maybe_shrink_read_buffers(&mut buf, &mut fds);
        assert_eq!(buf.capacity(), non_empty_cap);
        assert_eq!(fds.capacity(), non_empty_fds_cap);

        // Empty buffers below/at threshold are not shrunk.
        let mut small_buf = Vec::with_capacity(READ_BUF_SHRINK_THRESHOLD);
        let small_buf_cap = small_buf.capacity();
        let mut small_fds = VecDeque::with_capacity(READ_FDS_SHRINK_THRESHOLD);
        let small_fds_cap = small_fds.capacity();

        maybe_shrink_read_buffers(&mut small_buf, &mut small_fds);
        assert_eq!(small_buf.capacity(), small_buf_cap);
        assert_eq!(small_fds.capacity(), small_fds_cap);

        // Empty oversized buffers shrink: read_buf -> READ_BUF_SHRINK_TARGET, read_fds -> 0.
        buf.clear();
        fds.clear();
        maybe_shrink_read_buffers(&mut buf, &mut fds);
        assert!(buf.capacity() >= READ_BUF_SHRINK_TARGET);
        assert!(buf.capacity() <= READ_BUF_SHRINK_THRESHOLD);
        assert_eq!(fds.capacity(), 0);
    }

    #[test]
    fn cancel_active_io_clears_and_shrinks_read_buffers_to_zero() {
        let (client_stream, _server_stream) = UnixStream::pair().unwrap();
        let mut buffered_bytes = Vec::with_capacity(READ_BUF_SHRINK_THRESHOLD * 2);
        buffered_bytes.extend_from_slice(&[1, 2, 3, 4]);
        let (tx, _rx) = UnixStream::pair().unwrap();
        let mut buffered_fds = VecDeque::with_capacity(READ_FDS_SHRINK_THRESHOLD * 2);
        buffered_fds.push_back(OwnedFd::from(tx));

        let mut conn = DbusConnection::<TestState>::from_handshake(
            DbusConnectionId::new(1),
            HandshakeResult {
                stream: client_stream,
                unique_name: ":1.50".to_string(),
                unix_fds_supported: true,
                buffered_bytes,
                buffered_fds,
            },
            callbacks(),
        )
        .unwrap();

        conn.cancel_active_io(&mut Dispatcher::default());
        assert!(conn.read_buf.is_empty());
        assert_eq!(conn.read_buf.capacity(), 0);
        assert!(conn.read_fds.is_empty());
        assert_eq!(conn.read_fds.capacity(), 0);
    }

    #[test]
    fn disarm_timer_noop_when_already_disarmed() {
        let (client_stream, _server_stream) = UnixStream::pair().unwrap();
        let mut conn = DbusConnection::<TestState>::from_handshake(
            DbusConnectionId::new(1),
            HandshakeResult {
                stream: client_stream,
                unique_name: ":1.50".to_string(),
                unix_fds_supported: true,
                buffered_bytes: Vec::new(),
                buffered_fds: VecDeque::new(),
            },
            callbacks(),
        )
        .unwrap();
        assert!(conn.armed_deadline.is_none());

        let armed = rustix::time::Itimerspec {
            it_interval: rustix::time::Timespec::default(),
            it_value: rustix::time::Timespec { tv_sec: 5, tv_nsec: 0 },
        };
        rustix::time::timerfd_settime(
            &conn.timer_fd,
            rustix::time::TimerfdTimerFlags::empty(),
            &armed,
        )
        .unwrap();

        // armed_deadline is None, so disarm_timer() must skip timerfd_settime.
        conn.disarm_timer();
        let current = rustix::time::timerfd_gettime(&conn.timer_fd).unwrap();
        assert!(current.it_value.tv_sec > 0 || current.it_value.tv_nsec > 0);

        // Once armed_deadline is Some(_), disarm_timer() disarms the timerfd and clears it.
        conn.armed_deadline = Some(Instant::now());
        conn.disarm_timer();
        let after = rustix::time::timerfd_gettime(&conn.timer_fd).unwrap();
        assert_eq!(after.it_value.tv_sec, 0);
        assert_eq!(after.it_value.tv_nsec, 0);
        assert!(conn.armed_deadline.is_none());
    }
}
