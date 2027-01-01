use {
    std::{
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
            unix::net::UnixStream,
        },
        path::PathBuf,
        time::Duration,
    },
    tema_ipc::{Event, LineBuffer, Reply, Request, Topic},
    tema_runner::{
        io_uring::{
            model::IoUringAction,
            ring::{ReadWriteCompleted, RingId},
        },
        Dispatcher, Model, ModelAction, ModelFailure, Redispatcher, RunnerState,
    },
};

use super::global_shortcuts::{GlobalShortcutPathEvent, GlobalShortcutsPathStore};

pub const IPC_WATCHER_INITIAL_BACKOFF: Duration = Duration::from_millis(200);
pub const IPC_WATCHER_MAX_BACKOFF: Duration = Duration::from_millis(1_000);
const IPC_READ_LEN: usize = 4 * 1024;

#[derive(Debug)]
pub enum PortalIpcEvent {
    SessionLockChanged(bool),
    OutputsChanged(Vec<tema_ipc::Output>),
    GlobalShortcut(GlobalShortcutPathEvent),
}

pub enum PortalIpcWatcherAction {
    Start,
    WriteComplete(RingId, std::io::Result<ReadWriteCompleted>),
    ReadComplete(RingId, std::io::Result<ReadWriteCompleted>),
    ReconnectTimerFired(RingId, std::io::Result<ReadWriteCompleted>),
    Stop,
}

impl ModelAction for PortalIpcWatcherAction {}

/// Single-socket `tema-ipc` subscription model driven by `tema-runner` `io_uring`
/// with `timerfd`-backed exponential reconnect backoff.
pub struct PortalIpcWatcherModel<S: RunnerState> {
    socket_path: PathBuf,
    gs_store: GlobalShortcutsPathStore,
    on_event: Redispatcher<PortalIpcEvent>,
    stream: Option<UnixStream>,
    write_op_id: Option<RingId>,
    read_op_id: Option<RingId>,
    timer_fd: Option<OwnedFd>,
    timer_op_id: Option<RingId>,
    lines: LineBuffer,
    backoff: Duration,
    stopped: bool,
    _state: std::marker::PhantomData<fn() -> S>,
}

impl<S: RunnerState> PortalIpcWatcherModel<S> {
    /// Creates a new IPC watcher model targeting `socket_path`.
    pub fn new(
        socket_path: PathBuf,
        gs_store: GlobalShortcutsPathStore,
        on_event: Redispatcher<PortalIpcEvent>,
    ) -> Self {
        Self {
            socket_path,
            gs_store,
            on_event,
            stream: None,
            write_op_id: None,
            read_op_id: None,
            timer_fd: None,
            timer_op_id: None,
            lines: LineBuffer::default(),
            backoff: IPC_WATCHER_INITIAL_BACKOFF,
            stopped: false,
            _state: std::marker::PhantomData,
        }
    }

    fn connect_and_subscribe(&mut self, dispatcher: &mut Dispatcher<S>) {
        if self.stopped || self.stream.is_some() || self.timer_op_id.is_some() {
            return;
        }
        let stream = match UnixStream::connect(&self.socket_path) {
            Ok(stream) => stream,
            Err(err) => {
                log::debug!("portal IPC watcher connect ({}): {err}", self.socket_path.display());
                self.schedule_reconnect(dispatcher);
                return;
            }
        };
        // Keep blocking mode so io_uring Write/ReadSome arm kernel poll without -EAGAIN loops.
        let _ = stream.set_nonblocking(false);
        let fd = stream.as_raw_fd();
        self.lines = LineBuffer::default();
        self.stream = Some(stream);

        let req = Request::Subscribe {
            events: vec![Topic::SessionLock, Topic::Outputs, Topic::GlobalShortcuts],
        };
        let bytes = tema_ipc::encode_line(&req);
        let write_id = RingId::fresh();
        self.write_op_id = Some(write_id);
        dispatcher.dispatch(IoUringAction::Write {
            id: Some(write_id),
            fd,
            offset: 0,
            buffer: bytes.into_boxed_slice(),
            dispatch_to: Redispatcher::to::<Self>(move |res| {
                PortalIpcWatcherAction::WriteComplete(write_id, res)
            }),
        });

        self.arm_read(dispatcher);
    }

    fn arm_read(&mut self, dispatcher: &mut Dispatcher<S>) {
        if self.stopped || self.read_op_id.is_some() {
            return;
        }
        let Some(stream) = self.stream.as_ref() else {
            return;
        };
        let read_id = RingId::fresh();
        self.read_op_id = Some(read_id);
        dispatcher.dispatch(IoUringAction::ReadSome {
            id: Some(read_id),
            fd: stream.as_raw_fd(),
            offset: 0,
            length: IPC_READ_LEN,
            dispatch_to: Redispatcher::to::<Self>(move |res| {
                PortalIpcWatcherAction::ReadComplete(read_id, res)
            }),
        });
    }

    fn handle_read_bytes(&mut self, bytes: &[u8], dispatcher: &mut Dispatcher<S>) -> bool {
        self.lines.push(bytes);
        loop {
            match self.lines.next_line() {
                Ok(None) => return true,
                Err(err) => {
                    log::warn!("portal IPC watcher line error: {err}");
                    return false;
                }
                Ok(Some(line)) => {
                    if let Ok(event) = serde_json::from_str::<Event>(&line) {
                        self.backoff = IPC_WATCHER_INITIAL_BACKOFF;
                        match event {
                            Event::SessionLock { locked } => {
                                dispatcher.redispatch_to(
                                    self.on_event.clone(),
                                    PortalIpcEvent::SessionLockChanged(locked),
                                );
                            }
                            Event::Outputs { outputs } => {
                                dispatcher.redispatch_to(
                                    self.on_event.clone(),
                                    PortalIpcEvent::OutputsChanged(outputs),
                                );
                            }
                            Event::GlobalShortcutActivated {
                                session_id,
                                shortcut_id,
                                timestamp_ms,
                            } => {
                                if let Some(session_handle) =
                                    self.gs_store.session_handle_for_id(&session_id)
                                {
                                    dispatcher.redispatch_to(
                                        self.on_event.clone(),
                                        PortalIpcEvent::GlobalShortcut(GlobalShortcutPathEvent {
                                            session_handle,
                                            shortcut_id,
                                            timestamp: timestamp_ms,
                                            activated: true,
                                        }),
                                    );
                                }
                            }
                            Event::GlobalShortcutDeactivated {
                                session_id,
                                shortcut_id,
                                timestamp_ms,
                            } => {
                                if let Some(session_handle) =
                                    self.gs_store.session_handle_for_id(&session_id)
                                {
                                    dispatcher.redispatch_to(
                                        self.on_event.clone(),
                                        PortalIpcEvent::GlobalShortcut(GlobalShortcutPathEvent {
                                            session_handle,
                                            shortcut_id,
                                            timestamp: timestamp_ms,
                                            activated: false,
                                        }),
                                    );
                                }
                            }
                            _ => {}
                        }
                    } else if let Ok(reply) = serde_json::from_str::<Reply>(&line) {
                        match reply {
                            Reply::Ok(_) => {
                                self.backoff = IPC_WATCHER_INITIAL_BACKOFF;
                            }
                            Reply::Error(msg) => {
                                log::warn!("portal IPC watcher subscribe rejected: {msg}");
                                return false;
                            }
                        }
                    } else {
                        log::debug!("ignoring unrecognized tema IPC line in portal watcher");
                    }
                }
            }
        }
    }

    fn disconnect(&mut self, dispatcher: &mut Dispatcher<S>) {
        if let Some(target) = self.write_op_id.take() {
            dispatcher.dispatch(IoUringAction::Cancel { target });
        }
        if let Some(target) = self.read_op_id.take() {
            dispatcher.dispatch(IoUringAction::Cancel { target });
        }
        drop(self.stream.take());
        self.lines = LineBuffer::default();
    }

    fn disconnect_and_reconnect(&mut self, dispatcher: &mut Dispatcher<S>) {
        self.disconnect(dispatcher);
        self.schedule_reconnect(dispatcher);
    }

    fn ensure_timer_fd(&mut self) -> Option<RawFd> {
        if let Some(fd) = self.timer_fd.as_ref() {
            return Some(fd.as_raw_fd());
        }
        let raw = unsafe { libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_CLOEXEC) };
        if raw < 0 {
            log::warn!(
                "portal IPC watcher timerfd_create failed: {}",
                std::io::Error::last_os_error()
            );
            return None;
        }
        // SAFETY: `timerfd_create` succeeded and returned a valid, uniquely owned fd.
        let owned = unsafe { OwnedFd::from_raw_fd(raw) };
        let raw_fd = owned.as_raw_fd();
        self.timer_fd = Some(owned);
        Some(raw_fd)
    }

    fn schedule_reconnect(&mut self, dispatcher: &mut Dispatcher<S>) {
        if self.stopped || self.timer_op_id.is_some() {
            return;
        }
        let Some(fd) = self.ensure_timer_fd() else {
            return;
        };
        let spec = duration_to_itimerspec(self.backoff);
        let rc = unsafe { libc::timerfd_settime(fd, 0, &spec, std::ptr::null_mut()) };
        if rc < 0 {
            log::warn!(
                "portal IPC watcher timerfd_settime failed: {}",
                std::io::Error::last_os_error()
            );
            return;
        }
        self.backoff = (self.backoff * 2).min(IPC_WATCHER_MAX_BACKOFF);

        let timer_id = RingId::fresh();
        self.timer_op_id = Some(timer_id);
        dispatcher.dispatch(IoUringAction::Read {
            id: Some(timer_id),
            fd,
            offset: 0,
            length: 8,
            dispatch_to: Redispatcher::to::<Self>(move |res| {
                PortalIpcWatcherAction::ReconnectTimerFired(timer_id, res)
            }),
        });
    }

    fn stop(&mut self, dispatcher: &mut Dispatcher<S>) {
        self.stopped = true;
        if let Some(fd) = self.timer_fd.as_ref() {
            let zero = libc::itimerspec {
                it_interval: libc::timespec { tv_sec: 0, tv_nsec: 0 },
                it_value: libc::timespec { tv_sec: 0, tv_nsec: 0 },
            };
            unsafe { libc::timerfd_settime(fd.as_raw_fd(), 0, &zero, std::ptr::null_mut()) };
        }
        if let Some(target) = self.write_op_id.take() {
            dispatcher.dispatch(IoUringAction::Cancel { target });
        }
        if let Some(target) = self.read_op_id.take() {
            dispatcher.dispatch(IoUringAction::Cancel { target });
        }
        if let Some(target) = self.timer_op_id.take() {
            dispatcher.dispatch(IoUringAction::Cancel { target });
        }
        drop(self.stream.take());
        drop(self.timer_fd.take());
        self.lines = LineBuffer::default();
    }
}

fn duration_to_itimerspec(d: Duration) -> libc::itimerspec {
    let d = d.max(Duration::from_micros(1));
    libc::itimerspec {
        it_interval: libc::timespec { tv_sec: 0, tv_nsec: 0 },
        it_value: libc::timespec {
            tv_sec: d.as_secs() as libc::time_t,
            tv_nsec: d.subsec_nanos() as libc::c_long,
        },
    }
}

impl<S: RunnerState> Model for PortalIpcWatcherModel<S> {
    type State = S;
    type Action = PortalIpcWatcherAction;
    const START: Option<Self::Action> = Some(PortalIpcWatcherAction::Start);
    const STOP: Option<Self::Action> = Some(PortalIpcWatcherAction::Stop);

    fn process(
        &mut self,
        _state: &mut Self::State,
        action: Self::Action,
        dispatcher: &mut Dispatcher<Self::State>,
    ) -> Result<(), ModelFailure> {
        match action {
            PortalIpcWatcherAction::Start => self.connect_and_subscribe(dispatcher),
            PortalIpcWatcherAction::WriteComplete(id, res) => {
                if self.write_op_id != Some(id) {
                    return Ok(());
                }
                self.write_op_id = None;
                if self.stopped {
                    return Ok(());
                }
                if let Err(err) = res {
                    log::debug!("portal IPC watcher write error: {err}");
                    self.disconnect_and_reconnect(dispatcher);
                }
            }
            PortalIpcWatcherAction::ReadComplete(id, res) => {
                if self.read_op_id != Some(id) {
                    return Ok(());
                }
                self.read_op_id = None;
                if self.stopped {
                    return Ok(());
                }
                match res {
                    Ok(completed) => {
                        if self.handle_read_bytes(&completed.buffer, dispatcher) {
                            self.arm_read(dispatcher);
                        } else {
                            self.disconnect_and_reconnect(dispatcher);
                        }
                    }
                    Err(err) => {
                        log::debug!("portal IPC watcher read error: {err}");
                        self.disconnect_and_reconnect(dispatcher);
                    }
                }
            }
            PortalIpcWatcherAction::ReconnectTimerFired(id, res) => {
                if self.timer_op_id != Some(id) {
                    return Ok(());
                }
                self.timer_op_id = None;
                if self.stopped {
                    return Ok(());
                }
                match res {
                    Ok(_) => self.connect_and_subscribe(dispatcher),
                    Err(err) => {
                        log::debug!("portal IPC watcher timerfd read error: {err}");
                        self.schedule_reconnect(dispatcher);
                    }
                }
            }
            PortalIpcWatcherAction::Stop => self.stop(dispatcher),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use {
        std::{
            cell::RefCell,
            io::{BufRead, BufReader, Write},
            os::unix::net::UnixListener,
            path::PathBuf,
            rc::Rc,
            sync::{
                atomic::{AtomicU64, Ordering},
                mpsc,
            },
            time::Instant,
        },
        tema_ipc::{encode_line, Event, Output, Reply, Request, Response, Topic},
        tema_runner::{
            io_uring::model::IoUringState,
            runner::{DefaultShutdown, Runner, RunnerState, ShutdownReason},
            Dispatcher, Model, ModelAction, ModelFailure, Redispatcher,
        },
    };

    use super::{
        GlobalShortcutPathEvent, GlobalShortcutsPathStore, PortalIpcEvent, PortalIpcWatcherAction,
        PortalIpcWatcherModel, IPC_WATCHER_INITIAL_BACKOFF,
    };

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_output() -> Output {
        Output {
            name: "DP-1".to_string(),
            make: "TestMake".to_string(),
            model: "TestModel".to_string(),
            description: "Test Output".to_string(),
            enabled: true,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            refresh_mhz: 60_000,
            scale: 1.0,
            active_workspace: Some("1".to_string()),
            powered: true,
            modes: Vec::new(),
            mirror_of: None,
            supersample: None,
        }
    }

    struct TestState;

    impl RunnerState for TestState {
        type Shutdown = DefaultShutdown;
    }

    enum CollectorAction {
        IpcEvent(PortalIpcEvent),
        StopImmediately,
    }

    impl ModelAction for CollectorAction {}

    struct CollectorModel {
        events: Rc<RefCell<Vec<PortalIpcEvent>>>,
        quit_after: usize,
    }

    impl Model for CollectorModel {
        type State = TestState;
        type Action = CollectorAction;

        fn process(
            &mut self,
            _state: &mut Self::State,
            action: Self::Action,
            dispatcher: &mut Dispatcher<Self::State>,
        ) -> Result<(), ModelFailure> {
            match action {
                CollectorAction::IpcEvent(ev) => {
                    let mut events = self.events.borrow_mut();
                    events.push(ev);
                    if events.len() >= self.quit_after {
                        dispatcher.dispatch(PortalIpcWatcherAction::Stop);
                        dispatcher.request_shutdown(ShutdownReason::Quit);
                    }
                }
                CollectorAction::StopImmediately => {
                    dispatcher.dispatch(PortalIpcWatcherAction::Stop);
                    dispatcher.request_shutdown(ShutdownReason::Quit);
                }
            }
            Ok(())
        }
    }

    #[test]
    fn subscribes_all_three_topics_and_forwards_events_over_io_uring() {
        let tmp_dir = unique_temp_dir("tema-portal-ipc-watcher-test");
        let sock_path = tmp_dir.join("tema.ipc.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let gs_store = GlobalShortcutsPathStore::load_path(tmp_dir.join("gs.json"));
        let active_session = "/org/freedesktop/portal/desktop/session/1/s_active".to_string();
        assert!(gs_store.insert_session(active_session.clone(), "org.example.App".to_string()));

        let (done_tx, done_rx) = mpsc::channel::<()>();
        let active_srv = active_session.clone();
        let server_handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let req: Request = serde_json::from_str(line.trim_end()).unwrap();
            assert_eq!(
                req,
                Request::Subscribe {
                    events: vec![Topic::SessionLock, Topic::Outputs, Topic::GlobalShortcuts],
                }
            );

            stream
                .write_all(&encode_line(&Reply::Ok(Response::Subscribed)))
                .unwrap();
            stream
                .write_all(&encode_line(&Event::SessionLock { locked: true }))
                .unwrap();
            stream
                .write_all(&encode_line(&Event::Outputs { outputs: vec![sample_output()] }))
                .unwrap();
            stream
                .write_all(&encode_line(&Event::GlobalShortcutActivated {
                    session_id: "/org/freedesktop/portal/desktop/session/1/unknown".to_string(),
                    shortcut_id: "ignored".to_string(),
                    timestamp_ms: 10,
                }))
                .unwrap();
            stream
                .write_all(&encode_line(&Event::GlobalShortcutActivated {
                    session_id: active_srv.clone(),
                    shortcut_id: "toggle".to_string(),
                    timestamp_ms: 321,
                }))
                .unwrap();
            stream
                .write_all(&encode_line(&Event::GlobalShortcutDeactivated {
                    session_id: active_srv,
                    shortcut_id: "toggle".to_string(),
                    timestamp_ms: 654,
                }))
                .unwrap();
            stream.flush().unwrap();
            let _ = done_rx.recv();
        });

        let events = Rc::new(RefCell::new(Vec::new()));
        let mut runner = Runner::with_state(TestState);
        runner.add_model(Box::new(IoUringState::<TestState>::try_new().unwrap()));
        runner.add_model(Box::new(PortalIpcWatcherModel::<TestState>::new(
            sock_path,
            gs_store.clone(),
            Redispatcher::to::<CollectorModel>(CollectorAction::IpcEvent),
        )));
        runner.add_model(Box::new(CollectorModel { events: Rc::clone(&events), quit_after: 4 }));

        let mut dispatcher = Dispatcher::default();
        dispatcher.dispatch(PortalIpcWatcherAction::Start);
        // Duplicate Start must be idempotent.
        dispatcher.dispatch(PortalIpcWatcherAction::Start);
        let outcome = runner.run(dispatcher);
        let _ = done_tx.send(());
        server_handle.join().unwrap();

        assert_eq!(outcome.reason, ShutdownReason::Quit);
        assert_eq!(outcome.code, 0);

        let collected = events.borrow();
        assert_eq!(collected.len(), 4);
        assert!(matches!(collected[0], PortalIpcEvent::SessionLockChanged(true)));
        match &collected[1] {
            PortalIpcEvent::OutputsChanged(outputs) => {
                assert_eq!(outputs.len(), 1);
                assert_eq!(outputs[0].name, "DP-1");
            }
            other => panic!("expected OutputsChanged, got {other:?}"),
        }
        match &collected[2] {
            PortalIpcEvent::GlobalShortcut(ev) => {
                assert_eq!(
                    ev,
                    &GlobalShortcutPathEvent {
                        session_handle: active_session.clone(),
                        shortcut_id: "toggle".to_string(),
                        timestamp: 321,
                        activated: true,
                    }
                );
            }
            other => panic!("expected GlobalShortcut activated, got {other:?}"),
        }
        match &collected[3] {
            PortalIpcEvent::GlobalShortcut(ev) => {
                assert_eq!(
                    ev,
                    &GlobalShortcutPathEvent {
                        session_handle: active_session,
                        shortcut_id: "toggle".to_string(),
                        timestamp: 654,
                        activated: false,
                    }
                );
            }
            other => panic!("expected GlobalShortcut deactivated, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn reconnects_via_timerfd_after_peer_disconnect_and_stop_cancels_timer() {
        let tmp_dir = unique_temp_dir("tema-portal-ipc-reconnect-test");
        let sock_path = tmp_dir.join("tema.ipc.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let (done_tx, done_rx) = mpsc::channel::<()>();
        let server_handle = std::thread::spawn(move || {
            // First connection: accept and immediately drop to trigger reconnect backoff.
            let (stream1, _) = listener.accept().unwrap();
            drop(stream1);

            // Second connection after timerfd backoff fires: read subscribe and emit an event.
            let (mut stream2, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream2.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let req: Request = serde_json::from_str(line.trim_end()).unwrap();
            assert_eq!(
                req,
                Request::Subscribe {
                    events: vec![Topic::SessionLock, Topic::Outputs, Topic::GlobalShortcuts],
                }
            );
            stream2
                .write_all(&encode_line(&Reply::Ok(Response::Subscribed)))
                .unwrap();
            stream2
                .write_all(&encode_line(&Event::SessionLock { locked: false }))
                .unwrap();
            stream2.flush().unwrap();
            let _ = done_rx.recv();
        });

        let gs_store = GlobalShortcutsPathStore::load_path(tmp_dir.join("gs.json"));
        let events = Rc::new(RefCell::new(Vec::new()));
        let mut runner = Runner::with_state(TestState);
        runner.add_model(Box::new(IoUringState::<TestState>::try_new().unwrap()));
        runner.add_model(Box::new(PortalIpcWatcherModel::<TestState>::new(
            sock_path,
            gs_store.clone(),
            Redispatcher::to::<CollectorModel>(CollectorAction::IpcEvent),
        )));
        runner.add_model(Box::new(CollectorModel { events: Rc::clone(&events), quit_after: 1 }));

        let mut dispatcher = Dispatcher::default();
        dispatcher.dispatch(PortalIpcWatcherAction::Start);
        let outcome = runner.run(dispatcher);
        let _ = done_tx.send(());
        server_handle.join().unwrap();

        assert_eq!(outcome.reason, ShutdownReason::Quit);
        assert_eq!(outcome.code, 0);
        let collected = events.borrow();
        assert_eq!(collected.len(), 1);
        assert!(matches!(collected[0], PortalIpcEvent::SessionLockChanged(false)));

        // Second sub-case: Stop while backoff timer is armed must exit Runner immediately
        // without waiting for the 200 ms timerfd.
        let missing_sock = tmp_dir.join("missing.ipc.sock");
        let events_stop = Rc::new(RefCell::new(Vec::new()));
        let mut stop_runner = Runner::with_state(TestState);
        stop_runner.add_model(Box::new(IoUringState::<TestState>::try_new().unwrap()));
        stop_runner.add_model(Box::new(PortalIpcWatcherModel::<TestState>::new(
            missing_sock,
            gs_store,
            Redispatcher::to::<CollectorModel>(CollectorAction::IpcEvent),
        )));
        stop_runner
            .add_model(Box::new(CollectorModel { events: Rc::clone(&events_stop), quit_after: 1 }));

        let mut stop_dispatcher = Dispatcher::default();
        stop_dispatcher.dispatch(PortalIpcWatcherAction::Start);
        // Duplicate Start while timerfd is armed must also be a no-op.
        stop_dispatcher.dispatch(PortalIpcWatcherAction::Start);
        stop_dispatcher.dispatch(CollectorAction::StopImmediately);
        let started_at = Instant::now();
        let stop_outcome = stop_runner.run(stop_dispatcher);
        let elapsed = started_at.elapsed();

        assert_eq!(stop_outcome.reason, ShutdownReason::Quit);
        assert_eq!(stop_outcome.code, 0);
        assert!(
            elapsed < IPC_WATCHER_INITIAL_BACKOFF / 2,
            "expected immediate Stop without waiting for backoff timer, elapsed={elapsed:?}"
        );
        assert!(events_stop.borrow().is_empty());

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
