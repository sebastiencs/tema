use std::{
    ffi::OsString,
    io,
    os::{
        linux::net::SocketAddrExt,
        unix::{
            ffi::OsStringExt,
            net::{SocketAddr, UnixStream},
        },
    },
    path::PathBuf,
};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AddressError {
    #[error("no D-Bus address available for {0}")]
    NotAvailable(&'static str),
    #[error("invalid D-Bus address entry: {0}")]
    Invalid(String),
    #[error("unsupported D-Bus transport: {0}")]
    UnsupportedTransport(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusKind {
    Session,
    System,
    Starter,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusAddress {
    UnixPath(PathBuf),
    UnixAbstract(Vec<u8>),
}

/// Parses a semicolon-separated D-Bus address string into `BusAddress` entries.
pub fn parse_bus_addresses(spec: &str) -> Result<Vec<BusAddress>, AddressError> {
    let mut addrs = Vec::new();
    let mut unsupported: Option<String> = None;
    let mut saw_entry = false;

    for entry in spec.split(';').filter(|s| !s.is_empty()) {
        saw_entry = true;
        let Some((transport, rest)) = entry.split_once(':') else {
            return Err(AddressError::Invalid(entry.to_string()));
        };
        if transport != "unix" {
            if unsupported.is_none() {
                unsupported = Some(transport.to_string());
            }
            continue;
        }
        addrs.push(parse_unix_entry(rest, entry)?);
    }

    if !saw_entry {
        return Err(AddressError::Invalid(spec.to_string()));
    }
    if addrs.is_empty() {
        if let Some(transport) = unsupported {
            return Err(AddressError::UnsupportedTransport(transport));
        }
        return Err(AddressError::Invalid(spec.to_string()));
    }
    Ok(addrs)
}

fn parse_unix_entry(rest: &str, full_entry: &str) -> Result<BusAddress, AddressError> {
    let mut path: Option<Vec<u8>> = None;
    let mut abstract_name: Option<Vec<u8>> = None;

    for pair in rest.split(',').filter(|s| !s.is_empty()) {
        let Some((key, value)) = pair.split_once('=') else {
            return Err(AddressError::Invalid(full_entry.to_string()));
        };
        if key.is_empty() {
            return Err(AddressError::Invalid(full_entry.to_string()));
        }
        let decoded = percent_decode(value)?;
        match key {
            "path" => {
                if path.is_some() || abstract_name.is_some() || decoded.is_empty() {
                    return Err(AddressError::Invalid(full_entry.to_string()));
                }
                path = Some(decoded);
            }
            "abstract" => {
                if abstract_name.is_some() || path.is_some() || decoded.is_empty() {
                    return Err(AddressError::Invalid(full_entry.to_string()));
                }
                abstract_name = Some(decoded);
            }
            _ => {}
        }
    }

    match (path, abstract_name) {
        (Some(p), None) => Ok(BusAddress::UnixPath(PathBuf::from(OsString::from_vec(p)))),
        (None, Some(a)) => Ok(BusAddress::UnixAbstract(a)),
        _ => Err(AddressError::Invalid(full_entry.to_string())),
    }
}

fn percent_decode(input: &str) -> Result<Vec<u8>, AddressError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(AddressError::Invalid(input.to_string()));
            }
            let hi =
                hex_nibble(bytes[i + 1]).ok_or_else(|| AddressError::Invalid(input.to_string()))?;
            let lo =
                hex_nibble(bytes[i + 2]).ok_or_else(|| AddressError::Invalid(input.to_string()))?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Resolves candidate D-Bus addresses for `kind` from environment variables or defaults.
pub fn resolve_bus_addresses(kind: BusKind) -> Result<Vec<BusAddress>, AddressError> {
    match kind {
        BusKind::Starter => {
            let Some(spec) = env_var_non_empty("DBUS_STARTER_ADDRESS") else {
                return Err(AddressError::NotAvailable("starter"));
            };
            parse_bus_addresses(&spec)
        }
        BusKind::Session => {
            if let Some(spec) = env_var_non_empty("DBUS_SESSION_BUS_ADDRESS") {
                return parse_bus_addresses(&spec);
            }
            if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty())
            {
                return Ok(vec![BusAddress::UnixPath(PathBuf::from(runtime_dir).join("bus"))]);
            }
            Err(AddressError::NotAvailable("session"))
        }
        BusKind::System => {
            if let Some(spec) = env_var_non_empty("DBUS_SYSTEM_BUS_ADDRESS") {
                return parse_bus_addresses(&spec);
            }
            Ok(vec![BusAddress::UnixPath(PathBuf::from("/run/dbus/system_bus_socket"))])
        }
    }
}

fn env_var_non_empty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Connects to a single resolved `BusAddress`.
pub fn connect_unix(addr: &BusAddress) -> io::Result<UnixStream> {
    match addr {
        BusAddress::UnixPath(path) => UnixStream::connect(path),
        BusAddress::UnixAbstract(name) => {
            let sock_addr = SocketAddr::from_abstract_name(name)?;
            UnixStream::connect_addr(&sock_addr)
        }
    }
}

/// Attempts to connect to the first reachable address in `addrs`.
pub fn connect_any(addrs: &[BusAddress]) -> io::Result<UnixStream> {
    let mut last_err = None;
    for addr in addrs {
        match connect_unix(addr) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "no D-Bus addresses provided")
    }))
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        os::{
            linux::net::SocketAddrExt,
            unix::net::{SocketAddr, UnixListener},
        },
        path::PathBuf,
    };

    use super::{connect_unix, parse_bus_addresses, AddressError, BusAddress};

    #[test]
    fn parses_unix_path_abstract_percent_decoding_and_fallback_list() {
        let parsed = parse_bus_addresses(
            "tcp:host=127.0.0.1,port=1234;unix:path=/tmp/my%20bus%2Csocket,guid=abcd;unix:abstract=/tmp/dbus-abs%00test",
        )
        .unwrap();

        assert_eq!(
            parsed,
            vec![
                BusAddress::UnixPath(PathBuf::from("/tmp/my bus,socket")),
                BusAddress::UnixAbstract(b"/tmp/dbus-abs\0test".to_vec()),
            ]
        );
    }

    #[test]
    fn rejects_empty_malformed_escape_duplicate_keys_and_unsupported_only_transport() {
        assert!(matches!(parse_bus_addresses(""), Err(AddressError::Invalid(_))));
        assert!(matches!(parse_bus_addresses(";;;"), Err(AddressError::Invalid(_))));
        assert!(matches!(
            parse_bus_addresses("unix:path=/tmp/bad%2"),
            Err(AddressError::Invalid(_))
        ));
        assert!(matches!(
            parse_bus_addresses("unix:path=/tmp/bad%ZZ"),
            Err(AddressError::Invalid(_))
        ));
        assert!(matches!(
            parse_bus_addresses("unix:path=/tmp/a,path=/tmp/b"),
            Err(AddressError::Invalid(_))
        ));
        assert!(matches!(
            parse_bus_addresses("unix:path=/tmp/a,abstract=b"),
            Err(AddressError::Invalid(_))
        ));
        assert!(matches!(parse_bus_addresses("unix:guid=1234"), Err(AddressError::Invalid(_))));
        assert!(matches!(parse_bus_addresses("unix:path="), Err(AddressError::Invalid(_))));
        assert!(matches!(parse_bus_addresses("unix:notsupported"), Err(AddressError::Invalid(_))));
        assert_eq!(
            parse_bus_addresses("tcp:host=127.0.0.1,port=5555"),
            Err(AddressError::UnsupportedTransport("tcp".to_string()))
        );
    }

    #[test]
    fn connects_to_abstract_unix_socket() {
        let name = format!("tema-dbus-test-abs-{}", std::process::id()).into_bytes();
        let sock_addr = SocketAddr::from_abstract_name(&name).unwrap();
        let listener = UnixListener::bind_addr(&sock_addr).unwrap();

        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4];
            conn.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"ping");
            conn.write_all(b"pong").unwrap();
        });

        let mut client = connect_unix(&BusAddress::UnixAbstract(name)).unwrap();
        client.write_all(b"ping").unwrap();
        let mut reply = [0u8; 4];
        client.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"pong");

        server.join().unwrap();
    }
}
