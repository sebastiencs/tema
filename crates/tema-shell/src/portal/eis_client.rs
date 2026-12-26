//! Client for `$XDG_RUNTIME_DIR/tema-eis.sock` with `SCM_RIGHTS` FD reception
//! and asynchronous capture event forwarding.

use std::{
    io::{ErrorKind, IoSliceMut, Write},
    net::Shutdown,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use {
    nix::{
        errno::Errno,
        poll::{poll, PollFd, PollFlags, PollTimeout},
        sys::socket::{cmsg_space, recvmsg, ControlMessageOwned, MsgFlags},
    },
    serde::{Deserialize, Serialize},
    tema_ipc::{encode_line, LineBuffer},
};

const CONTROL_IO_TIMEOUT: Duration = Duration::from_secs(5);
const CLOSE_WRITE_TIMEOUT: Duration = Duration::from_millis(50);
const CMSG_MAX_FDS: usize = 16;

/// Whether an EIS session injects input into `tema` or captures input from `tema`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EisSessionMode {
    Sender,
    Receiver,
}

/// Screen-edge barrier line segment registered for an `InputCapture` EIS session.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EisBarrierSpec {
    pub id: u32,
    pub x1: i32,
    pub y1: i32,
    pub x2: i32,
    pub y2: i32,
}

/// Newline-delimited JSON control requests sent to `tema-eis.sock`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum EisControlRequest {
    CreateSession { mode: EisSessionMode, pointer: bool, keyboard: bool, transient_seat: bool },
    SetBarriers { session_id: u64, barriers: Vec<EisBarrierSpec> },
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
    CaptureActivated {
        session_id: u64,
        barrier_id: u32,
        activation_id: u32,
        cursor_pos: (f64, f64),
    },
    CaptureDeactivated {
        session_id: u64,
        activation_id: u32,
    },
}

/// Asynchronous capture lifecycle events emitted by a `Receiver` EIS control client.
#[derive(Clone, Debug, PartialEq)]
pub enum EisCaptureEvent {
    Activated { session_id: u64, barrier_id: u32, activation_id: u32, cursor_pos: (f64, f64) },
    Deactivated { session_id: u64, activation_id: u32 },
    Disconnected { session_id: u64 },
}

/// Returns the default `$XDG_RUNTIME_DIR/tema-eis.sock` path (falling back to `/tmp/tema-eis.sock`).
pub fn default_eis_socket_path() -> PathBuf {
    let runtime = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|dir| !dir.is_empty())
        .unwrap_or_else(|| "/tmp".to_string());
    PathBuf::from(runtime).join("tema-eis.sock")
}

enum ClientCommand {
    Request { req: EisControlRequest, reply_tx: mpsc::SyncSender<Result<EisControlReply, String>> },
    Close,
}

struct AsyncClient {
    cmd_tx: mpsc::Sender<ClientCommand>,
    wakeup_write_fd: OwnedFd,
    closed: Arc<AtomicBool>,
    reader_thread: Mutex<Option<JoinHandle<()>>>,
}

struct SyncConn {
    stream: UnixStream,
    line_buf: LineBuffer,
    closed: bool,
}

enum ClientInner {
    Async(AsyncClient),
    Sync(Mutex<SyncConn>),
}

/// Control client for `tema-eis.sock` managing a single EIS session.
pub struct EisControlClient {
    session_id: u64,
    inner: ClientInner,
}

impl EisControlClient {
    /// Connects to `path`, creates an EIS session, and returns `(client, eis_fd)`.
    ///
    /// When `event_tx` is `Some`, spawns a background reader thread forwarding
    /// `CaptureActivated` / `CaptureDeactivated` / `Disconnected` events in FIFO order.
    pub fn connect_path(
        path: &Path,
        mode: EisSessionMode,
        pointer: bool,
        keyboard: bool,
        transient_seat: bool,
        event_tx: Option<async_channel::Sender<EisCaptureEvent>>,
    ) -> Result<(Self, OwnedFd), String> {
        let mut stream = UnixStream::connect(path)
            .map_err(|err| format!("connect EIS control socket {}: {err}", path.display()))?;
        stream
            .set_nonblocking(true)
            .map_err(|err| format!("set EIS control socket nonblocking: {err}"))?;

        let mut line_buf = LineBuffer::default();
        let mut pending_fds = Vec::new();
        let req = EisControlRequest::CreateSession { mode, pointer, keyboard, transient_seat };
        let deadline = Instant::now() + CONTROL_IO_TIMEOUT;
        write_all_with_deadline(&mut stream, &encode_line(&req), None, None, deadline)?;

        let (session_id, eis_fd) =
            read_session_created(&stream, &mut line_buf, &mut pending_fds, deadline)?;

        let inner = match event_tx {
            Some(event_tx) => {
                let (wakeup_read_fd, wakeup_write_fd) = create_wakeup_pipe()?;
                let (cmd_tx, cmd_rx) = mpsc::channel();
                let closed = Arc::new(AtomicBool::new(false));
                let thread_closed = Arc::clone(&closed);
                let handle = thread::Builder::new()
                    .name(format!("portal-eis-{session_id}"))
                    .spawn(move || {
                        reader_loop(
                            session_id,
                            stream,
                            line_buf,
                            cmd_rx,
                            wakeup_read_fd,
                            event_tx,
                            thread_closed,
                        );
                    })
                    .map_err(|err| format!("spawn EIS reader thread: {err}"))?;
                ClientInner::Async(AsyncClient {
                    cmd_tx,
                    wakeup_write_fd,
                    closed,
                    reader_thread: Mutex::new(Some(handle)),
                })
            }
            None => ClientInner::Sync(Mutex::new(SyncConn { stream, line_buf, closed: false })),
        };

        Ok((Self { session_id, inner }, eis_fd))
    }

    /// Connects to [`default_eis_socket_path`], creates an EIS session, and returns `(client, eis_fd)`.
    pub fn connect_default(
        mode: EisSessionMode,
        pointer: bool,
        keyboard: bool,
        transient_seat: bool,
        event_tx: Option<async_channel::Sender<EisCaptureEvent>>,
    ) -> Result<(Self, OwnedFd), String> {
        Self::connect_path(
            &default_eis_socket_path(),
            mode,
            pointer,
            keyboard,
            transient_seat,
            event_tx,
        )
    }

    /// Returns the compositor-assigned EIS session ID.
    pub fn session_id(&self) -> u64 {
        self.session_id
    }

    /// Installs outer-edge barriers on a `Receiver` session and returns failed barrier IDs.
    pub fn set_barriers(&self, barriers: Vec<EisBarrierSpec>) -> Result<Vec<u32>, String> {
        let reply = self.send_command(EisControlRequest::SetBarriers {
            session_id: self.session_id,
            barriers,
        })?;
        match reply {
            EisControlReply::BarriersSet { failed_barriers } => Ok(failed_barriers),
            EisControlReply::Error { message } => Err(message),
            other => Err(format!("unexpected reply to SetBarriers: {other:?}")),
        }
    }

    /// Enables input capture barrier detection on a `Receiver` session.
    pub fn enable_capture(&self) -> Result<(), String> {
        let reply =
            self.send_command(EisControlRequest::EnableCapture { session_id: self.session_id })?;
        expect_ok_reply("EnableCapture", reply)
    }

    /// Disables input capture on a `Receiver` session.
    pub fn disable_capture(&self) -> Result<(), String> {
        let reply =
            self.send_command(EisControlRequest::DisableCapture { session_id: self.session_id })?;
        expect_ok_reply("DisableCapture", reply)
    }

    /// Releases an active input capture on a `Receiver` session.
    pub fn release_capture(&self, cursor_pos: Option<(f64, f64)>) -> Result<(), String> {
        let reply = self.send_command(EisControlRequest::ReleaseCapture {
            session_id: self.session_id,
            cursor_pos,
        })?;
        expect_ok_reply("ReleaseCapture", reply)
    }

    /// Closes the EIS session (best-effort) and joins any background reader thread.
    pub fn close(&self) {
        match &self.inner {
            ClientInner::Async(async_client) => {
                async_client.closed.store(true, Ordering::Release);
                let _ = async_client.cmd_tx.send(ClientCommand::Close);
                write_wakeup_byte(&async_client.wakeup_write_fd);
                let mut guard = async_client
                    .reader_thread
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                if let Some(handle) = guard.take() {
                    let _ = handle.join();
                }
            }
            ClientInner::Sync(sync_client) => {
                let mut guard = sync_client
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                if !guard.closed {
                    guard.closed = true;
                    write_close_session_best_effort(&mut guard.stream, self.session_id);
                    let _ = guard.stream.shutdown(Shutdown::Both);
                }
            }
        }
    }

    fn send_command(&self, req: EisControlRequest) -> Result<EisControlReply, String> {
        match &self.inner {
            ClientInner::Async(async_client) => {
                if async_client.closed.load(Ordering::Acquire) {
                    return Err("EIS control client is closed".to_string());
                }
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                async_client
                    .cmd_tx
                    .send(ClientCommand::Request { req, reply_tx })
                    .map_err(|_| "EIS control client is closed".to_string())?;
                write_wakeup_byte(&async_client.wakeup_write_fd);
                reply_rx
                    .recv()
                    .map_err(|_| "EIS control client disconnected".to_string())?
            }
            ClientInner::Sync(sync_client) => {
                let mut guard = sync_client
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                if guard.closed {
                    return Err("EIS control client is closed".to_string());
                }
                let SyncConn { stream, line_buf, .. } = &mut *guard;
                send_sync_request(stream, line_buf, &req)
            }
        }
    }
}

impl Drop for EisControlClient {
    fn drop(&mut self) {
        self.close();
    }
}

fn expect_ok_reply(cmd_name: &str, reply: EisControlReply) -> Result<(), String> {
    match reply {
        EisControlReply::Ok => Ok(()),
        EisControlReply::Error { message } => Err(message),
        other => Err(format!("unexpected reply to {cmd_name}: {other:?}")),
    }
}

fn create_wakeup_pipe() -> Result<(OwnedFd, OwnedFd), String> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(format!("pipe2 EIS wakeup: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: `pipe2` succeeded and returned two valid, distinct open file descriptors.
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((read_fd, write_fd))
}

fn drain_pipe(read_fd: BorrowedFd<'_>) {
    let mut buf = [0u8; 64];
    loop {
        let n = unsafe { libc::read(read_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            continue;
        }
        if n == 0 {
            break;
        }
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break;
    }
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

fn poll_timeout_from_remaining(remaining: Duration) -> PollTimeout {
    let ms = remaining.as_millis().max(1).min(u16::MAX as u128) as u16;
    PollTimeout::from(ms)
}

#[derive(Clone, Copy, Debug)]
struct ReadStats {
    eof: bool,
}

fn read_some_into_line_buf(
    stream: &UnixStream,
    line_buf: &mut LineBuffer,
    pending_fds: &mut Vec<OwnedFd>,
) -> Result<ReadStats, String> {
    let mut buf = [0u8; 4096];
    let mut cmsg_buf = vec![0u8; cmsg_space::<[RawFd; CMSG_MAX_FDS]>()];

    loop {
        let bytes_read = {
            let mut iov = [IoSliceMut::new(&mut buf)];
            match recvmsg::<()>(
                stream.as_raw_fd(),
                &mut iov,
                Some(&mut cmsg_buf),
                MsgFlags::MSG_CMSG_CLOEXEC | MsgFlags::MSG_DONTWAIT,
            ) {
                Ok(msg) => {
                    let cmsgs = msg.cmsgs().map_err(|_| {
                        "malformed ancillary control message from EIS socket".to_string()
                    })?;
                    for cmsg in cmsgs {
                        if let ControlMessageOwned::ScmRights(raw_fds) = cmsg {
                            for fd in raw_fds {
                                if fd >= 0 {
                                    // SAFETY: kernel transferred ownership of this fd via SCM_RIGHTS.
                                    pending_fds.push(unsafe { OwnedFd::from_raw_fd(fd) });
                                }
                            }
                        }
                    }
                    if msg.flags.contains(MsgFlags::MSG_CTRUNC) {
                        return Err("ancillary SCM_RIGHTS data truncated (MSG_CTRUNC)".to_string());
                    }
                    msg.bytes
                }
                Err(Errno::EINTR) => continue,
                Err(Errno::EAGAIN) => return Ok(ReadStats { eof: false }),
                Err(err) => return Err(format!("recvmsg on EIS socket failed: {err}")),
            }
        };
        if bytes_read == 0 {
            return Ok(ReadStats { eof: true });
        }
        line_buf.push(&buf[..bytes_read]);
    }
}

fn write_all_with_deadline(
    stream: &mut UnixStream,
    bytes: &[u8],
    wakeup_read_fd: Option<BorrowedFd<'_>>,
    closed: Option<&AtomicBool>,
    deadline: Instant,
) -> Result<(), String> {
    let mut written = 0;
    while written < bytes.len() {
        if closed.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err("EIS control client is closed".to_string());
        }
        match stream.write(&bytes[written..]) {
            Ok(0) => return Err("EIS control socket write returned 0".to_string()),
            Ok(n) => written += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err("timed out writing to EIS control socket".to_string());
                }
                let timeout = poll_timeout_from_remaining(remaining);
                let poll_res = match wakeup_read_fd {
                    Some(wfd) => {
                        let mut fds = [
                            PollFd::new(stream.as_fd(), PollFlags::POLLOUT),
                            PollFd::new(wfd, PollFlags::POLLIN),
                        ];
                        let res = poll(&mut fds, timeout);
                        if fds[1]
                            .revents()
                            .is_some_and(|r| r.contains(PollFlags::POLLIN))
                        {
                            drain_pipe(wfd);
                        }
                        res
                    }
                    None => {
                        let mut fds = [PollFd::new(stream.as_fd(), PollFlags::POLLOUT)];
                        poll(&mut fds, timeout)
                    }
                };
                match poll_res {
                    Ok(_) => continue,
                    Err(Errno::EINTR) => continue,
                    Err(err) => return Err(format!("poll write on EIS socket failed: {err}")),
                }
            }
            Err(err) => return Err(format!("write to EIS control socket failed: {err}")),
        }
    }
    let _ = stream.flush();
    Ok(())
}

fn write_close_session_best_effort(stream: &mut UnixStream, session_id: u64) {
    let bytes = encode_line(&EisControlRequest::CloseSession { session_id });
    let _ =
        write_all_with_deadline(stream, &bytes, None, None, Instant::now() + CLOSE_WRITE_TIMEOUT);
}

fn read_session_created(
    stream: &UnixStream,
    line_buf: &mut LineBuffer,
    pending_fds: &mut Vec<OwnedFd>,
    deadline: Instant,
) -> Result<(u64, OwnedFd), String> {
    let mut saw_eof = false;
    loop {
        while let Some(line) = line_buf
            .next_line()
            .map_err(|err| format!("EIS control line error: {err}"))?
        {
            let reply = serde_json::from_str::<EisControlReply>(&line)
                .map_err(|err| format!("invalid EIS control reply JSON: {err}"))?;
            match reply {
                EisControlReply::SessionCreated { session_id } => {
                    let mut fds = std::mem::take(pending_fds).into_iter();
                    let eis_fd = fds
                        .next()
                        .ok_or_else(|| "missing SCM_RIGHTS EIS fd on SessionCreated".to_string())?;
                    drop(fds);
                    return Ok((session_id, eis_fd));
                }
                EisControlReply::Error { message } => return Err(message),
                other => {
                    return Err(format!("unexpected reply before SessionCreated: {other:?}"));
                }
            }
        }

        if saw_eof {
            return Err("EIS control socket closed before SessionCreated".to_string());
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("timed out waiting for EIS SessionCreated".to_string());
        }
        let mut fds = [PollFd::new(stream.as_fd(), PollFlags::POLLIN)];
        match poll(&mut fds, poll_timeout_from_remaining(remaining)) {
            Ok(0) => continue,
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(err) => return Err(format!("poll on EIS socket failed: {err}")),
        }

        let stats = read_some_into_line_buf(stream, line_buf, pending_fds)?;
        saw_eof = stats.eof;
    }
}

fn send_sync_request(
    stream: &mut UnixStream,
    line_buf: &mut LineBuffer,
    req: &EisControlRequest,
) -> Result<EisControlReply, String> {
    let deadline = Instant::now() + CONTROL_IO_TIMEOUT;
    write_all_with_deadline(stream, &encode_line(req), None, None, deadline)?;

    let mut discard_fds = Vec::new();
    let mut saw_eof = false;
    loop {
        while let Some(line) = line_buf
            .next_line()
            .map_err(|err| format!("EIS control line error: {err}"))?
        {
            let reply = serde_json::from_str::<EisControlReply>(&line)
                .map_err(|err| format!("invalid EIS control reply JSON: {err}"))?;
            match reply {
                EisControlReply::CaptureActivated { .. }
                | EisControlReply::CaptureDeactivated { .. } => continue,
                other => return Ok(other),
            }
        }

        if saw_eof {
            return Err("EIS control socket closed".to_string());
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("timed out waiting for EIS control reply".to_string());
        }
        let mut fds = [PollFd::new(stream.as_fd(), PollFlags::POLLIN)];
        match poll(&mut fds, poll_timeout_from_remaining(remaining)) {
            Ok(0) => continue,
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(err) => return Err(format!("poll on EIS socket failed: {err}")),
        }

        let stats = read_some_into_line_buf(stream, line_buf, &mut discard_fds)?;
        discard_fds.clear();
        saw_eof = stats.eof;
    }
}

fn forward_capture_reply(
    reply: EisControlReply,
    event_tx: &async_channel::Sender<EisCaptureEvent>,
) -> Option<EisControlReply> {
    match reply {
        EisControlReply::CaptureActivated { session_id, barrier_id, activation_id, cursor_pos } => {
            let _ = event_tx.try_send(EisCaptureEvent::Activated {
                session_id,
                barrier_id,
                activation_id,
                cursor_pos,
            });
            None
        }
        EisControlReply::CaptureDeactivated { session_id, activation_id } => {
            let _ = event_tx.try_send(EisCaptureEvent::Deactivated { session_id, activation_id });
            None
        }
        other => Some(other),
    }
}

fn drain_idle_lines(
    line_buf: &mut LineBuffer,
    event_tx: &async_channel::Sender<EisCaptureEvent>,
) -> Result<(), String> {
    while let Some(line) = line_buf
        .next_line()
        .map_err(|err| format!("EIS control line error: {err}"))?
    {
        let reply = serde_json::from_str::<EisControlReply>(&line)
            .map_err(|err| format!("invalid EIS control reply JSON: {err}"))?;
        if let Some(unexpected) = forward_capture_reply(reply, event_tx) {
            log::debug!("ignoring unexpected idle EIS control reply: {unexpected:?}");
        }
    }
    Ok(())
}

fn fail_pending_commands(cmd_rx: &mpsc::Receiver<ClientCommand>, reason: &str) {
    while let Ok(cmd) = cmd_rx.try_recv() {
        if let ClientCommand::Request { reply_tx, .. } = cmd {
            let _ = reply_tx.send(Err(reason.to_string()));
        }
    }
}

enum ReplyWaitOutcome {
    Replied(EisControlReply),
    ClosedByClient,
    Disconnected(String),
}

fn await_command_reply(
    stream: &UnixStream,
    line_buf: &mut LineBuffer,
    wakeup_read_fd: BorrowedFd<'_>,
    event_tx: &async_channel::Sender<EisCaptureEvent>,
    closed: &AtomicBool,
) -> ReplyWaitOutcome {
    let deadline = Instant::now() + CONTROL_IO_TIMEOUT;
    let mut discard_fds = Vec::new();
    let mut saw_eof = false;

    loop {
        loop {
            match line_buf.next_line() {
                Ok(Some(line)) => match serde_json::from_str::<EisControlReply>(&line) {
                    Ok(reply) => {
                        if let Some(cmd_reply) = forward_capture_reply(reply, event_tx) {
                            return ReplyWaitOutcome::Replied(cmd_reply);
                        }
                    }
                    Err(err) => {
                        return ReplyWaitOutcome::Disconnected(format!(
                            "invalid EIS control reply JSON: {err}"
                        ));
                    }
                },
                Ok(None) => break,
                Err(err) => {
                    return ReplyWaitOutcome::Disconnected(format!(
                        "EIS control line error: {err}"
                    ));
                }
            }
        }

        if saw_eof {
            return ReplyWaitOutcome::Disconnected("EIS control socket closed".to_string());
        }
        if closed.load(Ordering::Acquire) {
            return ReplyWaitOutcome::ClosedByClient;
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return ReplyWaitOutcome::Disconnected(
                "timed out waiting for EIS control reply".to_string(),
            );
        }

        let mut fds = [
            PollFd::new(stream.as_fd(), PollFlags::POLLIN),
            PollFd::new(wakeup_read_fd, PollFlags::POLLIN),
        ];
        match poll(&mut fds, poll_timeout_from_remaining(remaining)) {
            Ok(0) => continue,
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(err) => {
                return ReplyWaitOutcome::Disconnected(format!("poll on EIS socket failed: {err}"));
            }
        }

        if fds[1]
            .revents()
            .is_some_and(|r| r.contains(PollFlags::POLLIN))
        {
            drain_pipe(wakeup_read_fd);
            if closed.load(Ordering::Acquire) {
                return ReplyWaitOutcome::ClosedByClient;
            }
        }

        if fds[0].revents().is_some_and(|r| {
            r.intersects(
                PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL,
            )
        }) {
            match read_some_into_line_buf(stream, line_buf, &mut discard_fds) {
                Ok(stats) => {
                    discard_fds.clear();
                    saw_eof = stats.eof;
                }
                Err(err) => {
                    discard_fds.clear();
                    return ReplyWaitOutcome::Disconnected(err);
                }
            }
        }
    }
}

fn reader_loop(
    session_id: u64,
    mut stream: UnixStream,
    mut line_buf: LineBuffer,
    cmd_rx: mpsc::Receiver<ClientCommand>,
    wakeup_read_fd: OwnedFd,
    event_tx: async_channel::Sender<EisCaptureEvent>,
    closed: Arc<AtomicBool>,
) {
    let mut discard_fds = Vec::new();
    let mut socket_eof = false;

    loop {
        if let Err(err) = drain_idle_lines(&mut line_buf, &event_tx) {
            log::debug!("EIS reader stopping on line error: {err}");
            let _ = event_tx.try_send(EisCaptureEvent::Disconnected { session_id });
            fail_pending_commands(&cmd_rx, &err);
            return;
        }

        if socket_eof {
            let _ = event_tx.try_send(EisCaptureEvent::Disconnected { session_id });
            fail_pending_commands(&cmd_rx, "EIS control socket closed");
            return;
        }

        if closed.load(Ordering::Acquire) {
            fail_pending_commands(&cmd_rx, "EIS control client is closed");
            write_close_session_best_effort(&mut stream, session_id);
            return;
        }

        loop {
            if let Err(err) = drain_idle_lines(&mut line_buf, &event_tx) {
                log::debug!("EIS reader stopping on line error: {err}");
                let _ = event_tx.try_send(EisCaptureEvent::Disconnected { session_id });
                fail_pending_commands(&cmd_rx, &err);
                return;
            }

            if closed.load(Ordering::Acquire) {
                fail_pending_commands(&cmd_rx, "EIS control client is closed");
                write_close_session_best_effort(&mut stream, session_id);
                return;
            }

            match cmd_rx.try_recv() {
                Ok(ClientCommand::Close) => {
                    fail_pending_commands(&cmd_rx, "EIS control client is closed");
                    write_close_session_best_effort(&mut stream, session_id);
                    return;
                }
                Ok(ClientCommand::Request { req, reply_tx }) => {
                    let deadline = Instant::now() + CONTROL_IO_TIMEOUT;
                    if let Err(err) = write_all_with_deadline(
                        &mut stream,
                        &encode_line(&req),
                        Some(wakeup_read_fd.as_fd()),
                        Some(&closed),
                        deadline,
                    ) {
                        let was_closed = closed.load(Ordering::Acquire);
                        let _ = reply_tx.send(Err(err.clone()));
                        if was_closed {
                            fail_pending_commands(&cmd_rx, "EIS control client is closed");
                            write_close_session_best_effort(&mut stream, session_id);
                        } else {
                            let _ = event_tx.try_send(EisCaptureEvent::Disconnected { session_id });
                            fail_pending_commands(&cmd_rx, &err);
                        }
                        return;
                    }

                    match await_command_reply(
                        &stream,
                        &mut line_buf,
                        wakeup_read_fd.as_fd(),
                        &event_tx,
                        &closed,
                    ) {
                        ReplyWaitOutcome::Replied(reply) => {
                            let _ = reply_tx.send(Ok(reply));
                        }
                        ReplyWaitOutcome::ClosedByClient => {
                            let _ = reply_tx.send(Err("EIS control client is closed".to_string()));
                            fail_pending_commands(&cmd_rx, "EIS control client is closed");
                            write_close_session_best_effort(&mut stream, session_id);
                            return;
                        }
                        ReplyWaitOutcome::Disconnected(err) => {
                            let _ = reply_tx.send(Err(err.clone()));
                            let _ = event_tx.try_send(EisCaptureEvent::Disconnected { session_id });
                            fail_pending_commands(&cmd_rx, &err);
                            return;
                        }
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    write_close_session_best_effort(&mut stream, session_id);
                    return;
                }
            }
        }

        let mut fds = [
            PollFd::new(stream.as_fd(), PollFlags::POLLIN),
            PollFd::new(wakeup_read_fd.as_fd(), PollFlags::POLLIN),
        ];
        match poll(&mut fds, PollTimeout::NONE) {
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(err) => {
                let err_msg = format!("poll on EIS socket failed: {err}");
                let _ = event_tx.try_send(EisCaptureEvent::Disconnected { session_id });
                fail_pending_commands(&cmd_rx, &err_msg);
                return;
            }
        }

        if fds[1]
            .revents()
            .is_some_and(|r| r.contains(PollFlags::POLLIN))
        {
            drain_pipe(wakeup_read_fd.as_fd());
        }

        if fds[0].revents().is_some_and(|r| {
            r.intersects(
                PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL,
            )
        }) {
            match read_some_into_line_buf(&stream, &mut line_buf, &mut discard_fds) {
                Ok(stats) => {
                    discard_fds.clear();
                    socket_eof = stats.eof;
                }
                Err(err) => {
                    discard_fds.clear();
                    log::debug!("EIS reader socket error: {err}");
                    let _ = event_tx.try_send(EisCaptureEvent::Disconnected { session_id });
                    fail_pending_commands(&cmd_rx, &err);
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, Read},
        os::unix::net::UnixListener,
        sync::atomic::AtomicU64,
    };

    use nix::sys::socket::{sendmsg, ControlMessage};

    use super::*;

    struct TempSockDir {
        dir: PathBuf,
    }

    impl TempSockDir {
        fn new(prefix: &str) -> Self {
            static NEXT_ID: AtomicU64 = AtomicU64::new(1);
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("tema-eis-client-test-{prefix}-{}-{id}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self { dir }
        }

        fn sock_path(&self) -> PathBuf {
            self.dir.join("tema-eis.sock")
        }
    }

    impl Drop for TempSockDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn send_reply_with_fds(stream: &UnixStream, reply: &EisControlReply, fds: &[RawFd]) {
        let bytes = encode_line(reply);
        let iov = [std::io::IoSlice::new(&bytes)];
        let cmsg = ControlMessage::ScmRights(fds);
        let cmsgs: &[ControlMessage<'_>] = if fds.is_empty() { &[] } else { &[cmsg] };
        let sent = sendmsg::<()>(stream.as_raw_fd(), &iov, cmsgs, MsgFlags::MSG_NOSIGNAL, None)
            .expect("sendmsg reply");
        assert_eq!(sent, bytes.len());
    }

    fn make_memfd_with_payload(payload: &[u8]) -> OwnedFd {
        let raw_fd =
            unsafe { libc::memfd_create(b"eis-client-test\0".as_ptr().cast(), libc::MFD_CLOEXEC) };
        assert!(raw_fd >= 0, "memfd_create failed: {}", std::io::Error::last_os_error());
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let mut file = std::fs::File::from(fd);
        file.write_all(payload).unwrap();
        std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(0)).unwrap();
        OwnedFd::from(file)
    }

    fn make_pipe_pair() -> (OwnedFd, OwnedFd) {
        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    #[test]
    fn eis_control_json_matches_compositor_wire_format() {
        let requests = [
            EisControlRequest::CreateSession {
                mode: EisSessionMode::Receiver,
                pointer: true,
                keyboard: true,
                transient_seat: false,
            },
            EisControlRequest::SetBarriers {
                session_id: 7,
                barriers: vec![
                    EisBarrierSpec { id: 1, x1: 0, y1: 0, x2: 0, y2: 1080 },
                    EisBarrierSpec { id: 2, x1: 10, y1: 10, x2: 20, y2: 20 },
                ],
            },
            EisControlRequest::EnableCapture { session_id: 7 },
            EisControlRequest::DisableCapture { session_id: 7 },
            EisControlRequest::ReleaseCapture { session_id: 7, cursor_pos: Some((120.5, 480.25)) },
            EisControlRequest::ReleaseCapture { session_id: 7, cursor_pos: None },
            EisControlRequest::CloseSession { session_id: 7 },
        ];
        for req in &requests {
            let json = serde_json::to_string(req).unwrap();
            let decoded: EisControlRequest = serde_json::from_str(&json).unwrap();
            assert_eq!(&decoded, req);
        }

        let raw_req: EisControlRequest = serde_json::from_str(
            r#"{"cmd":"create_session","mode":"sender","pointer":true,"keyboard":false,"transient_seat":true}"#,
        )
        .unwrap();
        assert_eq!(
            raw_req,
            EisControlRequest::CreateSession {
                mode: EisSessionMode::Sender,
                pointer: true,
                keyboard: false,
                transient_seat: true,
            }
        );

        let replies = [
            EisControlReply::SessionCreated { session_id: 99 },
            EisControlReply::BarriersSet { failed_barriers: vec![2, 5] },
            EisControlReply::Ok,
            EisControlReply::Error { message: "bad session".to_string() },
            EisControlReply::CaptureActivated {
                session_id: 99,
                barrier_id: 1,
                activation_id: 3,
                cursor_pos: (0.0, 512.5),
            },
            EisControlReply::CaptureDeactivated { session_id: 99, activation_id: 3 },
        ];
        for reply in &replies {
            let json = serde_json::to_string(reply).unwrap();
            let decoded: EisControlReply = serde_json::from_str(&json).unwrap();
            assert_eq!(&decoded, reply);
        }

        let raw_barriers: EisControlReply =
            serde_json::from_str(r#"{"reply":"barriers_set","failed_barriers":[2]}"#).unwrap();
        assert_eq!(raw_barriers, EisControlReply::BarriersSet { failed_barriers: vec![2] });
    }

    #[test]
    fn eis_client_connect_receives_scm_rights_fd_handles_barriers_and_async_events() {
        let tmp = TempSockDir::new("receiver");
        let sock_path = tmp.sock_path();
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server_thread = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());

            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let req: EisControlRequest = serde_json::from_str(&line).unwrap();
            assert_eq!(
                req,
                EisControlRequest::CreateSession {
                    mode: EisSessionMode::Receiver,
                    pointer: true,
                    keyboard: true,
                    transient_seat: false,
                }
            );

            let memfd = make_memfd_with_payload(b"EIS_MEMFD");
            send_reply_with_fds(
                &stream,
                &EisControlReply::SessionCreated { session_id: 42 },
                &[memfd.as_raw_fd()],
            );
            drop(memfd);

            // Receive SetBarriers, push an async CaptureActivated BEFORE BarriersSet
            // to verify strict FIFO forwarding while awaiting a command reply.
            line.clear();
            reader.read_line(&mut line).unwrap();
            let req: EisControlRequest = serde_json::from_str(&line).unwrap();
            assert_eq!(
                req,
                EisControlRequest::SetBarriers {
                    session_id: 42,
                    barriers: vec![
                        EisBarrierSpec { id: 1, x1: 0, y1: 0, x2: 0, y2: 1080 },
                        EisBarrierSpec { id: 2, x1: 50, y1: 50, x2: 100, y2: 50 },
                    ],
                }
            );

            send_reply_with_fds(
                &stream,
                &EisControlReply::CaptureActivated {
                    session_id: 42,
                    barrier_id: 1,
                    activation_id: 7,
                    cursor_pos: (0.0, 300.0),
                },
                &[],
            );
            send_reply_with_fds(
                &stream,
                &EisControlReply::BarriersSet { failed_barriers: vec![2] },
                &[],
            );

            // EnableCapture -> Ok
            line.clear();
            reader.read_line(&mut line).unwrap();
            assert_eq!(
                serde_json::from_str::<EisControlRequest>(&line).unwrap(),
                EisControlRequest::EnableCapture { session_id: 42 }
            );
            send_reply_with_fds(&stream, &EisControlReply::Ok, &[]);

            // Async CaptureDeactivated push followed by ReleaseCapture -> Ok.
            send_reply_with_fds(
                &stream,
                &EisControlReply::CaptureDeactivated { session_id: 42, activation_id: 7 },
                &[],
            );
            line.clear();
            reader.read_line(&mut line).unwrap();
            assert_eq!(
                serde_json::from_str::<EisControlRequest>(&line).unwrap(),
                EisControlRequest::ReleaseCapture {
                    session_id: 42,
                    cursor_pos: Some((10.0, 20.0))
                }
            );
            send_reply_with_fds(&stream, &EisControlReply::Ok, &[]);

            // DisableCapture -> Ok
            line.clear();
            reader.read_line(&mut line).unwrap();
            assert_eq!(
                serde_json::from_str::<EisControlRequest>(&line).unwrap(),
                EisControlRequest::DisableCapture { session_id: 42 }
            );
            send_reply_with_fds(&stream, &EisControlReply::Ok, &[]);

            // CloseSession on Drop (server reads it without blocking Drop).
            line.clear();
            reader.read_line(&mut line).unwrap();
            assert_eq!(
                serde_json::from_str::<EisControlRequest>(&line).unwrap(),
                EisControlRequest::CloseSession { session_id: 42 }
            );
        });

        let (event_tx, event_rx) = async_channel::unbounded();
        let (client, eis_fd) = EisControlClient::connect_path(
            &sock_path,
            EisSessionMode::Receiver,
            true,
            true,
            false,
            Some(event_tx),
        )
        .unwrap();
        assert_eq!(client.session_id(), 42);

        let fd_flags = unsafe { libc::fcntl(eis_fd.as_raw_fd(), libc::F_GETFD) };
        assert!(fd_flags >= 0 && (fd_flags & libc::FD_CLOEXEC) != 0);

        let mut memfd_contents = String::new();
        std::fs::File::from(eis_fd)
            .read_to_string(&mut memfd_contents)
            .unwrap();
        assert_eq!(memfd_contents, "EIS_MEMFD");

        let failed = client
            .set_barriers(vec![
                EisBarrierSpec { id: 1, x1: 0, y1: 0, x2: 0, y2: 1080 },
                EisBarrierSpec { id: 2, x1: 50, y1: 50, x2: 100, y2: 50 },
            ])
            .unwrap();
        assert_eq!(failed, vec![2]);

        client.enable_capture().unwrap();
        client.release_capture(Some((10.0, 20.0))).unwrap();
        client.disable_capture().unwrap();

        assert_eq!(
            event_rx.recv_blocking().unwrap(),
            EisCaptureEvent::Activated {
                session_id: 42,
                barrier_id: 1,
                activation_id: 7,
                cursor_pos: (0.0, 300.0),
            }
        );
        assert_eq!(
            event_rx.recv_blocking().unwrap(),
            EisCaptureEvent::Deactivated { session_id: 42, activation_id: 7 }
        );

        let drop_start = Instant::now();
        drop(client);
        assert!(drop_start.elapsed() < Duration::from_secs(2));
        server_thread.join().unwrap();
    }

    #[test]
    fn eis_client_emits_disconnected_on_eof_after_draining_events_and_drop_does_not_hang() {
        let tmp = TempSockDir::new("eof");
        let sock_path = tmp.sock_path();
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server_thread = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();

            let memfd = make_memfd_with_payload(b"OK");
            send_reply_with_fds(
                &stream,
                &EisControlReply::SessionCreated { session_id: 9 },
                &[memfd.as_raw_fd()],
            );
            drop(memfd);

            send_reply_with_fds(
                &stream,
                &EisControlReply::CaptureDeactivated { session_id: 9, activation_id: 11 },
                &[],
            );
            // Immediately close socket without waiting for CloseSession.
            drop(reader);
            drop(stream);
        });

        let (event_tx, event_rx) = async_channel::unbounded();
        let (client, _eis_fd) = EisControlClient::connect_path(
            &sock_path,
            EisSessionMode::Receiver,
            true,
            false,
            false,
            Some(event_tx),
        )
        .unwrap();

        assert_eq!(
            event_rx.recv_blocking().unwrap(),
            EisCaptureEvent::Deactivated { session_id: 9, activation_id: 11 }
        );
        assert_eq!(
            event_rx.recv_blocking().unwrap(),
            EisCaptureEvent::Disconnected { session_id: 9 }
        );

        let drop_start = Instant::now();
        drop(client);
        assert!(drop_start.elapsed() < Duration::from_secs(1));
        server_thread.join().unwrap();
    }

    #[test]
    fn eis_client_sender_closes_extra_fds_and_drops_cleanly() {
        let tmp = TempSockDir::new("sender");
        let sock_path = tmp.sock_path();
        let listener = UnixListener::bind(&sock_path).unwrap();

        let (extra_read, extra_write) = make_pipe_pair();
        let server_thread = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();

            let memfd = make_memfd_with_payload(b"S");
            send_reply_with_fds(
                &stream,
                &EisControlReply::SessionCreated { session_id: 5 },
                &[memfd.as_raw_fd(), extra_read.as_raw_fd()],
            );
            drop(memfd);
            drop(extra_read);

            line.clear();
            reader.read_line(&mut line).unwrap();
            assert_eq!(
                serde_json::from_str::<EisControlRequest>(&line).unwrap(),
                EisControlRequest::CloseSession { session_id: 5 }
            );
        });

        let (client, eis_fd) = EisControlClient::connect_path(
            &sock_path,
            EisSessionMode::Sender,
            true,
            true,
            true,
            None,
        )
        .unwrap();
        assert_eq!(client.session_id(), 5);
        drop(eis_fd);

        // Extra unexpected fd must have been closed immediately upon SessionCreated.
        let mut fds = [PollFd::new(extra_write.as_fd(), PollFlags::POLLERR)];
        let rc = poll(&mut fds, PollTimeout::from(200u16)).unwrap();
        assert!(rc > 0);
        assert!(fds[0]
            .revents()
            .is_some_and(|r| r.contains(PollFlags::POLLERR)));

        drop(client);
        server_thread.join().unwrap();
    }
}
