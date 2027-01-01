use std::{
    collections::VecDeque,
    io,
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::net::UnixStream,
    },
    time::{Duration, Instant},
};

use rustix::event::PollFlags;

use crate::{
    address::{
        connect_any, connect_unix, resolve_bus_addresses, AddressError, BusAddress, BusKind,
    },
    handshake::{perform_handshake, HandshakeError, HandshakeResult},
    wire::{Message, MessageType, Value, WireError, FLAG_NO_REPLY_EXPECTED},
};

const MAX_PENDING_SIGNALS: usize = 256;
pub(crate) const READ_BUF_SHRINK_THRESHOLD: usize = 64 * 1024;
pub(crate) const READ_BUF_SHRINK_TARGET: usize = 16 * 1024;
pub(crate) const READ_FDS_SHRINK_THRESHOLD: usize = 64;

pub(crate) fn maybe_shrink_read_buffers(read_buf: &mut Vec<u8>, read_fds: &mut VecDeque<OwnedFd>) {
    if read_buf.is_empty() && read_buf.capacity() > READ_BUF_SHRINK_THRESHOLD {
        read_buf.shrink_to(READ_BUF_SHRINK_TARGET);
    }
    if read_fds.is_empty() && read_fds.capacity() > READ_FDS_SHRINK_THRESHOLD {
        read_fds.shrink_to(0);
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DbusError {
    #[error(transparent)]
    Address(#[from] AddressError),
    #[error(transparent)]
    Handshake(#[from] HandshakeError),
    #[error("D-Bus I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("D-Bus wire error: {0}")]
    Wire(#[from] WireError),
    #[error("D-Bus call timed out")]
    TimedOut,
    #[error("D-Bus connection closed")]
    Closed,
    #[error("D-Bus remote error {name}: {message}")]
    RemoteError { name: String, message: String },
    #[error("D-Bus unix FD passing not negotiated on this connection")]
    UnixFdsNotSupported,
}

#[derive(Debug)]
pub struct ReceivedMessage {
    pub msg: Message,
    pub fds: Vec<OwnedFd>,
}

/// Synchronous D-Bus client over a non-blocking `UnixStream` driven by `poll(2)`.
pub struct BlockingClient {
    stream: UnixStream,
    unique_name: String,
    unix_fds_supported: bool,
    next_serial: u32,
    read_buf: Vec<u8>,
    read_fds: VecDeque<OwnedFd>,
    pending_signals: VecDeque<ReceivedMessage>,
}

impl BlockingClient {
    /// Connects to the D-Bus bus identified by `kind` and completes the handshake.
    pub fn connect(kind: BusKind, timeout: Duration) -> Result<Self, DbusError> {
        let addrs = resolve_bus_addresses(kind)?;
        let stream = connect_any(&addrs)?;
        let hs = perform_handshake(stream, timeout)?;
        Ok(Self::from_handshake(hs))
    }

    /// Connects to the session D-Bus.
    pub fn connect_session(timeout: Duration) -> Result<Self, DbusError> {
        Self::connect(BusKind::Session, timeout)
    }

    /// Connects to the system D-Bus.
    pub fn connect_system(timeout: Duration) -> Result<Self, DbusError> {
        Self::connect(BusKind::System, timeout)
    }

    /// Connects to the starter D-Bus.
    pub fn connect_starter(timeout: Duration) -> Result<Self, DbusError> {
        Self::connect(BusKind::Starter, timeout)
    }

    /// Connects to a specific `BusAddress` and completes the handshake.
    pub fn connect_address(addr: &BusAddress, timeout: Duration) -> Result<Self, DbusError> {
        let stream = connect_unix(addr)?;
        let hs = perform_handshake(stream, timeout)?;
        Ok(Self::from_handshake(hs))
    }

    /// Wraps a completed `HandshakeResult` in a `BlockingClient`.
    pub fn from_handshake(hs: HandshakeResult) -> Self {
        let _ = hs.stream.set_nonblocking(true);
        Self {
            stream: hs.stream,
            unique_name: hs.unique_name,
            unix_fds_supported: hs.unix_fds_supported,
            next_serial: 2,
            read_buf: hs.buffered_bytes,
            read_fds: hs.buffered_fds,
            pending_signals: VecDeque::new(),
        }
    }

    /// Returns the connection's assigned unique bus name (e.g. `:1.42`).
    pub fn unique_name(&self) -> &str {
        &self.unique_name
    }

    /// Returns whether `NEGOTIATE_UNIX_FD` succeeded during the handshake.
    pub fn unix_fds_supported(&self) -> bool {
        self.unix_fds_supported
    }

    /// Sends a method call and waits for its matching `MethodReturn` or `Error` reply.
    ///
    /// Any signals received while waiting are buffered for `wait_for_signal`.
    pub fn call(
        &mut self,
        mut msg: Message,
        fds: &[OwnedFd],
        timeout: Duration,
    ) -> Result<ReceivedMessage, DbusError> {
        msg.flags &= !FLAG_NO_REPLY_EXPECTED;
        let deadline = Instant::now() + timeout;
        let serial = self.send_message(msg, fds, Some(deadline))?;

        loop {
            let received = self.recv_message(Some(deadline))?;
            match received.msg.kind {
                MessageType::MethodReturn if received.msg.reply_serial == Some(serial) => {
                    return Ok(received);
                }
                MessageType::Error if received.msg.reply_serial == Some(serial) => {
                    let name = received.msg.error_name.unwrap_or_default();
                    let message = match received.msg.body.into_iter().next() {
                        Some(Value::String(s)) => s,
                        _ => String::new(),
                    };
                    return Err(DbusError::RemoteError { name, message });
                }
                MessageType::Signal => {
                    self.push_pending_signal(received);
                }
                _ => {}
            }
        }
    }

    /// Sends a one-way message with `FLAG_NO_REPLY_EXPECTED` set.
    pub fn call_no_reply(
        &mut self,
        mut msg: Message,
        fds: &[OwnedFd],
        timeout: Duration,
    ) -> Result<(), DbusError> {
        msg.flags |= FLAG_NO_REPLY_EXPECTED;
        let deadline = Instant::now() + timeout;
        self.send_message(msg, fds, Some(deadline))?;
        Ok(())
    }

    /// Subscribes to signals matching `rule` via `org.freedesktop.DBus.AddMatch`.
    pub fn add_match(&mut self, rule: &str, timeout: Duration) -> Result<(), DbusError> {
        let msg = Message::method_call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "AddMatch",
        )
        .arg(rule);
        self.call(msg, &[], timeout)?;
        Ok(())
    }

    /// Unsubscribes from signals matching `rule` via `org.freedesktop.DBus.RemoveMatch`.
    pub fn remove_match(&mut self, rule: &str, timeout: Duration) -> Result<(), DbusError> {
        let msg = Message::method_call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "RemoveMatch",
        )
        .arg(rule);
        self.call(msg, &[], timeout)?;
        Ok(())
    }

    /// Waits for the next signal matching `predicate`, checking buffered signals first.
    pub fn wait_for_signal<F>(
        &mut self,
        mut predicate: F,
        timeout: Option<Duration>,
    ) -> Result<Option<ReceivedMessage>, DbusError>
    where
        F: FnMut(&ReceivedMessage) -> bool,
    {
        if let Some(idx) = self.pending_signals.iter().position(&mut predicate) {
            return Ok(self.pending_signals.remove(idx));
        }

        let deadline = timeout.map(|d| Instant::now() + d);
        loop {
            match self.recv_message(deadline) {
                Ok(received) => {
                    if received.msg.kind == MessageType::Signal {
                        if predicate(&received) {
                            return Ok(Some(received));
                        }
                        self.push_pending_signal(received);
                    }
                }
                Err(DbusError::TimedOut) => return Ok(None),
                Err(err) => return Err(err),
            }
        }
    }

    fn send_message(
        &mut self,
        mut msg: Message,
        fds: &[OwnedFd],
        deadline: Option<Instant>,
    ) -> Result<u32, DbusError> {
        if !fds.is_empty() && !self.unix_fds_supported {
            return Err(DbusError::UnixFdsNotSupported);
        }

        let serial = self.next_serial;
        self.next_serial = self.next_serial.wrapping_add(1);
        if self.next_serial == 0 {
            self.next_serial = 1;
        }

        msg.set_serial(serial);
        let fd_count = u32::try_from(fds.len()).map_err(|_| {
            DbusError::Io(io::Error::new(io::ErrorKind::InvalidInput, "too many file descriptors"))
        })?;
        msg.unix_fds = (fd_count > 0).then_some(fd_count);
        let bytes = msg.encode()?;
        let borrowed_fds: Vec<BorrowedFd<'_>> = fds.iter().map(AsFd::as_fd).collect();

        crate::io::write_all_with_fds(self.stream.as_fd(), &bytes, &borrowed_fds, deadline)
            .map_err(map_io_err)?;

        Ok(serial)
    }

    fn push_pending_signal(&mut self, received: ReceivedMessage) {
        if self.pending_signals.len() >= MAX_PENDING_SIGNALS {
            self.pending_signals.pop_front();
        }
        self.pending_signals.push_back(received);
    }

    fn recv_message(&mut self, deadline: Option<Instant>) -> Result<ReceivedMessage, DbusError> {
        let fd = self.stream.as_fd();
        let mut tmp = [0u8; 4096];

        loop {
            if let Some(frame_len) = Message::peek_frame_len(&self.read_buf)? {
                if self.read_buf.len() >= frame_len {
                    let (msg, _) = Message::decode(&self.read_buf[..frame_len])?;
                    self.read_buf.drain(..frame_len);
                    let fds = crate::io::take_fds(
                        &mut self.read_fds,
                        msg.unix_fds.unwrap_or(0) as usize,
                    )?;
                    maybe_shrink_read_buffers(&mut self.read_buf, &mut self.read_fds);
                    return Ok(ReceivedMessage { msg, fds });
                }
            }

            loop {
                match crate::io::recvmsg_once(fd, &mut tmp, &mut self.read_fds) {
                    Ok(0) => return Err(DbusError::Closed),
                    Ok(n) => {
                        self.read_buf.extend_from_slice(&tmp[..n]);
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        crate::io::poll_fd(fd, PollFlags::IN, deadline).map_err(map_io_err)?;
                    }
                    Err(e) => return Err(map_io_err(e)),
                }
            }
        }
    }
}

fn map_io_err(err: io::Error) -> DbusError {
    if err.kind() == io::ErrorKind::TimedOut {
        DbusError::TimedOut
    } else {
        DbusError::Io(err)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        io::{Read, Write},
        os::{
            fd::{AsFd, OwnedFd},
            unix::net::UnixStream,
        },
        time::{Duration, Instant},
    };

    use crate::{
        handshake::HandshakeResult,
        wire::{
            Message, Value, WireError, FLAG_ALLOW_INTERACTIVE_AUTHORIZATION, FLAG_NO_REPLY_EXPECTED,
        },
    };

    use super::{BlockingClient, DbusError, READ_BUF_SHRINK_THRESHOLD};

    fn mock_client(unix_fds_supported: bool) -> (BlockingClient, UnixStream) {
        let (client_stream, server_stream) = UnixStream::pair().unwrap();
        let client = BlockingClient::from_handshake(HandshakeResult {
            stream: client_stream,
            unique_name: ":1.99".to_string(),
            unix_fds_supported,
            buffered_bytes: Vec::new(),
            buffered_fds: VecDeque::new(),
        });
        (client, server_stream)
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

    #[test]
    fn call_returns_method_return_and_remote_error() {
        let (mut client, mut server) = mock_client(true);
        assert_eq!(client.unique_name(), ":1.99");
        assert!(client.unix_fds_supported());

        let server_thread = std::thread::spawn(move || {
            let req1 = read_frame(&mut server);
            assert_eq!(req1.member(), Some("Ping"));
            assert_eq!(req1.flags & FLAG_NO_REPLY_EXPECTED, 0);
            let reply1 = Message::method_return(req1.serial(), Some(":1.99".into())).arg("pong");
            server.write_all(&reply1.encode().unwrap()).unwrap();

            let req2 = read_frame(&mut server);
            assert_eq!(req2.member(), Some("Fail"));
            let reply2 = Message::error(req2.serial(), "org.example.Failed", Some(":1.99".into()))
                .arg("boom");
            server.write_all(&reply2.encode().unwrap()).unwrap();
        });

        let resp = client
            .call(
                Message::method_call(
                    "org.example.Svc",
                    "/org/example",
                    "org.example.Iface",
                    "Ping",
                )
                .with_flags(FLAG_NO_REPLY_EXPECTED),
                &[],
                Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(resp.msg.body(), &[Value::String("pong".to_string())]);
        assert!(resp.fds.is_empty());

        let err = client
            .call(
                Message::method_call(
                    "org.example.Svc",
                    "/org/example",
                    "org.example.Iface",
                    "Fail",
                ),
                &[],
                Duration::from_secs(2),
            )
            .unwrap_err();
        assert!(matches!(
            err,
            DbusError::RemoteError { ref name, ref message }
                if name == "org.example.Failed" && message == "boom"
        ));

        server_thread.join().unwrap();
    }

    #[test]
    fn call_buffers_early_signal_for_wait_for_signal() {
        let (mut client, mut server) = mock_client(true);

        let server_thread = std::thread::spawn(move || {
            let req = read_frame(&mut server);
            let early_sig = Message::signal("/org/example", "org.example.Iface", "Changed")
                .arg("first")
                .with_serial(10);
            let unrelated_sig = Message::signal("/org/example", "org.example.Iface", "Other")
                .arg("ignored")
                .with_serial(11);
            let reply = Message::method_return(req.serial(), Some(":1.99".into())).arg(42u32);

            let mut wire = early_sig.encode().unwrap();
            wire.extend_from_slice(&unrelated_sig.encode().unwrap());
            wire.extend_from_slice(&reply.encode().unwrap());
            server.write_all(&wire).unwrap();
        });

        let reply = client
            .call(
                Message::method_call("org.example.Svc", "/org/example", "org.example.Iface", "Do"),
                &[],
                Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(reply.msg.body(), &[Value::Uint32(42)]);

        let sig = client
            .wait_for_signal(
                |r| r.msg.member() == Some("Changed"),
                Some(Duration::from_millis(100)),
            )
            .unwrap()
            .expect("buffered signal should be returned");
        assert_eq!(sig.msg.body(), &[Value::String("first".to_string())]);

        let other = client
            .wait_for_signal(|r| r.msg.member() == Some("Other"), Some(Duration::from_millis(100)))
            .unwrap()
            .expect("second buffered signal should still be queued");
        assert_eq!(other.msg.body(), &[Value::String("ignored".to_string())]);

        server_thread.join().unwrap();
    }

    #[test]
    fn call_receives_inbound_unix_fd_via_scm_rights() {
        let (mut client, mut server) = mock_client(true);
        let (pipe_r, mut pipe_w) = UnixStream::pair().unwrap();

        let server_thread = std::thread::spawn(move || {
            let req = read_frame(&mut server);
            let reply = Message::method_return(req.serial(), Some(":1.99".into()))
                .with_unix_fds(1)
                .arg(Value::UnixFd(0));
            let bytes = reply.encode().unwrap();
            let fd: OwnedFd = pipe_r.into();
            crate::io::write_all_with_fds(
                server.as_fd(),
                &bytes,
                &[fd.as_fd()],
                Some(Instant::now() + Duration::from_secs(2)),
            )
            .unwrap();
        });

        let mut resp = client
            .call(
                Message::method_call(
                    "org.example.Svc",
                    "/org/example",
                    "org.example.Iface",
                    "GetFd",
                ),
                &[],
                Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(resp.msg.body(), &[Value::UnixFd(0)]);
        assert_eq!(resp.fds.len(), 1);

        let mut received_sock = UnixStream::from(resp.fds.pop().unwrap());
        pipe_w.write_all(b"fd-ok").unwrap();
        let mut buf = [0u8; 5];
        received_sock.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"fd-ok");

        server_thread.join().unwrap();
    }

    #[test]
    fn call_sends_outbound_unix_fd_via_scm_rights() {
        let (mut client, server) = mock_client(true);
        let (pipe_r, mut pipe_w) = UnixStream::pair().unwrap();
        let fd_to_send: OwnedFd = pipe_r.into();

        let server_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let mut fds = VecDeque::new();
            let mut tmp = [0u8; 4096];
            let frame_len = loop {
                if let Some(len) = Message::peek_frame_len(&buf).unwrap() {
                    if buf.len() >= len {
                        break len;
                    }
                }
                let n = crate::io::recvmsg_once(server.as_fd(), &mut tmp, &mut fds).unwrap();
                assert!(n > 0);
                buf.extend_from_slice(&tmp[..n]);
            };

            let (req, _) = Message::decode(&buf[..frame_len]).unwrap();
            assert_eq!(req.unix_fds(), Some(1));
            assert_eq!(req.body(), &[Value::UnixFd(0)]);
            let mut got_fds = crate::io::take_fds(&mut fds, 1).unwrap();
            let mut sock = UnixStream::from(got_fds.pop().unwrap());
            pipe_w.write_all(b"out-ok").unwrap();
            let mut check = [0u8; 6];
            sock.read_exact(&mut check).unwrap();
            assert_eq!(&check, b"out-ok");

            let reply = Message::method_return(req.serial(), Some(":1.99".into()));
            crate::io::write_all_with_fds(
                server.as_fd(),
                &reply.encode().unwrap(),
                &[],
                Some(Instant::now() + Duration::from_secs(2)),
            )
            .unwrap();
        });

        let resp = client
            .call(
                Message::method_call(
                    "org.example.Svc",
                    "/org/example",
                    "org.example.Iface",
                    "PutFd",
                )
                .arg(Value::UnixFd(0)),
                &[fd_to_send],
                Duration::from_secs(2),
            )
            .unwrap();
        assert!(resp.fds.is_empty());

        server_thread.join().unwrap();
    }

    #[test]
    fn call_rejects_missing_unix_fds_without_panicking() {
        let (mut client, mut server) = mock_client(true);

        let server_thread = std::thread::spawn(move || {
            let req = read_frame(&mut server);
            let reply = Message::method_return(req.serial(), Some(":1.99".into()))
                .with_unix_fds(1)
                .arg(Value::UnixFd(0));
            server.write_all(&reply.encode().unwrap()).unwrap();
        });

        let err = client
            .call(
                Message::method_call(
                    "org.example.Svc",
                    "/org/example",
                    "org.example.Iface",
                    "GetFd",
                ),
                &[],
                Duration::from_secs(2),
            )
            .unwrap_err();
        assert!(matches!(err, DbusError::Wire(WireError::InvalidHeader("missing unix fds"))));

        server_thread.join().unwrap();
    }

    #[test]
    fn call_and_wait_for_signal_respect_timeouts() {
        let (mut client, _server) = mock_client(true);

        let err = client
            .call(
                Message::method_call(
                    "org.example.Svc",
                    "/org/example",
                    "org.example.Iface",
                    "Hang",
                ),
                &[],
                Duration::from_millis(40),
            )
            .unwrap_err();
        assert!(matches!(err, DbusError::TimedOut));

        let sig = client
            .wait_for_signal(|_| true, Some(Duration::from_millis(40)))
            .unwrap();
        assert!(sig.is_none());
    }

    #[test]
    fn add_match_and_remove_match_send_expected_dbus_calls() {
        let (mut client, mut server) = mock_client(false);

        let rule = "type='signal',interface='org.example.Iface'";
        let rule_expected = rule.to_string();
        let server_thread = std::thread::spawn(move || {
            let add_req = read_frame(&mut server);
            assert_eq!(add_req.destination(), Some("org.freedesktop.DBus"));
            assert_eq!(add_req.path(), Some("/org/freedesktop/DBus"));
            assert_eq!(add_req.interface(), Some("org.freedesktop.DBus"));
            assert_eq!(add_req.member(), Some("AddMatch"));
            assert_eq!(add_req.body(), &[Value::String(rule_expected.clone())]);
            server
                .write_all(
                    &Message::method_return(add_req.serial(), None)
                        .encode()
                        .unwrap(),
                )
                .unwrap();

            let rem_req = read_frame(&mut server);
            assert_eq!(rem_req.destination(), Some("org.freedesktop.DBus"));
            assert_eq!(rem_req.path(), Some("/org/freedesktop/DBus"));
            assert_eq!(rem_req.interface(), Some("org.freedesktop.DBus"));
            assert_eq!(rem_req.member(), Some("RemoveMatch"));
            assert_eq!(rem_req.body(), &[Value::String(rule_expected)]);
            server
                .write_all(
                    &Message::method_return(rem_req.serial(), None)
                        .encode()
                        .unwrap(),
                )
                .unwrap();

            let oneway = read_frame(&mut server);
            assert_eq!(oneway.member(), Some("Notify"));
            assert_eq!(oneway.flags, FLAG_NO_REPLY_EXPECTED | FLAG_ALLOW_INTERACTIVE_AUTHORIZATION);
        });

        client.add_match(rule, Duration::from_secs(2)).unwrap();
        client.remove_match(rule, Duration::from_secs(2)).unwrap();

        let (pipe_r, _pipe_w) = UnixStream::pair().unwrap();
        let fd: OwnedFd = pipe_r.into();
        let unsupported = client
            .call_no_reply(
                Message::method_call(
                    "org.example.Svc",
                    "/org/example",
                    "org.example.Iface",
                    "PassFd",
                ),
                &[fd],
                Duration::from_secs(2),
            )
            .unwrap_err();
        assert!(matches!(unsupported, DbusError::UnixFdsNotSupported));

        client
            .call_no_reply(
                Message::method_call(
                    "org.example.Svc",
                    "/org/example",
                    "org.example.Iface",
                    "Notify",
                )
                .allow_interactive_auth(),
                &[],
                Duration::from_secs(2),
            )
            .unwrap();

        server_thread.join().unwrap();
    }

    #[test]
    fn recv_message_shrinks_oversized_read_buf_when_drained_empty() {
        let (mut client, mut server) = mock_client(true);
        let payload = vec![0x5Au8; 96 * 1024];
        let expected_payload = payload.clone();

        let server_thread = std::thread::spawn(move || {
            let req = read_frame(&mut server);
            let reply = Message::method_return(req.serial(), Some(":1.99".into()))
                .arg(Value::Bytes(payload));
            server.write_all(&reply.encode().unwrap()).unwrap();
        });

        let resp = client
            .call(
                Message::method_call(
                    "org.example.Svc",
                    "/org/example",
                    "org.example.Iface",
                    "BigBytes",
                ),
                &[],
                Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(resp.msg.body(), &[Value::Bytes(expected_payload)]);
        assert!(client.read_buf.is_empty());
        assert!(client.read_buf.capacity() <= READ_BUF_SHRINK_THRESHOLD);

        server_thread.join().unwrap();
    }
}
