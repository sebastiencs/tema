use std::{
    collections::HashMap,
    io::{ErrorKind, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use {
    nix::poll::{poll, PollFd, PollFlags, PollTimeout},
    tema_ipc::{encode_line, socket_path, Event, LineBuffer, Reply, Request, Response, Topic},
    zbus::{object_server::SignalEmitter, ObjectPath, OwnedObjectPath, OwnedVariant, Variant},
};

use {
    super::{
        request::{CloseCallback, PortalRegistry},
        RESPONSE_OTHER, RESPONSE_SUCCESS,
    },
    crate::system::{LOGIN1_DEST, LOGIN1_MANAGER_IFACE, LOGIN1_MANAGER_PATH},
};

pub const INHIBIT_FLAG_LOGOUT: u32 = 1;
pub const INHIBIT_FLAG_USER_SWITCH: u32 = 2;
pub const INHIBIT_FLAG_SUSPEND: u32 = 4;
pub const INHIBIT_FLAG_IDLE: u32 = 8;

pub const SESSION_STATE_RUNNING: u32 = 1;

const WATCHER_POLL_TIMEOUT_MS: u16 = 200;
const WATCHER_INITIAL_BACKOFF_MS: u64 = 200;
const WATCHER_MAX_BACKOFF_MS: u64 = 1_000;
const WATCHER_STOP_SLICE_MS: u64 = 100;
const WATCHER_WRITE_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug)]
pub enum InhibitWork {
    AcquireIdle { token: String },
    ReleaseIdle { token: String },
}

/// Maps `Inhibit` flags to `org.freedesktop.login1.Manager.Inhibit`'s `what` string.
/// Returns `None` if none of `LOGOUT | USER_SWITCH | SUSPEND` are set.
pub fn login1_what_for_flags(flags: u32) -> Option<&'static str> {
    let want_shutdown = (flags & (INHIBIT_FLAG_LOGOUT | INHIBIT_FLAG_USER_SWITCH)) != 0;
    let want_sleep = (flags & INHIBIT_FLAG_SUSPEND) != 0;
    match (want_shutdown, want_sleep) {
        (true, true) => Some("shutdown:sleep"),
        (true, false) => Some("shutdown"),
        (false, true) => Some("sleep"),
        (false, false) => None,
    }
}

/// Builds the `StateChanged` `a{sv}` vardict with:
/// - `"screensaver-active"`: `bool`
/// - `"session-state"`: `SESSION_STATE_RUNNING` (`1u32`)
pub fn build_state_changed_map(screensaver_active: bool) -> HashMap<String, OwnedVariant> {
    HashMap::from([
        ("screensaver-active".to_string(), OwnedVariant::from(screensaver_active)),
        ("session-state".to_string(), OwnedVariant::from(SESSION_STATE_RUNNING)),
    ])
}

#[derive(Default)]
struct InhibitMonitorState {
    sessions: HashMap<String, OwnedObjectPath>,
    screensaver_active: bool,
}

/// Tracks active `org.freedesktop.impl.portal.Inhibit` monitoring sessions and
/// the current compositor lock state so `StateChanged` signals only fire on transitions.
#[derive(Clone, Default)]
pub struct InhibitMonitorStore {
    inner: Arc<Mutex<InhibitMonitorState>>,
}

impl InhibitMonitorStore {
    /// Creates an empty `InhibitMonitorStore` with `screensaver_active = false`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers an exported `session_handle` as an active monitor session.
    pub fn insert_session(&self, session_handle: OwnedObjectPath) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .sessions
            .insert(session_handle.as_str().to_string(), session_handle);
    }

    /// Removes `session_handle` when its `PortalSession` is closed.
    pub fn remove_session(&self, session_handle: &ObjectPath<'_>) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.sessions.remove(session_handle.as_str());
    }

    /// Returns the current `screensaver_active` state.
    pub fn screensaver_active(&self) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.screensaver_active
    }

    /// Updates `screensaver_active`; returns `Some(active_sessions)` if the value changed,
    /// or `None` if unchanged.
    pub fn set_screensaver_active(&self, locked: bool) -> Option<Vec<OwnedObjectPath>> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if guard.screensaver_active == locked {
            return None;
        }
        guard.screensaver_active = locked;
        Some(guard.sessions.values().cloned().collect())
    }

    /// Returns a snapshot of all currently registered monitor session handles.
    pub fn active_sessions(&self) -> Vec<OwnedObjectPath> {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.sessions.values().cloned().collect()
    }
}

fn unwrap_variant<'a, 'b>(mut v: &'a Variant<'b>) -> &'a Variant<'b> {
    while let Variant::Variant(inner) = v {
        v = inner.as_ref();
    }
    v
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

async fn login1_inhibit(what: &str, who: &str, why: &str) -> Result<zbus::OwnedFd, String> {
    let sys_conn = zbus::Connection::system().await.map_err(|err| {
        log::warn!("login1 Inhibit({what}) skipped: system D-Bus unavailable: {err}");
        format!("system D-Bus unavailable: {err}")
    })?;
    let reply = sys_conn
        .call_method(
            Some(LOGIN1_DEST),
            LOGIN1_MANAGER_PATH,
            Some(LOGIN1_MANAGER_IFACE),
            "Inhibit",
            &(what, who, why, "block"),
        )
        .await
        .map_err(|err| {
            log::warn!("login1 Manager.Inhibit({what}, {who}) failed: {err}");
            format!("login1 Manager.Inhibit failed: {err}")
        })?;
    reply.body().deserialize::<zbus::OwnedFd>().map_err(|err| {
        log::warn!("login1 Manager.Inhibit returned invalid fd: {err}");
        format!("login1 Manager.Inhibit returned invalid fd: {err}")
    })
}

#[derive(Default)]
struct IdleAcquireState {
    acquired: bool,
    closed: bool,
}

impl IdleAcquireState {
    fn acquire_if_open(
        state: &Mutex<Self>,
        tx: &async_channel::Sender<InhibitWork>,
        wakeup_fd: &OwnedFd,
        token: String,
    ) {
        let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
        if !guard.closed {
            let _ = tx.try_send(InhibitWork::AcquireIdle { token });
            write_wakeup_byte(wakeup_fd);
            guard.acquired = true;
        }
    }

    fn close(
        state: &Mutex<Self>,
        tx: &async_channel::Sender<InhibitWork>,
        wakeup_fd: &OwnedFd,
        token: String,
    ) {
        let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
        guard.closed = true;
        if guard.acquired {
            let _ = tx.try_send(InhibitWork::ReleaseIdle { token });
            write_wakeup_byte(wakeup_fd);
        }
    }
}

/// D-Bus implementation of `org.freedesktop.impl.portal.Inhibit` (backing frontend v3).
#[derive(Clone)]
pub struct InhibitPortal {
    registry: PortalRegistry,
    monitor_store: InhibitMonitorStore,
    idle_target: Option<(async_channel::Sender<InhibitWork>, Arc<OwnedFd>)>,
}

impl InhibitPortal {
    /// `idle_target` is `Some((inhibit_tx, wakeup_fd))` when the Wayland worker is available,
    /// or `None` in headless mode (so `login1` and `CreateMonitor`/`StateChanged` still work).
    pub fn new(
        registry: PortalRegistry,
        monitor_store: InhibitMonitorStore,
        idle_target: Option<(async_channel::Sender<InhibitWork>, Arc<OwnedFd>)>,
    ) -> Self {
        Self { registry, monitor_store, idle_target }
    }

    /// Returns a reference to the shared monitor store.
    pub fn monitor_store(&self) -> &InhibitMonitorStore {
        &self.monitor_store
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Inhibit")]
impl InhibitPortal {
    async fn inhibit(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        handle: OwnedObjectPath,
        app_id: String,
        _window: String,
        flags: u32,
        options: HashMap<String, OwnedVariant>,
    ) -> zbus::fdo::Result<()> {
        let reason = options
            .get("reason")
            .and_then(|v| <&str>::try_from(unwrap_variant(v)).ok())
            .filter(|s| !s.is_empty())
            .unwrap_or("Application requested inhibition")
            .to_string();

        let login1_fd = if let Some(what) = login1_what_for_flags(flags) {
            let who = if app_id.is_empty() { "xdg-desktop-portal-tema" } else { &app_id };
            login1_inhibit(what, who, &reason).await.ok()
        } else {
            None
        };

        let idle_target =
            if (flags & INHIBIT_FLAG_IDLE) != 0 { self.idle_target.clone() } else { None };
        let token = handle.as_str().to_string();
        let idle_state = Arc::new(Mutex::new(IdleAcquireState::default()));
        let close_state = Arc::clone(&idle_state);
        let close_idle = idle_target.clone();
        let close_token = token.clone();
        let close_cb: CloseCallback = Box::new(move || {
            drop(login1_fd);
            if let Some((tx, wakeup_fd)) = close_idle {
                IdleAcquireState::close(&close_state, &tx, &wakeup_fd, close_token);
            }
        });

        self.registry
            .export_request(conn, handle, close_cb)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;

        if let Some((tx, wakeup_fd)) = idle_target {
            IdleAcquireState::acquire_if_open(&idle_state, &tx, &wakeup_fd, token);
        }

        Ok(())
    }

    async fn create_monitor(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        _handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _window: String,
    ) -> zbus::fdo::Result<u32> {
        let close_store = self.monitor_store.clone();
        let close_session = session_handle.clone();
        let close_cb: CloseCallback = Box::new(move || {
            close_store.remove_session(&close_session);
        });

        self.monitor_store.insert_session(session_handle.clone());
        if let Err(err) = self
            .registry
            .export_session(conn, session_handle.clone(), close_cb)
            .await
        {
            self.monitor_store.remove_session(&session_handle);
            log::warn!("failed to export Inhibit monitor session at {session_handle}: {err}");
            return Ok(RESPONSE_OTHER);
        }

        let screensaver_active = self.monitor_store.screensaver_active();
        if let Err(err) = Self::state_changed(
            &emitter,
            session_handle.as_ref(),
            build_state_changed_map(screensaver_active),
        )
        .await
        {
            log::warn!("failed to emit initial Inhibit.StateChanged for {session_handle}: {err}");
        }

        Ok(RESPONSE_SUCCESS)
    }

    async fn query_end_response(&self, session_handle: OwnedObjectPath) -> zbus::fdo::Result<()> {
        log::debug!("Inhibit.QueryEndResponse acknowledged for {session_handle}");
        Ok(())
    }

    #[zbus(signal)]
    pub async fn state_changed(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        state: HashMap<String, OwnedVariant>,
    ) -> zbus::Result<()>;
}

enum WatchConnectionOutcome {
    Disconnected { saw_traffic: bool },
    ChannelClosed,
}

fn sleep_interruptible(duration: Duration, stop_flag: &AtomicBool) {
    let slice = Duration::from_millis(WATCHER_STOP_SLICE_MS);
    let deadline = Instant::now() + duration;
    while !stop_flag.load(Ordering::Acquire) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        std::thread::sleep((deadline - now).min(slice));
    }
}

fn process_watcher_lines(
    read_buf: &mut LineBuffer,
    lock_tx: &async_channel::Sender<bool>,
    saw_traffic: &mut bool,
) -> Result<bool, String> {
    while let Some(line) = read_buf
        .next_line()
        .map_err(|err| format!("IPC line error: {err}"))?
    {
        if let Ok(Event::SessionLock { locked }) = serde_json::from_str::<Event>(&line) {
            *saw_traffic = true;
            if lock_tx.send_blocking(locked).is_err() {
                return Ok(false);
            }
            continue;
        }
        match serde_json::from_str::<Reply>(&line) {
            Ok(Reply::Ok(Response::Subscribed)) => {
                *saw_traffic = true;
            }
            Ok(Reply::Error(msg)) => {
                return Err(format!("subscribe rejected: {msg}"));
            }
            Ok(Reply::Ok(_)) => {
                *saw_traffic = true;
            }
            Err(err) => {
                log::debug!("ignoring unparseable tema IPC line in session-lock watcher: {err}");
            }
        }
    }
    Ok(true)
}

fn watch_session_lock_connection(
    sock_path: &Path,
    lock_tx: &async_channel::Sender<bool>,
    stop_flag: &AtomicBool,
) -> Result<WatchConnectionOutcome, String> {
    let mut stream =
        UnixStream::connect(sock_path).map_err(|err| format!("connect failed: {err}"))?;
    stream
        .set_write_timeout(Some(WATCHER_WRITE_TIMEOUT))
        .map_err(|err| format!("set write timeout failed: {err}"))?;

    let req = Request::Subscribe { events: vec![Topic::SessionLock] };
    stream
        .write_all(&encode_line(&req))
        .map_err(|err| format!("write subscribe failed: {err}"))?;
    stream
        .flush()
        .map_err(|err| format!("flush subscribe failed: {err}"))?;
    stream
        .set_nonblocking(true)
        .map_err(|err| format!("set nonblocking failed: {err}"))?;

    let mut read_buf = LineBuffer::default();
    let mut buf = [0u8; 4096];
    let mut saw_traffic = false;

    while !stop_flag.load(Ordering::Acquire) {
        let mut fds = [PollFd::new(stream.as_fd(), PollFlags::POLLIN)];
        match poll(&mut fds, PollTimeout::from(WATCHER_POLL_TIMEOUT_MS)) {
            Ok(0) => continue,
            Ok(_) => {}
            Err(nix::errno::Errno::EINTR) => continue,
            Err(err) => {
                log::debug!("session-lock watcher poll failed: {err}");
                return Ok(WatchConnectionOutcome::Disconnected { saw_traffic });
            }
        }

        loop {
            match stream.read(&mut buf) {
                Ok(0) => {
                    return Ok(WatchConnectionOutcome::Disconnected { saw_traffic });
                }
                Ok(n) => {
                    read_buf.push(&buf[..n]);
                    match process_watcher_lines(&mut read_buf, lock_tx, &mut saw_traffic) {
                        Ok(true) => {}
                        Ok(false) => return Ok(WatchConnectionOutcome::ChannelClosed),
                        Err(err) => {
                            log::debug!("session-lock watcher stream error: {err}");
                            return Ok(WatchConnectionOutcome::Disconnected { saw_traffic });
                        }
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) => {
                    log::debug!("session-lock watcher read error: {err}");
                    return Ok(WatchConnectionOutcome::Disconnected { saw_traffic });
                }
            }
        }
    }

    Ok(WatchConnectionOutcome::Disconnected { saw_traffic })
}

fn run_session_lock_watcher_loop(
    sock_path: &Path,
    lock_tx: &async_channel::Sender<bool>,
    stop_flag: &AtomicBool,
) {
    let mut backoff_ms = WATCHER_INITIAL_BACKOFF_MS;
    while !stop_flag.load(Ordering::Acquire) {
        match watch_session_lock_connection(sock_path, lock_tx, stop_flag) {
            Ok(WatchConnectionOutcome::ChannelClosed) => break,
            Ok(WatchConnectionOutcome::Disconnected { saw_traffic }) => {
                if saw_traffic {
                    backoff_ms = WATCHER_INITIAL_BACKOFF_MS;
                }
            }
            Err(err) => {
                log::debug!("session-lock watcher connect ({}): {err}", sock_path.display());
            }
        }

        if stop_flag.load(Ordering::Acquire) {
            break;
        }
        sleep_interruptible(Duration::from_millis(backoff_ms), stop_flag);
        backoff_ms = (backoff_ms * 2).min(WATCHER_MAX_BACKOFF_MS);
    }
}

/// Spawns a background thread subscribing to `tema-ipc` `Topic::SessionLock` and forwarding
/// lock/unlock transitions to `lock_tx` until `stop_flag` is raised or `lock_tx` closes.
pub fn spawn_session_lock_watcher(
    lock_tx: async_channel::Sender<bool>,
    stop_flag: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("portal-session-lock".to_string())
        .spawn(move || {
            run_session_lock_watcher_loop(&socket_path(), &lock_tx, &stop_flag);
        })
        .expect("spawn portal-session-lock watcher thread")
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader},
        os::unix::net::UnixListener,
        path::PathBuf,
    };

    use super::*;

    #[test]
    fn login1_what_for_flags_maps_all_combinations() {
        assert_eq!(login1_what_for_flags(0), None);
        assert_eq!(login1_what_for_flags(INHIBIT_FLAG_IDLE), None);
        assert_eq!(login1_what_for_flags(INHIBIT_FLAG_LOGOUT), Some("shutdown"));
        assert_eq!(login1_what_for_flags(INHIBIT_FLAG_USER_SWITCH), Some("shutdown"));
        assert_eq!(
            login1_what_for_flags(INHIBIT_FLAG_LOGOUT | INHIBIT_FLAG_USER_SWITCH),
            Some("shutdown")
        );
        assert_eq!(login1_what_for_flags(INHIBIT_FLAG_SUSPEND), Some("sleep"));
        assert_eq!(
            login1_what_for_flags(INHIBIT_FLAG_LOGOUT | INHIBIT_FLAG_SUSPEND),
            Some("shutdown:sleep")
        );
        assert_eq!(
            login1_what_for_flags(
                INHIBIT_FLAG_LOGOUT
                    | INHIBIT_FLAG_USER_SWITCH
                    | INHIBIT_FLAG_SUSPEND
                    | INHIBIT_FLAG_IDLE
            ),
            Some("shutdown:sleep")
        );
        assert_eq!(login1_what_for_flags(INHIBIT_FLAG_SUSPEND | INHIBIT_FLAG_IDLE), Some("sleep"));
    }

    #[test]
    fn build_state_changed_map_contains_screensaver_active_and_running_state() {
        let unlocked = build_state_changed_map(false);
        assert_eq!(unlocked.len(), 2);
        assert!(!bool::try_from(&unlocked["screensaver-active"]).unwrap());
        assert_eq!(u32::try_from(&unlocked["session-state"]).unwrap(), SESSION_STATE_RUNNING);

        let locked = build_state_changed_map(true);
        assert_eq!(locked.len(), 2);
        assert!(bool::try_from(&locked["screensaver-active"]).unwrap());
        assert_eq!(u32::try_from(&locked["session-state"]).unwrap(), SESSION_STATE_RUNNING);
    }

    #[test]
    fn monitor_store_tracks_sessions_and_screensaver_state() {
        let store = InhibitMonitorStore::new();
        assert!(!store.screensaver_active());
        assert!(store.active_sessions().is_empty());

        let s1 = OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/session/1/s1").unwrap();
        let s2 = OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/session/1/s2").unwrap();
        store.insert_session(s1.clone());
        store.insert_session(s2.clone());
        assert_eq!(store.active_sessions().len(), 2);

        // Unchanged value returns None.
        assert_eq!(store.set_screensaver_active(false), None);
        assert!(!store.screensaver_active());

        // Transition returns all active sessions.
        let notified = store
            .set_screensaver_active(true)
            .expect("changed false -> true");
        assert_eq!(notified.len(), 2);
        assert!(notified.contains(&s1));
        assert!(notified.contains(&s2));
        assert!(store.screensaver_active());

        // Duplicate true returns None.
        assert_eq!(store.set_screensaver_active(true), None);

        // Removing a session updates the notified set on subsequent transition.
        store.remove_session(&s1);
        assert_eq!(store.active_sessions(), vec![s2.clone()]);
        let notified2 = store
            .set_screensaver_active(false)
            .expect("changed true -> false");
        assert_eq!(notified2, vec![s2]);
    }

    #[test]
    fn session_lock_watcher_forwards_events_and_stops_cleanly() {
        let tmp_dir =
            std::env::temp_dir().join(format!("tema-inhibit-watcher-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let sock_path: PathBuf = tmp_dir.join("tema.ipc.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server_handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let req: Request = serde_json::from_str(line.trim_end()).unwrap();
            assert_eq!(req, Request::Subscribe { events: vec![Topic::SessionLock] });

            stream
                .write_all(&encode_line(&Reply::Ok(Response::Subscribed)))
                .unwrap();
            stream
                .write_all(&encode_line(&Event::SessionLock { locked: true }))
                .unwrap();
            stream
                .write_all(&encode_line(&Event::SessionLock { locked: false }))
                .unwrap();
            stream.flush().unwrap();

            // Keep connection open briefly until test finishes reading.
            std::thread::sleep(Duration::from_millis(250));
        });

        let (lock_tx, lock_rx) = async_channel::unbounded();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_flag);
        let sock_bg = sock_path.clone();
        let watcher = std::thread::spawn(move || {
            run_session_lock_watcher_loop(&sock_bg, &lock_tx, &stop_bg);
        });

        assert!(lock_rx.recv_blocking().unwrap());
        assert!(!lock_rx.recv_blocking().unwrap());

        stop_flag.store(true, Ordering::Release);
        watcher.join().unwrap();
        server_handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    fn make_wakeup_pipe() -> (OwnedFd, OwnedFd) {
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) }, 0);
        use std::os::fd::FromRawFd;
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    fn drain_wakeup_bytes(read_fd: &OwnedFd) -> usize {
        let mut buf = [0u8; 16];
        let n = unsafe { libc::read(read_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            0
        } else {
            n as usize
        }
    }

    #[test]
    fn idle_acquire_state_normal_acquire_then_close() {
        let (tx, rx) = async_channel::unbounded();
        let (read_fd, write_fd) = make_wakeup_pipe();
        let state = Mutex::new(IdleAcquireState::default());

        IdleAcquireState::acquire_if_open(&state, &tx, &write_fd, "req-1".to_string());
        assert!(
            matches!(rx.try_recv(), Ok(InhibitWork::AcquireIdle { ref token }) if token == "req-1")
        );
        assert_eq!(drain_wakeup_bytes(&read_fd), 1);

        IdleAcquireState::close(&state, &tx, &write_fd, "req-1".to_string());
        assert!(
            matches!(rx.try_recv(), Ok(InhibitWork::ReleaseIdle { ref token }) if token == "req-1")
        );
        assert_eq!(drain_wakeup_bytes(&read_fd), 1);
    }

    #[test]
    fn idle_acquire_state_close_before_acquire_drops_both_messages() {
        let (tx, rx) = async_channel::unbounded();
        let (read_fd, write_fd) = make_wakeup_pipe();
        let state = Mutex::new(IdleAcquireState::default());

        // Close arrives before acquire_if_open: neither ReleaseIdle nor AcquireIdle is sent.
        IdleAcquireState::close(&state, &tx, &write_fd, "req-2".to_string());
        assert!(rx.try_recv().is_err());
        assert_eq!(drain_wakeup_bytes(&read_fd), 0);

        IdleAcquireState::acquire_if_open(&state, &tx, &write_fd, "req-2".to_string());
        assert!(rx.try_recv().is_err());
        assert_eq!(drain_wakeup_bytes(&read_fd), 0);
    }
}
