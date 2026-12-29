use std::{
    collections::VecDeque,
    fmt::Write as _,
    io,
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::net::UnixStream,
    },
    time::{Duration, Instant},
};

use rustix::event::PollFlags;

use crate::wire::{Message, MessageType, Value, WireError};

const MAX_SASL_LINE_LEN: usize = 16 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum HandshakeError {
    #[error("I/O error during D-Bus handshake: {0}")]
    Io(#[from] io::Error),
    #[error("D-Bus handshake timed out")]
    TimedOut,
    #[error("D-Bus authentication rejected: {0}")]
    AuthRejected(String),
    #[error("D-Bus wire error during Hello: {0}")]
    Wire(#[from] WireError),
    #[error("D-Bus Hello returned error {name}: {message}")]
    HelloFailed { name: String, message: String },
    #[error("D-Bus Hello reply missing unique name string")]
    MissingUniqueName,
}

pub struct HandshakeResult {
    pub stream: UnixStream,
    pub unique_name: String,
    pub unix_fds_supported: bool,
    pub buffered_bytes: Vec<u8>,
    pub buffered_fds: VecDeque<OwnedFd>,
}

/// Runs D-Bus SASL `EXTERNAL`, `NEGOTIATE_UNIX_FD`, `BEGIN`, and `Hello` on `stream`.
pub fn perform_handshake(
    stream: UnixStream,
    timeout: Duration,
) -> Result<HandshakeResult, HandshakeError> {
    stream.set_nonblocking(true)?;
    let deadline = Instant::now() + timeout;
    let fd = stream.as_fd();
    let mut buffered_bytes = Vec::new();
    let mut buffered_fds = VecDeque::new();

    let uid = rustix::process::geteuid().as_raw();
    let uid_dec = uid.to_string();
    let mut uid_hex = String::with_capacity(uid_dec.len() * 2);
    for b in uid_dec.as_bytes() {
        let _ = write!(uid_hex, "{b:02x}");
    }
    let auth_cmd = format!("\0AUTH EXTERNAL {uid_hex}\r\n");
    crate::io::write_all_with_fds(fd, auth_cmd.as_bytes(), &[], Some(deadline))
        .map_err(map_io_err)?;

    let auth_line = read_line_crlf_deadline(fd, &mut buffered_bytes, &mut buffered_fds, deadline)?;
    if !auth_line.starts_with("OK ") {
        return Err(HandshakeError::AuthRejected(auth_line));
    }

    crate::io::write_all_with_fds(fd, b"NEGOTIATE_UNIX_FD\r\n", &[], Some(deadline))
        .map_err(map_io_err)?;
    let fd_line = read_line_crlf_deadline(fd, &mut buffered_bytes, &mut buffered_fds, deadline)?;
    let unix_fds_supported = if fd_line == "AGREE_UNIX_FD" {
        true
    } else if fd_line.starts_with("ERROR") {
        false
    } else {
        return Err(HandshakeError::AuthRejected(fd_line));
    };

    crate::io::write_all_with_fds(fd, b"BEGIN\r\n", &[], Some(deadline)).map_err(map_io_err)?;

    let hello = Message::method_call(
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "Hello",
    )
    .with_serial(1);
    let hello_bytes = hello.encode()?;
    crate::io::write_all_with_fds(fd, &hello_bytes, &[], Some(deadline)).map_err(map_io_err)?;

    let unique_name = loop {
        if let Some(frame_len) = Message::peek_frame_len(&buffered_bytes)? {
            if buffered_bytes.len() >= frame_len {
                let (msg, _) = Message::decode(&buffered_bytes[..frame_len])?;
                buffered_bytes.drain(..frame_len);
                let _fds =
                    crate::io::take_fds(&mut buffered_fds, msg.unix_fds.unwrap_or(0) as usize)?;

                if msg.kind == MessageType::MethodReturn && msg.reply_serial == Some(1) {
                    let Some(Value::String(name)) = msg.body.into_iter().next() else {
                        return Err(HandshakeError::MissingUniqueName);
                    };
                    break name;
                }
                if msg.kind == MessageType::Error && msg.reply_serial == Some(1) {
                    let name = msg.error_name.unwrap_or_default();
                    let message = match msg.body.into_iter().next() {
                        Some(Value::String(s)) => s,
                        _ => String::new(),
                    };
                    return Err(HandshakeError::HelloFailed { name, message });
                }
                continue;
            }
        }

        read_more_into_buffer(fd, &mut buffered_bytes, &mut buffered_fds, deadline)?;
    };

    Ok(HandshakeResult {
        stream,
        unique_name,
        unix_fds_supported,
        buffered_bytes,
        buffered_fds,
    })
}

fn read_line_crlf_deadline(
    fd: BorrowedFd<'_>,
    buffered_bytes: &mut Vec<u8>,
    buffered_fds: &mut VecDeque<OwnedFd>,
    deadline: Instant,
) -> Result<String, HandshakeError> {
    loop {
        if let Some(idx) = buffered_bytes.windows(2).position(|w| w == b"\r\n") {
            if idx > MAX_SASL_LINE_LEN {
                return Err(HandshakeError::AuthRejected("SASL line exceeds 16 KiB".into()));
            }
            let line_bytes: Vec<u8> = buffered_bytes.drain(..idx + 2).take(idx).collect();
            return String::from_utf8(line_bytes)
                .map_err(|_| HandshakeError::AuthRejected("non-UTF-8 SASL response".into()));
        }
        if buffered_bytes.len() >= MAX_SASL_LINE_LEN {
            return Err(HandshakeError::AuthRejected("SASL line exceeds 16 KiB".into()));
        }
        read_more_into_buffer(fd, buffered_bytes, buffered_fds, deadline)?;
    }
}

fn read_more_into_buffer(
    fd: BorrowedFd<'_>,
    buffered_bytes: &mut Vec<u8>,
    buffered_fds: &mut VecDeque<OwnedFd>,
    deadline: Instant,
) -> Result<(), HandshakeError> {
    let mut tmp = [0u8; 4096];
    loop {
        match crate::io::recvmsg_once(fd, &mut tmp, buffered_fds) {
            Ok(0) => return Err(HandshakeError::Io(io::Error::from(io::ErrorKind::UnexpectedEof))),
            Ok(n) => {
                buffered_bytes.extend_from_slice(&tmp[..n]);
                return Ok(());
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                crate::io::poll_fd(fd, PollFlags::IN, Some(deadline)).map_err(map_io_err)?;
            }
            Err(e) => return Err(map_io_err(e)),
        }
    }
}

fn map_io_err(err: io::Error) -> HandshakeError {
    if err.kind() == io::ErrorKind::TimedOut {
        HandshakeError::TimedOut
    } else {
        HandshakeError::Io(err)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        io::{BufRead, BufReader, Read, Write},
        os::unix::net::UnixStream,
        time::Duration,
    };

    use crate::wire::{Message, Value};

    use super::{perform_handshake, HandshakeError};

    fn read_sasl_line(reader: &mut BufReader<UnixStream>) -> String {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        line
    }

    #[test]
    fn sasl_external_with_unix_fd_and_hello_preserves_trailing_messages() {
        let (client, server) = UnixStream::pair().unwrap();

        let server_thread = std::thread::spawn(move || {
            let mut reader = BufReader::new(server);
            let mut nul = [0u8; 1];
            reader.read_exact(&mut nul).unwrap();
            assert_eq!(nul, [0]);

            let auth = read_sasl_line(&mut reader);
            assert!(auth.starts_with("AUTH EXTERNAL "));
            reader.get_mut().write_all(b"OK deadbeef\r\n").unwrap();

            let neg = read_sasl_line(&mut reader);
            assert_eq!(neg, "NEGOTIATE_UNIX_FD\r\n");
            reader.get_mut().write_all(b"AGREE_UNIX_FD\r\n").unwrap();

            let begin = read_sasl_line(&mut reader);
            assert_eq!(begin, "BEGIN\r\n");

            let mut hdr = [0u8; 16];
            reader.read_exact(&mut hdr).unwrap();
            let frame_len = Message::peek_frame_len(&hdr).unwrap().unwrap();
            let mut full = vec![0u8; frame_len];
            full[..16].copy_from_slice(&hdr);
            reader.read_exact(&mut full[16..]).unwrap();
            let (hello, _) = Message::decode(&full).unwrap();
            assert_eq!(hello.member(), Some("Hello"));
            assert_eq!(hello.serial(), 1);

            let reply = Message::method_return(1, Some(":1.42".to_string())).arg(":1.42");
            let name_acquired =
                Message::signal("/org/freedesktop/DBus", "org.freedesktop.DBus", "NameAcquired")
                    .arg(":1.42")
                    .with_serial(2);

            let mut coalesced = reply.encode().unwrap();
            coalesced.extend_from_slice(&name_acquired.encode().unwrap());
            reader.get_mut().write_all(&coalesced).unwrap();
        });

        let result = perform_handshake(client, Duration::from_secs(2)).unwrap();
        assert_eq!(result.unique_name, ":1.42");
        assert!(result.unix_fds_supported);
        assert!(result.buffered_fds.is_empty());

        let (trailing, consumed) = Message::decode(&result.buffered_bytes).unwrap();
        assert_eq!(consumed, result.buffered_bytes.len());
        assert_eq!(trailing.member(), Some("NameAcquired"));
        assert_eq!(trailing.body(), &[Value::String(":1.42".to_string())]);

        server_thread.join().unwrap();
    }

    #[test]
    fn sasl_handles_unix_fd_rejected_gracefully() {
        let (client, server) = UnixStream::pair().unwrap();

        let server_thread = std::thread::spawn(move || {
            let mut reader = BufReader::new(server);
            let mut nul = [0u8; 1];
            reader.read_exact(&mut nul).unwrap();
            let _auth = read_sasl_line(&mut reader);
            reader.get_mut().write_all(b"OK 1234\r\n").unwrap();

            let _neg = read_sasl_line(&mut reader);
            reader
                .get_mut()
                .write_all(b"ERROR \"unix fds disabled\"\r\n")
                .unwrap();

            let _begin = read_sasl_line(&mut reader);
            let mut hdr = [0u8; 16];
            reader.read_exact(&mut hdr).unwrap();
            let frame_len = Message::peek_frame_len(&hdr).unwrap().unwrap();
            let mut rest = vec![0u8; frame_len - 16];
            reader.read_exact(&mut rest).unwrap();

            let reply = Message::method_return(1, Some(":1.7".to_string())).arg(":1.7");
            reader
                .get_mut()
                .write_all(&reply.encode().unwrap())
                .unwrap();
        });

        let result = perform_handshake(client, Duration::from_secs(2)).unwrap();
        assert_eq!(result.unique_name, ":1.7");
        assert!(!result.unix_fds_supported);
        assert!(result.buffered_bytes.is_empty());

        server_thread.join().unwrap();
    }

    #[test]
    fn sasl_auth_rejected_unexpected_eof_and_timeout_return_typed_errors() {
        // 1. Auth rejected
        {
            let (client, server) = UnixStream::pair().unwrap();
            let handle = std::thread::spawn(move || {
                let mut reader = BufReader::new(server);
                let mut nul = [0u8; 1];
                reader.read_exact(&mut nul).unwrap();
                let _ = read_sasl_line(&mut reader);
                reader
                    .get_mut()
                    .write_all(b"REJECTED EXTERNAL\r\n")
                    .unwrap();
            });
            let err = perform_handshake(client, Duration::from_secs(2))
                .err()
                .unwrap();
            assert!(matches!(err, HandshakeError::AuthRejected(msg) if msg == "REJECTED EXTERNAL"));
            handle.join().unwrap();
        }

        // 2. Unexpected EOF
        {
            let (client, server) = UnixStream::pair().unwrap();
            let handle = std::thread::spawn(move || {
                let mut reader = BufReader::new(server);
                let mut nul = [0u8; 1];
                reader.read_exact(&mut nul).unwrap();
                let _ = read_sasl_line(&mut reader);
            });
            let err = perform_handshake(client, Duration::from_secs(2))
                .err()
                .unwrap();
            assert!(
                matches!(err, HandshakeError::Io(ref e) if e.kind() == io::ErrorKind::UnexpectedEof)
            );
            handle.join().unwrap();
        }

        // 3. Timeout
        {
            let (client, _server) = UnixStream::pair().unwrap();
            let err = perform_handshake(client, Duration::from_millis(50))
                .err()
                .unwrap();
            assert!(matches!(err, HandshakeError::TimedOut));
        }
    }
}
