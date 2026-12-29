//! Low-level `poll(2)` + `sendmsg(2)`/`recvmsg(2)` helpers for synchronous D-Bus I/O.
//!
//! This module is used only by [`crate::handshake`] (one-time connection setup) and
//! [`crate::blocking::BlockingClient`] (synchronous/CLI callers that don't run a
//! `tema_runner::Runner`). Persistent daemon connections (`DbusConnection<S>`) drive
//! all steady-state I/O through `Runner` + `io_uring` instead.
//!
//! `poll(2)` on a non-blocking `UnixStream` is used rather than blocking syscalls or
//! `SO_RCVTIMEO`/`SO_SNDTIMEO` because:
//! - It enforces a single total deadline across partial reads/writes, `EINTR`, and
//!   unrelated signals arriving before a method reply (socket timeouts reset on every
//!   syscall).
//! - It needs no extra kernel fd (unlike `epoll` or spinning up a temporary `io_uring`
//!   ring) and has no `FD_SETSIZE` (1024) limit (unlike `select`).
//! - The socket stays `O_NONBLOCK` with no `setsockopt` toggling when handed off from
//!   `perform_handshake` to either `BlockingClient` or `DbusConnection<S>`.

use std::{
    collections::VecDeque,
    io::{self, IoSlice, IoSliceMut},
    mem::MaybeUninit,
    os::fd::{BorrowedFd, OwnedFd},
    time::Instant,
};

use rustix::{
    event::{poll, PollFd, PollFlags, Timespec},
    net::{
        recvmsg, sendmsg, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
        SendAncillaryBuffer, SendAncillaryMessage, SendFlags,
    },
};

use crate::wire::WireError;

/// Maximum number of file descriptors transferred in a single `sendmsg(2)`/`recvmsg(2)` call
/// (Linux `SCM_MAX_FD` is 253).
const MAX_SCM_RIGHTS_FDS: usize = 253;

/// Polls `fd` for `events` until ready or `deadline` expires.
pub(crate) fn poll_fd(
    fd: BorrowedFd<'_>,
    events: PollFlags,
    deadline: Option<Instant>,
) -> io::Result<()> {
    let mut pfds = [PollFd::new(&fd, events)];

    loop {
        let timeout: Option<Timespec> = match deadline {
            None => None,
            Some(d) => {
                let remaining = d.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::from(io::ErrorKind::TimedOut));
                }
                let secs = remaining.as_secs().min(i64::MAX as u64) as i64;
                let nanos = remaining.subsec_nanos() as _;
                Some(Timespec { tv_sec: secs, tv_nsec: nanos })
            }
        };

        match poll(&mut pfds, timeout.as_ref()) {
            Ok(0) => {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    return Err(io::Error::from(io::ErrorKind::TimedOut));
                }
            }
            Ok(_) => return Ok(()),
            Err(err) => {
                let io_err = io::Error::from(err);
                if io_err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(io_err);
            }
        }
    }
}

/// Receives bytes and any `SCM_RIGHTS` file descriptors via `recvmsg(2)`.
pub(crate) fn recvmsg_once(
    fd: BorrowedFd<'_>,
    buf: &mut [u8],
    fds_out: &mut VecDeque<OwnedFd>,
) -> io::Result<usize> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_SCM_RIGHTS_FDS))];

    let (bytes, flags, mut control) = loop {
        let mut iov = [IoSliceMut::new(buf)];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        match recvmsg(fd, &mut iov, &mut control, RecvFlags::CMSG_CLOEXEC) {
            Ok(msg) => break (msg.bytes, msg.flags, control),
            Err(err) => {
                let io_err = io::Error::from(err);
                if io_err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(io_err);
            }
        }
    };

    let mut received_fds = Vec::new();
    for cmsg in control.drain() {
        if let RecvAncillaryMessage::ScmRights(fds) = cmsg {
            received_fds.extend(fds);
        }
    }

    if flags.contains(ReturnFlags::CTRUNC) {
        drop(received_fds);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "control message truncated (MSG_CTRUNC)",
        ));
    }

    fds_out.extend(received_fds);
    Ok(bytes)
}

/// Sends bytes and optional `SCM_RIGHTS` file descriptors via `sendmsg(2)`.
pub(crate) fn sendmsg_once(
    fd: BorrowedFd<'_>,
    buf: &[u8],
    fds: &[BorrowedFd<'_>],
) -> io::Result<usize> {
    if fds.len() > MAX_SCM_RIGHTS_FDS {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "too many file descriptors"));
    }

    let iov = [IoSlice::new(buf)];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_SCM_RIGHTS_FDS))];
    let mut control = if fds.is_empty() {
        SendAncillaryBuffer::new(&mut [])
    } else {
        let mut buf = SendAncillaryBuffer::new(&mut space);
        if !buf.push(SendAncillaryMessage::ScmRights(fds)) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "too many file descriptors"));
        }
        buf
    };

    loop {
        match sendmsg(fd, &iov, &mut control, SendFlags::NOSIGNAL) {
            Ok(n) => return Ok(n),
            Err(err) => {
                let io_err = io::Error::from(err);
                if io_err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(io_err);
            }
        }
    }
}

/// Writes the entire `buf` along with `fds` (attached until at least 1 byte is sent).
pub(crate) fn write_all_with_fds(
    fd: BorrowedFd<'_>,
    mut buf: &[u8],
    fds: &[BorrowedFd<'_>],
    deadline: Option<Instant>,
) -> io::Result<()> {
    let mut pending_fds = fds;
    while !buf.is_empty() {
        match sendmsg_once(fd, buf, pending_fds) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(n) => {
                buf = &buf[n..];
                pending_fds = &[];
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                poll_fd(fd, PollFlags::OUT, deadline)?;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Drains `needed` file descriptors from `fds` or returns `WireError::InvalidHeader`.
pub(crate) fn take_fds(
    fds: &mut VecDeque<OwnedFd>,
    needed: usize,
) -> Result<Vec<OwnedFd>, WireError> {
    if fds.len() < needed {
        return Err(WireError::InvalidHeader("missing unix fds"));
    }
    Ok(fds.drain(..needed).collect())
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

    use rustix::event::PollFlags;

    use crate::wire::WireError;

    use super::{poll_fd, recvmsg_once, take_fds, write_all_with_fds};

    #[test]
    fn write_all_with_fds_and_recvmsg_once_transfer_scm_rights() {
        let (tx, rx) = UnixStream::pair().unwrap();
        let (pipe_r, mut pipe_w) = UnixStream::pair().unwrap();
        let fd_to_send: OwnedFd = pipe_r.into();

        write_all_with_fds(
            tx.as_fd(),
            b"hello",
            &[fd_to_send.as_fd()],
            Some(Instant::now() + Duration::from_secs(1)),
        )
        .unwrap();
        drop(fd_to_send);

        poll_fd(rx.as_fd(), PollFlags::IN, Some(Instant::now() + Duration::from_secs(1))).unwrap();
        let mut buf = [0u8; 16];
        let mut fds = VecDeque::new();
        let n = recvmsg_once(rx.as_fd(), &mut buf, &mut fds).unwrap();
        assert_eq!(&buf[..n], b"hello");

        let mut received = take_fds(&mut fds, 1).unwrap();
        assert!(fds.is_empty());

        let mut received_sock = UnixStream::from(received.pop().unwrap());
        pipe_w.write_all(b"ok").unwrap();
        let mut check = [0u8; 2];
        received_sock.read_exact(&mut check).unwrap();
        assert_eq!(&check, b"ok");
    }

    #[test]
    fn take_fds_rejects_missing_fds_without_panicking() {
        let mut fds = VecDeque::new();
        assert_eq!(
            take_fds(&mut fds, 1).unwrap_err(),
            WireError::InvalidHeader("missing unix fds")
        );
    }

    #[test]
    fn sendmsg_once_rejects_more_than_scm_max_fd() {
        let (tx, _rx) = UnixStream::pair().unwrap();
        let fds = vec![tx.as_fd(); super::MAX_SCM_RIGHTS_FDS + 1];
        let err = super::sendmsg_once(tx.as_fd(), b"x", &fds).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }
}
