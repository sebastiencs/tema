use std::{
    collections::VecDeque,
    ffi::OsStr,
    io::{ErrorKind, IoSlice, IoSliceMut},
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use {
    anyhow::Context,
    nix::{
        errno::Errno,
        fcntl::{fcntl, FcntlArg},
        poll::{poll, PollFd, PollFlags, PollTimeout},
        sys::socket::{
            cmsg_space, recvmsg, sendmsg, ControlMessage, ControlMessageOwned, MsgFlags,
        },
    },
};

pub const WL_DISPLAY_ID: u32 = 1;
const MAX_FDS_PER_SEND: usize = 253;
const FLUSH_POLL_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum WireError {
    #[error("Wayland socket I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("unexpected EOF on Wayland socket")]
    UnexpectedEof,
    #[error("invalid Wayland wire message: {0}")]
    InvalidMessage(String),
    #[error("Wayland protocol error on object {object_id} (code {code}): {message}")]
    ProtocolError { object_id: u32, code: u32, message: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawMessage {
    pub object_id: u32,
    pub opcode: u16,
    pub payload: Vec<u8>,
}

#[derive(Debug)]
pub struct EncodedMessage {
    pub bytes: Vec<u8>,
    pub fds: Vec<OwnedFd>,
}

/// Encodes a single Wayland wire request into aligned bytes and owned fds.
pub struct MsgBuilder {
    bytes: Vec<u8>,
    fds: Vec<OwnedFd>,
}

impl Default for MsgBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl MsgBuilder {
    pub fn new() -> Self {
        // Reserve 8 bytes for the Wayland wire header (object_id + size/opcode).
        Self { bytes: vec![0u8; 8], fds: Vec::new() }
    }

    pub fn u32(&mut self, val: u32) -> &mut Self {
        self.bytes.extend_from_slice(&val.to_ne_bytes());
        self
    }

    pub fn i32(&mut self, val: i32) -> &mut Self {
        self.bytes.extend_from_slice(&val.to_ne_bytes());
        self
    }

    pub fn fixed(&mut self, val: i32) -> &mut Self {
        self.bytes.extend_from_slice(&val.to_ne_bytes());
        self
    }

    pub fn fixed_f64(&mut self, val: f64) -> &mut Self {
        self.fixed((val * 256.0).round() as i32)
    }

    pub fn str(&mut self, val: &str) -> &mut Self {
        let len = val.len() + 1;
        self.u32(len as u32);
        self.bytes.extend_from_slice(val.as_bytes());
        self.bytes.push(0);
        let pad = (4 - (len % 4)) % 4;
        self.bytes.resize(self.bytes.len() + pad, 0);
        self
    }

    #[allow(dead_code)]
    pub fn array(&mut self, data: &[u8]) -> &mut Self {
        self.u32(data.len() as u32);
        self.bytes.extend_from_slice(data);
        let pad = (4 - (data.len() % 4)) % 4;
        self.bytes.resize(self.bytes.len() + pad, 0);
        self
    }

    /// Duplicate `fd` with `F_DUPFD_CLOEXEC` so dropping the caller's fd before
    /// `WaylandSocket::flush()` never causes `EBADF`.
    pub fn fd(&mut self, fd: &impl AsFd) -> Result<(), WireError> {
        let dup_raw = fcntl(fd, FcntlArg::F_DUPFD_CLOEXEC(0)).map_err(std::io::Error::from)?;
        let owned = unsafe { OwnedFd::from_raw_fd(dup_raw) };
        self.fds.push(owned);
        Ok(())
    }

    pub fn finish(mut self, object_id: u32, opcode: u16) -> EncodedMessage {
        let total_len = self.bytes.len();
        debug_assert!(total_len <= u16::MAX as usize);
        debug_assert!(total_len % 4 == 0);
        let word1 = ((total_len as u32) << 16) | (opcode as u32);
        self.bytes[0..4].copy_from_slice(&object_id.to_ne_bytes());
        self.bytes[4..8].copy_from_slice(&word1.to_ne_bytes());
        EncodedMessage { bytes: self.bytes, fds: self.fds }
    }
}

/// Decodes arguments from a `RawMessage` payload.
pub struct MsgReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> MsgReader<'a> {
    pub fn new(payload: &'a [u8]) -> Self {
        Self { buf: payload, pos: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    pub fn u32(&mut self) -> Result<u32, WireError> {
        if self.remaining() < 4 {
            return Err(WireError::InvalidMessage("truncated u32 in Wayland message".into()));
        }
        let val = u32::from_ne_bytes(self.buf[self.pos..self.pos + 4].try_into().unwrap());
        self.pos += 4;
        Ok(val)
    }

    pub fn i32(&mut self) -> Result<i32, WireError> {
        if self.remaining() < 4 {
            return Err(WireError::InvalidMessage("truncated i32 in Wayland message".into()));
        }
        let val = i32::from_ne_bytes(self.buf[self.pos..self.pos + 4].try_into().unwrap());
        self.pos += 4;
        Ok(val)
    }

    #[allow(dead_code)]
    pub fn fixed_f64(&mut self) -> Result<f64, WireError> {
        Ok(self.i32()? as f64 / 256.0)
    }

    pub fn str(&mut self) -> Result<&'a str, WireError> {
        let len = self.u32()? as usize;
        if len == 0 {
            return Err(WireError::InvalidMessage(
                "unexpected null string in Wayland message".into(),
            ));
        }
        let padded = len
            .checked_add(3)
            .ok_or_else(|| WireError::InvalidMessage("string length overflow".into()))?
            & !3;
        if self.remaining() < padded {
            return Err(WireError::InvalidMessage("truncated string in Wayland message".into()));
        }
        let slice = &self.buf[self.pos..self.pos + len];
        self.pos += padded;
        if slice.last() != Some(&0) {
            return Err(WireError::InvalidMessage("Wayland string missing NUL terminator".into()));
        }
        std::str::from_utf8(&slice[..len - 1])
            .map_err(|e| WireError::InvalidMessage(format!("invalid UTF-8 string: {e}")))
    }

    pub fn array(&mut self) -> Result<&'a [u8], WireError> {
        let len = self.u32()? as usize;
        let padded = len
            .checked_add(3)
            .ok_or_else(|| WireError::InvalidMessage("array length overflow".into()))?
            & !3;
        if self.remaining() < padded {
            return Err(WireError::InvalidMessage("truncated array in Wayland message".into()));
        }
        let slice = &self.buf[self.pos..self.pos + len];
        self.pos += padded;
        Ok(slice)
    }

    #[allow(dead_code)]
    pub fn fd(&mut self, inbound_fds: &mut VecDeque<OwnedFd>) -> Result<OwnedFd, WireError> {
        inbound_fds.pop_front().ok_or_else(|| {
            WireError::InvalidMessage("missing file descriptor in SCM_RIGHTS queue".into())
        })
    }
}

pub(crate) fn resolve_socket_path_with(
    wayland_display: Option<&OsStr>,
    xdg_runtime_dir: Option<&OsStr>,
) -> PathBuf {
    let display = wayland_display
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| OsStr::new(tema_ipc::DISPLAY_NAME));
    let display_path = Path::new(display);
    if display_path.is_absolute() {
        display_path.to_path_buf()
    } else {
        let runtime_dir = xdg_runtime_dir
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| OsStr::new("/tmp"));
        PathBuf::from(runtime_dir).join(display_path)
    }
}

/// Non-blocking Wayland Unix socket with connection-level `SCM_RIGHTS` queues
/// and object ID allocation/recycling.
pub struct WaylandSocket {
    stream: UnixStream,
    next_id: u32,
    recycled_ids: VecDeque<u32>,
    out_bytes: Vec<u8>,
    out_fds: VecDeque<OwnedFd>,
    in_bytes: Vec<u8>,
    inbound_fds: VecDeque<OwnedFd>,
}

impl WaylandSocket {
    #[allow(dead_code)]
    pub fn connect() -> anyhow::Result<Self> {
        let wayland_display = std::env::var_os("WAYLAND_DISPLAY");
        let xdg_runtime_dir = std::env::var_os("XDG_RUNTIME_DIR");
        let socket_path =
            resolve_socket_path_with(wayland_display.as_deref(), xdg_runtime_dir.as_deref());
        let stream = UnixStream::connect(&socket_path).with_context(|| {
            format!("failed to connect to Wayland socket at {}", socket_path.display())
        })?;
        Ok(Self::from_stream(stream))
    }

    pub fn from_stream(stream: UnixStream) -> Self {
        let _ = stream.set_nonblocking(true);
        Self {
            stream,
            next_id: WL_DISPLAY_ID + 1,
            recycled_ids: VecDeque::new(),
            out_bytes: Vec::new(),
            out_fds: VecDeque::new(),
            in_bytes: Vec::new(),
            inbound_fds: VecDeque::new(),
        }
    }

    pub fn has_pending_write(&self) -> bool {
        !self.out_bytes.is_empty() || !self.out_fds.is_empty()
    }

    pub fn alloc_id(&mut self) -> u32 {
        if let Some(id) = self.recycled_ids.pop_front() {
            return id;
        }
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn recycle_id(&mut self, id: u32) {
        if id > WL_DISPLAY_ID {
            self.recycled_ids.push_back(id);
        }
    }

    pub fn send(&mut self, msg: EncodedMessage) {
        self.out_bytes.extend_from_slice(&msg.bytes);
        self.out_fds.extend(msg.fds);
    }

    pub fn flush(&mut self) -> Result<(), WireError> {
        let deadline = Instant::now() + FLUSH_POLL_TIMEOUT;
        while !self.out_bytes.is_empty() {
            let iov = [IoSlice::new(&self.out_bytes)];
            let fd_count = self.out_fds.len().min(MAX_FDS_PER_SEND);
            let raw_fds: Vec<RawFd> = self
                .out_fds
                .iter()
                .take(fd_count)
                .map(|fd| fd.as_raw_fd())
                .collect();
            let rights = ControlMessage::ScmRights(&raw_fds);
            let cmsgs: &[ControlMessage] = if raw_fds.is_empty() { &[] } else { &[rights] };

            match sendmsg::<()>(
                self.stream.as_raw_fd(),
                &iov,
                cmsgs,
                MsgFlags::MSG_NOSIGNAL | MsgFlags::MSG_DONTWAIT,
                None,
            ) {
                Ok(0) => return Err(WireError::UnexpectedEof),
                Ok(n) => {
                    self.out_bytes.drain(..n);
                    self.out_fds.drain(..fd_count);
                }
                Err(Errno::EINTR) => continue,
                Err(Errno::EAGAIN) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(WireError::Io(std::io::Error::new(
                            ErrorKind::TimedOut,
                            "timed out flushing Wayland socket",
                        )));
                    }
                    let borrowed = unsafe { BorrowedFd::borrow_raw(self.stream.as_raw_fd()) };
                    let mut pfd = [PollFd::new(borrowed, PollFlags::POLLOUT)];
                    let timeout = PollTimeout::try_from(remaining).unwrap_or(PollTimeout::MAX);
                    match poll(&mut pfd, timeout) {
                        Ok(0) => {
                            return Err(WireError::Io(std::io::Error::new(
                                ErrorKind::TimedOut,
                                "timed out polling Wayland socket for write",
                            )))
                        }
                        Ok(_) => continue,
                        Err(Errno::EINTR) => continue,
                        Err(e) => return Err(WireError::Io(e.into())),
                    }
                }
                Err(e) => return Err(WireError::Io(e.into())),
            }
        }
        Ok(())
    }

    pub fn read_messages(&mut self) -> Result<Vec<RawMessage>, WireError> {
        let mut buf = [0u8; 8192];
        let mut cmsg_buf = vec![0u8; cmsg_space::<[RawFd; MAX_FDS_PER_SEND]>()];
        let mut eof = false;

        loop {
            let bytes_read = {
                let mut iov = [IoSliceMut::new(&mut buf)];
                match recvmsg::<()>(
                    self.stream.as_raw_fd(),
                    &mut iov,
                    Some(&mut cmsg_buf),
                    MsgFlags::MSG_CMSG_CLOEXEC | MsgFlags::MSG_DONTWAIT,
                ) {
                    Ok(msg) => {
                        let cmsgs = msg.cmsgs().map_err(|_| {
                            WireError::InvalidMessage(
                                "ancillary SCM_RIGHTS data truncated (MSG_CTRUNC)".into(),
                            )
                        })?;
                        for cmsg in cmsgs {
                            if let ControlMessageOwned::ScmRights(raw) = cmsg {
                                self.inbound_fds.extend(
                                    raw.into_iter()
                                        .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) }),
                                );
                            }
                        }
                        if msg.flags.contains(MsgFlags::MSG_CTRUNC) {
                            return Err(WireError::InvalidMessage(
                                "ancillary SCM_RIGHTS data truncated (MSG_CTRUNC)".into(),
                            ));
                        }
                        msg.bytes
                    }
                    Err(Errno::EINTR) => continue,
                    Err(Errno::EAGAIN) => break,
                    Err(e) => return Err(WireError::Io(e.into())),
                }
            };
            if bytes_read == 0 {
                eof = true;
                break;
            }
            self.in_bytes.extend_from_slice(&buf[..bytes_read]);
        }

        let mut messages = Vec::new();
        let mut offset = 0usize;
        while self.in_bytes.len() - offset >= 8 {
            let object_id =
                u32::from_ne_bytes(self.in_bytes[offset..offset + 4].try_into().unwrap());
            let word1 =
                u32::from_ne_bytes(self.in_bytes[offset + 4..offset + 8].try_into().unwrap());
            let size = (word1 >> 16) as usize;
            let opcode = (word1 & 0xFFFF) as u16;

            if size < 8 || size % 4 != 0 {
                if offset > 0 {
                    self.in_bytes.drain(..offset);
                }
                return Err(WireError::InvalidMessage(format!(
                    "invalid Wayland message size {size} for object {object_id}"
                )));
            }
            if self.in_bytes.len() - offset < size {
                break;
            }
            let payload = self.in_bytes[offset + 8..offset + size].to_vec();
            messages.push(RawMessage { object_id, opcode, payload });
            offset += size;
        }
        if offset > 0 {
            self.in_bytes.drain(..offset);
        }

        if eof && messages.is_empty() {
            return Err(WireError::UnexpectedEof);
        }

        Ok(messages)
    }

    /// Reads at least one Wayland message, waiting up to `timeout` using `nix::poll::poll`.
    pub fn recv_msg_timeout(&mut self, timeout: Duration) -> Result<Vec<RawMessage>, WireError> {
        if self.has_pending_write() {
            self.flush()?;
        }

        let immediate = self.read_messages()?;
        if !immediate.is_empty() {
            return Ok(immediate);
        }

        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(WireError::Io(std::io::Error::new(
                    ErrorKind::TimedOut,
                    "timed out waiting for Wayland event",
                )));
            }

            let mut flags = PollFlags::POLLIN;
            if self.has_pending_write() {
                flags |= PollFlags::POLLOUT;
            }
            let borrowed = unsafe { BorrowedFd::borrow_raw(self.stream.as_raw_fd()) };
            let mut pfd = [PollFd::new(borrowed, flags)];
            let poll_timeout = PollTimeout::try_from(remaining).unwrap_or(PollTimeout::MAX);

            match poll(&mut pfd, poll_timeout) {
                Ok(0) => {
                    return Err(WireError::Io(std::io::Error::new(
                        ErrorKind::TimedOut,
                        "timed out waiting for Wayland event",
                    )));
                }
                Ok(_) => {
                    if self.has_pending_write() {
                        self.flush()?;
                    }
                    let msgs = self.read_messages()?;
                    if !msgs.is_empty() {
                        return Ok(msgs);
                    }
                }
                Err(Errno::EINTR) => continue,
                Err(e) => return Err(WireError::Io(e.into())),
            }
        }
    }

    #[allow(dead_code)]
    pub fn inbound_fds_mut(&mut self) -> &mut VecDeque<OwnedFd> {
        &mut self.inbound_fds
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        nix::sys::memfd::{memfd_create, MFdFlags},
        std::{
            fs::File,
            io::{Read, Seek, SeekFrom, Write},
        },
    };

    #[test]
    fn wire_encode_decode_roundtrips_strings_fixed_and_ints() {
        let mut b = MsgBuilder::new();
        b.u32(42)
            .i32(-17)
            .fixed(384) // 1.5 in 24.8 fixed-point
            .fixed_f64(-2.25)
            .str("")
            .str("abc")
            .str("wayland")
            .array(&[1, 2, 3])
            .array(&[]);
        let encoded = b.finish(9, 3);

        assert_eq!(encoded.bytes.len() % 4, 0);
        let object_id = u32::from_ne_bytes(encoded.bytes[0..4].try_into().unwrap());
        let word1 = u32::from_ne_bytes(encoded.bytes[4..8].try_into().unwrap());
        assert_eq!(object_id, 9);
        assert_eq!((word1 >> 16) as usize, encoded.bytes.len());
        assert_eq!((word1 & 0xFFFF) as u16, 3);

        let mut r = MsgReader::new(&encoded.bytes[8..]);
        assert_eq!(r.u32().unwrap(), 42);
        assert_eq!(r.i32().unwrap(), -17);
        assert!((r.fixed_f64().unwrap() - 1.5).abs() < f64::EPSILON);
        assert!((r.fixed_f64().unwrap() + 2.25).abs() < f64::EPSILON);
        assert_eq!(r.str().unwrap(), "");
        assert_eq!(r.str().unwrap(), "abc");
        assert_eq!(r.str().unwrap(), "wayland");
        assert_eq!(r.array().unwrap(), &[1, 2, 3]);
        assert_eq!(r.array().unwrap(), &[] as &[u8]);
        assert_eq!(r.remaining(), 0);
    }

    #[test]
    fn wire_resolves_wayland_display_and_runtime_dir_fallbacks() {
        assert_eq!(
            resolve_socket_path_with(None, None),
            PathBuf::from(format!("/tmp/{}", tema_ipc::DISPLAY_NAME))
        );
        assert_eq!(
            resolve_socket_path_with(Some(OsStr::new("")), Some(OsStr::new(""))),
            PathBuf::from(format!("/tmp/{}", tema_ipc::DISPLAY_NAME))
        );
        assert_eq!(
            resolve_socket_path_with(
                Some(OsStr::new("wayland-7")),
                Some(OsStr::new("/run/user/1000"))
            ),
            PathBuf::from("/run/user/1000/wayland-7")
        );
        assert_eq!(
            resolve_socket_path_with(Some(OsStr::new("/custom/sock")), None),
            PathBuf::from("/custom/sock")
        );
    }

    #[test]
    fn wire_socket_pair_transfers_messages_and_scm_rights_fds_after_caller_closes_fd() {
        let (a, b) = UnixStream::pair().unwrap();
        let mut client = WaylandSocket::from_stream(a);
        let mut server = WaylandSocket::from_stream(b);

        {
            let memfd = memfd_create(c"wire-test", MFdFlags::MFD_CLOEXEC).unwrap();
            let mut file = File::from(memfd);
            file.write_all(b"tema-e2e-fd-payload").unwrap();
            file.seek(SeekFrom::Start(0)).unwrap();

            let mut msg = MsgBuilder::new();
            msg.u32(77);
            msg.fd(&file).unwrap();
            msg.i32(21);
            client.send(msg.finish(5, 0));
        }

        client.flush().unwrap();

        let msgs = server.recv_msg_timeout(Duration::from_millis(500)).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].object_id, 5);
        assert_eq!(msgs[0].opcode, 0);

        let mut reader = MsgReader::new(&msgs[0].payload);
        assert_eq!(reader.u32().unwrap(), 77);
        let received_fd = reader.fd(server.inbound_fds_mut()).unwrap();
        assert_eq!(reader.i32().unwrap(), 21);
        assert_eq!(reader.remaining(), 0);

        let mut received_file = File::from(received_fd);
        let mut content = String::new();
        received_file.read_to_string(&mut content).unwrap();
        assert_eq!(content, "tema-e2e-fd-payload");
    }

    #[test]
    fn wire_socket_recv_msg_timeout_times_out_when_idle() {
        let (a, _b) = UnixStream::pair().unwrap();
        let mut sock = WaylandSocket::from_stream(a);
        let err = sock
            .recv_msg_timeout(Duration::from_millis(20))
            .unwrap_err();
        match err {
            WireError::Io(io_err) => assert_eq!(io_err.kind(), ErrorKind::TimedOut),
            other => panic!("expected TimedOut IO error, got {other:?}"),
        }
    }
}
