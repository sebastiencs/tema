use std::{
    collections::VecDeque,
    io,
    os::fd::{FromRawFd, OwnedFd, RawFd},
    time::{Duration, Instant},
};

use crate::wire::WireError;

#[repr(C, align(8))]
struct ControlBuf([u8; 4096]);

/// Polls `fd` for `events` until ready or `deadline` expires.
pub(crate) fn poll_fd(fd: RawFd, events: i16, deadline: Option<Instant>) -> io::Result<()> {
    let mut pfd = libc::pollfd { fd, events, revents: 0 };

    loop {
        let timeout_ms: libc::c_int = match deadline {
            None => -1,
            Some(d) => {
                let remaining = d.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::from(io::ErrorKind::TimedOut));
                }
                let ms = remaining.as_millis().min(i32::MAX as u128) as i32;
                if remaining > Duration::ZERO && ms == 0 {
                    1
                } else {
                    ms
                }
            }
        };

        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if rc == 0 {
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(io::Error::from(io::ErrorKind::TimedOut));
            }
            continue;
        }
        return Ok(());
    }
}

/// Receives bytes and any `SCM_RIGHTS` file descriptors via `recvmsg(2)`.
pub(crate) fn recvmsg_once(
    fd: RawFd,
    buf: &mut [u8],
    fds_out: &mut VecDeque<OwnedFd>,
) -> io::Result<usize> {
    let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
    let mut cbuf = ControlBuf([0u8; 4096]);
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.0.as_mut_ptr().cast();

    let n = loop {
        msg.msg_controllen = cbuf.0.len() as _;
        msg.msg_flags = 0;

        let n = unsafe { libc::recvmsg(fd, &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        break n as usize;
    };

    let mut received_fds = Vec::new();
    let hdr_len = unsafe { libc::CMSG_LEN(0) as usize };
    let control_end = unsafe { cbuf.0.as_ptr().add(msg.msg_controllen as usize) };

    let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
    while !cmsg.is_null() {
        let header = unsafe { &*cmsg };
        if header.cmsg_level == libc::SOL_SOCKET && header.cmsg_type == libc::SCM_RIGHTS {
            let data_ptr = unsafe { libc::CMSG_DATA(cmsg) };
            let avail_bytes = (control_end as usize).saturating_sub(data_ptr as usize);
            let fd_bytes = (header.cmsg_len as usize)
                .saturating_sub(hdr_len)
                .min(avail_bytes);
            let fd_count = fd_bytes / std::mem::size_of::<RawFd>();
            for i in 0..fd_count {
                let raw_fd = unsafe { std::ptr::read_unaligned(data_ptr.cast::<RawFd>().add(i)) };
                received_fds.push(unsafe { OwnedFd::from_raw_fd(raw_fd) });
            }
        }
        cmsg = unsafe { libc::CMSG_NXTHDR(&msg, cmsg) };
    }

    if msg.msg_flags & libc::MSG_CTRUNC != 0 {
        drop(received_fds);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "control message truncated (MSG_CTRUNC)",
        ));
    }

    fds_out.extend(received_fds);
    Ok(n)
}

/// Sends bytes and optional `SCM_RIGHTS` file descriptors via `sendmsg(2)`.
pub(crate) fn sendmsg_once(fd: RawFd, buf: &[u8], fds: &[RawFd]) -> io::Result<usize> {
    let mut iov = libc::iovec { iov_base: buf.as_ptr().cast_mut().cast(), iov_len: buf.len() };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;

    let mut cbuf: Vec<u64>;
    if !fds.is_empty() {
        let payload_bytes = fds
            .len()
            .checked_mul(std::mem::size_of::<RawFd>())
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "too many file descriptors")
            })?;

        let space = unsafe { libc::CMSG_SPACE(payload_bytes) } as usize;
        let words = space.div_ceil(std::mem::size_of::<u64>());
        cbuf = vec![0u64; words];
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = space as _;

        let cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
        if cmsg.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "failed to initialize control header",
            ));
        }
        unsafe {
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(payload_bytes) as _;
            std::ptr::copy_nonoverlapping(
                fds.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                payload_bytes as usize,
            );
        }
    } else {
        msg.msg_control = std::ptr::null_mut();
        msg.msg_controllen = 0;
    }

    loop {
        let n = unsafe { libc::sendmsg(fd, &msg, libc::MSG_NOSIGNAL) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        return Ok(n as usize);
    }
}

/// Writes the entire `buf` along with `fds` (attached until at least 1 byte is sent).
pub(crate) fn write_all_with_fds(
    fd: RawFd,
    mut buf: &[u8],
    fds: &[RawFd],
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
                poll_fd(fd, libc::POLLOUT, deadline)?;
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
            fd::{AsRawFd, OwnedFd},
            unix::net::UnixStream,
        },
        time::{Duration, Instant},
    };

    use crate::wire::WireError;

    use super::{poll_fd, recvmsg_once, take_fds, write_all_with_fds};

    #[test]
    fn write_all_with_fds_and_recvmsg_once_transfer_scm_rights() {
        let (tx, rx) = UnixStream::pair().unwrap();
        let (pipe_r, mut pipe_w) = UnixStream::pair().unwrap();
        let fd_to_send: OwnedFd = pipe_r.into();

        write_all_with_fds(
            tx.as_raw_fd(),
            b"hello",
            &[fd_to_send.as_raw_fd()],
            Some(Instant::now() + Duration::from_secs(1)),
        )
        .unwrap();
        drop(fd_to_send);

        poll_fd(rx.as_raw_fd(), libc::POLLIN, Some(Instant::now() + Duration::from_secs(1)))
            .unwrap();
        let mut buf = [0u8; 16];
        let mut fds = VecDeque::new();
        let n = recvmsg_once(rx.as_raw_fd(), &mut buf, &mut fds).unwrap();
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
}
