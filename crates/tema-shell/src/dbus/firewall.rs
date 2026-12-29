use std::{
    collections::BTreeMap,
    os::fd::OwnedFd,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use tema_dbus::{
    blocking::BlockingClient,
    bus::{decode_string_array_reply, decode_string_reply},
    wire::{Message, Value, WireError},
    DbusError,
};

use super::{update_snapshot, DbusSnapshot};

const FIREWALL_CALL_TIMEOUT: Duration = Duration::from_secs(120);

pub const FIREWALLD_DEST: &str = "org.fedoraproject.FirewallD1";
pub const FIREWALLD_PATH: &str = "/org/fedoraproject/FirewallD1";
pub const FIREWALLD_IFACE: &str = "org.fedoraproject.FirewallD1";
pub const FIREWALLD_ZONE_IFACE: &str = "org.fedoraproject.FirewallD1.zone";
pub const FIREWALLD_CONFIG_PATH: &str = "/org/fedoraproject/FirewallD1/config";
pub const FIREWALLD_CONFIG_IFACE: &str = "org.fedoraproject.FirewallD1.config";
pub const FIREWALLD_CONFIG_ZONE_IFACE: &str = "org.fedoraproject.FirewallD1.config.zone";

/// Common curated services surfaced as quick allowlist toggles.
pub const COMMON_FIREWALL_SERVICES: &[(&str, &str)] = &[
    ("ssh", "SSH"),
    ("mdns", "mDNS"),
    ("kdeconnect", "KDE Connect"),
    ("samba", "Samba File Sharing"),
    ("http", "HTTP"),
    ("https", "HTTPS"),
    ("dhcpv6-client", "DHCPv6 Client"),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FirewallProtocol {
    #[default]
    Tcp,
    Udp,
}

impl FirewallProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirewallPort {
    pub port: String, // e.g. "8080" or "8000-8010"
    pub protocol: FirewallProtocol,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirewallZoneInfo {
    pub name: String,
    pub interfaces: Vec<String>,
    pub services: Vec<String>,
    pub ports: Vec<FirewallPort>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FirewallState {
    pub initialized: bool,
    pub available: bool,
    pub busy: bool,
    pub panic_mode: bool,
    pub default_zone: String,
    pub zones: Vec<FirewallZoneInfo>,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FirewallCommand {
    Refresh,
    SetPanicMode(bool),
    SetServiceAllowed { zone: String, service: String, allowed: bool },
    AddPort { zone: String, port: String, protocol: FirewallProtocol },
    RemovePort { zone: String, port: String, protocol: FirewallProtocol },
}

fn parse_port_u16(raw: &str) -> Result<u16, String> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err("Enter a port (1-65535) or range (start-end)".to_string());
    }
    let port = raw
        .parse::<u16>()
        .map_err(|_| "Port numbers must be between 1 and 65535".to_string())?;
    if port == 0 {
        return Err("Port numbers must be between 1 and 65535".to_string());
    }
    Ok(port)
}

/// Validates a single port (`1..=65535`) or inclusive range (`start-end`, `1 <= start < end <= 65535`).
pub fn validate_firewall_port(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Port cannot be empty".to_string());
    }
    if let Some((start_raw, end_raw)) = trimmed.split_once('-') {
        let start = parse_port_u16(start_raw)?;
        let end = parse_port_u16(end_raw)?;
        if start >= end {
            return Err("Port range start must be less than end".to_string());
        }
        return Ok(format!("{start}-{end}"));
    }
    let port = parse_port_u16(trimmed)?;
    Ok(port.to_string())
}

fn parse_ports_response(raw_ports: Vec<Vec<String>>) -> Vec<FirewallPort> {
    let mut ports = Vec::new();
    for entry in raw_ports {
        if entry.len() < 2 {
            continue;
        }
        let protocol = match entry[1].as_str() {
            "tcp" => FirewallProtocol::Tcp,
            "udp" => FirewallProtocol::Udp,
            _ => continue,
        };
        ports.push(FirewallPort { port: entry[0].clone(), protocol });
    }
    ports
}

fn is_ignorable_firewall_error(err: &DbusError) -> bool {
    if let DbusError::RemoteError { name, message } = err {
        if name.contains("ALREADY_ENABLED")
            || name.contains("NOT_ENABLED")
            || message.contains("ALREADY_ENABLED")
            || message.contains("NOT_ENABLED")
        {
            return true;
        }
    }
    let text = err.to_string();
    text.contains("ALREADY_ENABLED") || text.contains("NOT_ENABLED")
}

fn format_dbus_error(err: &DbusError) -> String {
    if let DbusError::RemoteError { message, .. } = err {
        let trimmed = message.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    err.to_string()
}

fn apply_unavailable(snapshot: &Arc<Mutex<DbusSnapshot>>, wakeup_write_fd: Option<&OwnedFd>) {
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        let prev = snap.firewall.clone();
        snap.firewall.initialized = true;
        snap.firewall.available = false;
        snap.firewall.busy = false;
        snap.firewall.panic_mode = false;
        snap.firewall.default_zone.clear();
        snap.firewall.zones.clear();
        snap.firewall.last_error = None;
        snap.firewall != prev
    });
}

fn apply_error(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    err_msg: String,
) {
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        snap.firewall.busy = false;
        snap.firewall.last_error = Some(err_msg);
        true
    });
}

fn apply_refresh_error(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    err_msg: String,
) {
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        snap.firewall.initialized = true;
        snap.firewall.available = true;
        snap.firewall.busy = false;
        snap.firewall.last_error = Some(err_msg);
        true
    });
}

fn firewalld_call(
    client: &mut BlockingClient,
    path: &str,
    iface: &str,
    method: &str,
    args: Vec<Value>,
    interactive: bool,
) -> Result<Message, DbusError> {
    let mut msg = Message::method_call(FIREWALLD_DEST, path, iface, method);
    if interactive {
        msg = msg.allow_interactive_auth();
    }
    for val in args {
        msg.add_value(val);
    }
    client.call(msg, &[], FIREWALL_CALL_TIMEOUT).map(|r| r.msg)
}

fn decode_bool_reply(msg: &Message) -> Result<bool, DbusError> {
    match msg.body() {
        [Value::Boolean(b)] => Ok(*b),
        _ => Err(DbusError::Wire(WireError::InvalidSignature(
            "expected single boolean reply (b)".to_string(),
        ))),
    }
}

fn decode_object_path_reply(msg: &Message) -> Result<String, DbusError> {
    match msg.body() {
        [Value::ObjectPath(path)] => Ok(path.clone()),
        _ => Err(DbusError::Wire(WireError::InvalidSignature(
            "expected single object path reply (o)".to_string(),
        ))),
    }
}

fn decode_string_array_value(val: &Value) -> Result<Vec<String>, DbusError> {
    let Value::Array { items, .. } = val else {
        return Err(DbusError::Wire(WireError::InvalidSignature(
            "expected string array (as)".to_string(),
        )));
    };
    items
        .iter()
        .map(|item| match item {
            Value::String(s) => Ok(s.clone()),
            _ => Err(DbusError::Wire(WireError::InvalidSignature(
                "expected String element in string array".to_string(),
            ))),
        })
        .collect()
}

fn decode_active_zones(msg: &Message) -> Result<BTreeMap<String, Vec<String>>, DbusError> {
    let [Value::Array { items, .. }] = msg.body() else {
        return Err(DbusError::Wire(WireError::InvalidSignature(
            "expected active zones dictionary (a{sa{sas}})".to_string(),
        )));
    };
    let mut zones = BTreeMap::new();
    for item in items {
        let Value::DictEntry(zone_key, props_val) = item else {
            return Err(DbusError::Wire(WireError::InvalidSignature(
                "expected DictEntry in a{sa{sas}}".to_string(),
            )));
        };
        let Value::String(zone_name) = zone_key.as_ref() else {
            return Err(DbusError::Wire(WireError::InvalidSignature(
                "expected String zone key in a{sa{sas}}".to_string(),
            )));
        };
        let Value::Array { items: prop_items, .. } = props_val.as_ref() else {
            return Err(DbusError::Wire(WireError::InvalidSignature(
                "expected zone properties dictionary (a{sas})".to_string(),
            )));
        };
        let mut interfaces = Vec::new();
        for prop_item in prop_items {
            let Value::DictEntry(prop_key, prop_vals) = prop_item else {
                return Err(DbusError::Wire(WireError::InvalidSignature(
                    "expected DictEntry in a{sas}".to_string(),
                )));
            };
            let Value::String(key) = prop_key.as_ref() else {
                return Err(DbusError::Wire(WireError::InvalidSignature(
                    "expected String key in a{sas}".to_string(),
                )));
            };
            if key == "interfaces" {
                interfaces = decode_string_array_value(prop_vals.as_ref())?;
            }
        }
        zones.insert(zone_name.clone(), interfaces);
    }
    Ok(zones)
}

fn decode_ports_reply(msg: &Message) -> Result<Vec<Vec<String>>, DbusError> {
    let [Value::Array { items, .. }] = msg.body() else {
        return Err(DbusError::Wire(WireError::InvalidSignature(
            "expected ports array (aas)".to_string(),
        )));
    };
    items.iter().map(decode_string_array_value).collect()
}

fn get_zone_config_path(client: &mut BlockingClient, zone: &str) -> Result<String, DbusError> {
    let reply = firewalld_call(
        client,
        FIREWALLD_CONFIG_PATH,
        FIREWALLD_CONFIG_IFACE,
        "getZoneByName",
        vec![Value::String(zone.to_string())],
        false,
    )?;
    decode_object_path_reply(&reply)
}

fn call_ignorable_method(
    client: &mut BlockingClient,
    path: &str,
    iface: &str,
    method: &str,
    args: Vec<Value>,
) -> Result<(), DbusError> {
    match firewalld_call(client, path, iface, method, args, true) {
        Ok(_) => Ok(()),
        Err(ref err) if is_ignorable_firewall_error(err) => Ok(()),
        Err(err) => Err(err),
    }
}

fn refresh_firewall(
    client: Option<&mut BlockingClient>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    preserved_error: Option<String>,
) {
    let Some(client) = client else {
        apply_unavailable(snapshot, wakeup_write_fd);
        return;
    };

    let default_zone = match firewalld_call(
        client,
        FIREWALLD_PATH,
        FIREWALLD_IFACE,
        "getDefaultZone",
        vec![],
        false,
    )
    .and_then(|msg| decode_string_reply(&msg).map_err(DbusError::Wire))
    {
        Ok(zone) => zone,
        Err(err) => {
            log::debug!("firewalld getDefaultZone failed (treating as unavailable): {err}");
            apply_unavailable(snapshot, wakeup_write_fd);
            return;
        }
    };

    let panic_mode = match firewalld_call(
        client,
        FIREWALLD_PATH,
        FIREWALLD_IFACE,
        "queryPanicMode",
        vec![],
        false,
    )
    .and_then(|msg| decode_bool_reply(&msg))
    {
        Ok(enabled) => enabled,
        Err(err) => {
            apply_refresh_error(
                snapshot,
                wakeup_write_fd,
                preserved_error.unwrap_or_else(|| format_dbus_error(&err)),
            );
            return;
        }
    };

    let mut zone_interfaces = match firewalld_call(
        client,
        FIREWALLD_PATH,
        FIREWALLD_ZONE_IFACE,
        "getActiveZones",
        vec![],
        false,
    )
    .and_then(|msg| decode_active_zones(&msg))
    {
        Ok(map) => map,
        Err(err) => {
            apply_refresh_error(
                snapshot,
                wakeup_write_fd,
                preserved_error.unwrap_or_else(|| format_dbus_error(&err)),
            );
            return;
        }
    };

    if !default_zone.is_empty() {
        zone_interfaces.entry(default_zone.clone()).or_default();
    }

    let mut ordered_names: Vec<String> = zone_interfaces.keys().cloned().collect();
    ordered_names.sort_by(|a, b| {
        let a_default = *a == default_zone;
        let b_default = *b == default_zone;
        b_default.cmp(&a_default).then_with(|| a.cmp(b))
    });

    let mut zones = Vec::with_capacity(ordered_names.len());
    for name in ordered_names {
        let interfaces = zone_interfaces.remove(&name).unwrap_or_default();
        let services = match firewalld_call(
            client,
            FIREWALLD_PATH,
            FIREWALLD_ZONE_IFACE,
            "getServices",
            vec![Value::String(name.clone())],
            false,
        )
        .and_then(|msg| decode_string_array_reply(&msg).map_err(DbusError::Wire))
        {
            Ok(list) => list,
            Err(err) => {
                apply_refresh_error(
                    snapshot,
                    wakeup_write_fd,
                    preserved_error.unwrap_or_else(|| format_dbus_error(&err)),
                );
                return;
            }
        };

        let raw_ports = match firewalld_call(
            client,
            FIREWALLD_PATH,
            FIREWALLD_ZONE_IFACE,
            "getPorts",
            vec![Value::String(name.clone())],
            false,
        )
        .and_then(|msg| decode_ports_reply(&msg))
        {
            Ok(list) => list,
            Err(err) => {
                apply_refresh_error(
                    snapshot,
                    wakeup_write_fd,
                    preserved_error.unwrap_or_else(|| format_dbus_error(&err)),
                );
                return;
            }
        };

        zones.push(FirewallZoneInfo {
            name,
            interfaces,
            services,
            ports: parse_ports_response(raw_ports),
        });
    }

    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        snap.firewall = FirewallState {
            initialized: true,
            available: true,
            busy: false,
            panic_mode,
            default_zone,
            zones,
            last_error: preserved_error,
        };
        true
    });
}

fn run_mutation(client: &mut BlockingClient, cmd: FirewallCommand) -> Result<(), String> {
    match cmd {
        FirewallCommand::Refresh => Ok(()),
        FirewallCommand::SetPanicMode(enable) => {
            let method = if enable { "enablePanicMode" } else { "disablePanicMode" };
            call_ignorable_method(client, FIREWALLD_PATH, FIREWALLD_IFACE, method, vec![])
                .map_err(|err| format_dbus_error(&err))
        }
        FirewallCommand::SetServiceAllowed { zone, service, allowed } => {
            if allowed {
                call_ignorable_method(
                    client,
                    FIREWALLD_PATH,
                    FIREWALLD_ZONE_IFACE,
                    "addService",
                    vec![
                        Value::String(zone.clone()),
                        Value::String(service.clone()),
                        Value::Int32(0),
                    ],
                )
                .map_err(|err| format_dbus_error(&err))?;
            } else {
                call_ignorable_method(
                    client,
                    FIREWALLD_PATH,
                    FIREWALLD_ZONE_IFACE,
                    "removeService",
                    vec![Value::String(zone.clone()), Value::String(service.clone())],
                )
                .map_err(|err| format_dbus_error(&err))?;
            }

            let zone_path =
                get_zone_config_path(client, &zone).map_err(|err| format_dbus_error(&err))?;
            let config_method = if allowed { "addService" } else { "removeService" };
            call_ignorable_method(
                client,
                &zone_path,
                FIREWALLD_CONFIG_ZONE_IFACE,
                config_method,
                vec![Value::String(service)],
            )
            .map_err(|err| format_dbus_error(&err))
        }
        FirewallCommand::AddPort { zone, port, protocol } => {
            let valid_port = validate_firewall_port(&port)?;
            let proto = protocol.as_str();
            call_ignorable_method(
                client,
                FIREWALLD_PATH,
                FIREWALLD_ZONE_IFACE,
                "addPort",
                vec![
                    Value::String(zone.clone()),
                    Value::String(valid_port.clone()),
                    Value::String(proto.to_string()),
                    Value::Int32(0),
                ],
            )
            .map_err(|err| format_dbus_error(&err))?;

            let zone_path =
                get_zone_config_path(client, &zone).map_err(|err| format_dbus_error(&err))?;
            call_ignorable_method(
                client,
                &zone_path,
                FIREWALLD_CONFIG_ZONE_IFACE,
                "addPort",
                vec![Value::String(valid_port), Value::String(proto.to_string())],
            )
            .map_err(|err| format_dbus_error(&err))
        }
        FirewallCommand::RemovePort { zone, port, protocol } => {
            let valid_port = validate_firewall_port(&port)?;
            let proto = protocol.as_str();
            call_ignorable_method(
                client,
                FIREWALLD_PATH,
                FIREWALLD_ZONE_IFACE,
                "removePort",
                vec![
                    Value::String(zone.clone()),
                    Value::String(valid_port.clone()),
                    Value::String(proto.to_string()),
                ],
            )
            .map_err(|err| format_dbus_error(&err))?;

            let zone_path =
                get_zone_config_path(client, &zone).map_err(|err| format_dbus_error(&err))?;
            call_ignorable_method(
                client,
                &zone_path,
                FIREWALLD_CONFIG_ZONE_IFACE,
                "removePort",
                vec![Value::String(valid_port), Value::String(proto.to_string())],
            )
            .map_err(|err| format_dbus_error(&err))
        }
    }
}

/// Spawns a detached worker thread (`"tema-firewall-op"`) to execute a `firewalld` command
/// without blocking the D-Bus runtime loop or `DbusRuntime::drop()`.
pub(super) fn spawn_firewall_command(
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
    cmd: FirewallCommand,
) {
    let mut should_spawn = false;
    update_snapshot(&snapshot, wakeup_write_fd.as_deref(), |snap| {
        if snap.firewall.busy {
            false
        } else {
            snap.firewall.busy = true;
            snap.firewall.last_error = None;
            should_spawn = true;
            true
        }
    });
    if !should_spawn {
        log::debug!("ignoring firewall command while another operation is in progress");
        return;
    }

    let snap_bg = Arc::clone(&snapshot);
    let wakeup_bg = wakeup_write_fd.clone();
    if let Err(err) = thread::Builder::new()
        .name("tema-firewall-op".to_string())
        .spawn(move || {
            let mut client = BlockingClient::connect_system(FIREWALL_CALL_TIMEOUT).ok();
            execute_firewall_command(client.as_mut(), &snap_bg, wakeup_bg.as_deref(), cmd);
        })
    {
        log::warn!("failed to spawn tema-firewall-op thread: {err}");
        apply_error(
            &snapshot,
            wakeup_write_fd.as_deref(),
            format!("Failed to start firewall worker: {err}"),
        );
    }
}

fn execute_firewall_command(
    client: Option<&mut BlockingClient>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: FirewallCommand,
) {
    match cmd {
        FirewallCommand::Refresh => {
            refresh_firewall(client, snapshot, wakeup_write_fd, None);
        }
        mutation => {
            let Some(system_client) = client else {
                apply_error(snapshot, wakeup_write_fd, "System D-Bus unavailable".to_string());
                return;
            };
            match run_mutation(system_client, mutation) {
                Ok(()) => refresh_firewall(Some(system_client), snapshot, wakeup_write_fd, None),
                Err(err_msg) => {
                    log::warn!("firewalld operation failed: {err_msg}");
                    refresh_firewall(Some(system_client), snapshot, wakeup_write_fd, Some(err_msg));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::dbus::create_wakeup_pipe,
        std::{
            collections::VecDeque,
            io::{Read, Write},
            os::{fd::AsRawFd, unix::net::UnixStream},
        },
        tema_dbus::{
            handshake::HandshakeResult,
            wire::{MessageType, FLAG_ALLOW_INTERACTIVE_AUTHORIZATION},
        },
    };

    fn drain_fd(read_fd: &OwnedFd) -> usize {
        let mut buf = [0u8; 64];
        let mut total = 0;
        loop {
            let rc = unsafe { libc::read(read_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if rc > 0 {
                total += rc as usize;
            } else {
                break;
            }
        }
        total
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
    fn validate_firewall_port_accepts_single_and_range_and_rejects_invalid() {
        assert_eq!(validate_firewall_port("8080"), Ok("8080".to_string()));
        assert_eq!(validate_firewall_port("  1 "), Ok("1".to_string()));
        assert_eq!(validate_firewall_port("65535"), Ok("65535".to_string()));
        assert_eq!(validate_firewall_port("0080"), Ok("80".to_string()));
        assert_eq!(validate_firewall_port("8000-8010"), Ok("8000-8010".to_string()));
        assert_eq!(validate_firewall_port(" 1-65535 "), Ok("1-65535".to_string()));

        assert!(validate_firewall_port("").is_err());
        assert!(validate_firewall_port("   ").is_err());
        assert!(validate_firewall_port("0").is_err());
        assert!(validate_firewall_port("65536").is_err());
        assert!(validate_firewall_port("-80").is_err());
        assert!(validate_firewall_port("+80").is_err());
        assert!(validate_firewall_port("8000-8000").is_err());
        assert!(validate_firewall_port("8010-8000").is_err());
        assert!(validate_firewall_port("0-100").is_err());
        assert!(validate_firewall_port("100-65536").is_err());
        assert!(validate_firewall_port("8000-8010-8020").is_err());
        assert!(validate_firewall_port("8000-").is_err());
        assert!(validate_firewall_port("abc").is_err());
    }

    #[test]
    fn refresh_without_system_conn_marks_unavailable() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        {
            let mut snap = snapshot.lock().unwrap();
            snap.firewall.busy = true;
            snap.firewall.available = true;
            snap.firewall.panic_mode = true;
            snap.firewall.default_zone = "public".to_string();
            snap.firewall.last_error = Some("stale error".to_string());
        }
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();

        execute_firewall_command(None, &snapshot, Some(&write_fd), FirewallCommand::Refresh);

        let snap = snapshot.lock().unwrap();
        assert!(snap.firewall.initialized);
        assert!(!snap.firewall.available);
        assert!(!snap.firewall.busy);
        assert!(!snap.firewall.panic_mode);
        assert!(snap.firewall.default_zone.is_empty());
        assert!(snap.firewall.zones.is_empty());
        assert_eq!(snap.firewall.last_error, None);
        assert!(drain_fd(&read_fd) > 0);
    }

    #[test]
    fn mutation_without_system_conn_records_error_and_skips_refresh() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        {
            let mut snap = snapshot.lock().unwrap();
            snap.firewall.initialized = true;
            snap.firewall.available = true;
            snap.firewall.busy = true;
            snap.firewall.default_zone = "public".to_string();
        }
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();

        execute_firewall_command(
            None,
            &snapshot,
            Some(&write_fd),
            FirewallCommand::SetPanicMode(true),
        );

        let snap = snapshot.lock().unwrap();
        assert!(snap.firewall.initialized);
        assert!(snap.firewall.available);
        assert!(!snap.firewall.busy);
        assert_eq!(snap.firewall.default_zone, "public");
        assert_eq!(snap.firewall.last_error.as_deref(), Some("System D-Bus unavailable"));
        assert!(drain_fd(&read_fd) > 0);
    }

    #[test]
    fn parse_ports_response_skips_non_tcp_udp_and_malformed() {
        let parsed = parse_ports_response(vec![
            vec!["8080".to_string(), "tcp".to_string()],
            vec!["5353".to_string(), "udp".to_string()],
            vec!["1234".to_string(), "sctp".to_string()],
            vec!["only-port".to_string()],
            vec![],
        ]);
        assert_eq!(
            parsed,
            vec![
                FirewallPort { port: "8080".to_string(), protocol: FirewallProtocol::Tcp },
                FirewallPort { port: "5353".to_string(), protocol: FirewallProtocol::Udp },
            ]
        );
    }

    #[test]
    fn ignorable_firewall_errors_recognize_already_and_not_enabled() {
        let already = DbusError::RemoteError {
            name: "org.fedoraproject.FirewallD1.Exception".to_string(),
            message: "ALREADY_ENABLED: 'ssh' already in 'public'".to_string(),
        };
        let not_enabled = DbusError::RemoteError {
            name: "org.fedoraproject.FirewallD1.Exception".to_string(),
            message: "NOT_ENABLED: '8080/tcp' not in 'public'".to_string(),
        };
        let denied = DbusError::RemoteError {
            name: "org.fedoraproject.FirewallD1.Exception".to_string(),
            message: "ACCESS_DENIED: Polkit authorization failed".to_string(),
        };

        assert!(is_ignorable_firewall_error(&already));
        assert!(is_ignorable_firewall_error(&not_enabled));
        assert!(!is_ignorable_firewall_error(&denied));
    }

    #[test]
    fn call_ignorable_method_sets_allow_interactive_auth_and_handles_unit_and_string_replies() {
        let (client_stream, mut server) = UnixStream::pair().unwrap();
        let mut client = BlockingClient::from_handshake(HandshakeResult {
            stream: client_stream,
            unique_name: ":1.99".to_string(),
            unix_fds_supported: false,
            buffered_bytes: Vec::new(),
            buffered_fds: VecDeque::new(),
        });

        let server_thread = thread::spawn(move || {
            let mut seen_methods = Vec::new();
            for idx in 0..4 {
                let req = read_frame(&mut server);
                assert_eq!(req.kind, MessageType::MethodCall);
                assert_ne!(
                    req.flags & FLAG_ALLOW_INTERACTIVE_AUTHORIZATION,
                    0,
                    "FLAG_ALLOW_INTERACTIVE_AUTHORIZATION must be set on mutating firewalld calls",
                );
                assert_ne!(
                    req.interface(),
                    Some("org.freedesktop.DBus.Properties"),
                    "must not query Properties.GetAll",
                );
                seen_methods.push(req.member().expect("member name").to_string());

                let reply = match idx {
                    0 => Message::method_return(req.serial(), Some(":1.99".into())),
                    1 => Message::method_return(req.serial(), Some(":1.99".into())).arg("public"),
                    2 => Message::error(
                        req.serial(),
                        "org.fedoraproject.FirewallD1.Exception",
                        Some(":1.99".into()),
                    )
                    .arg("ALREADY_ENABLED: 'ssh' already in 'public'"),
                    3 => Message::error(
                        req.serial(),
                        "org.fedoraproject.FirewallD1.Exception",
                        Some(":1.99".into()),
                    )
                    .arg("ACCESS_DENIED: Polkit authorization failed"),
                    _ => unreachable!(),
                };
                server.write_all(&reply.encode().unwrap()).unwrap();
            }
            assert_eq!(
                seen_methods,
                vec!["enablePanicMode", "addService", "addService", "disablePanicMode"]
            );
        });

        call_ignorable_method(
            &mut client,
            FIREWALLD_PATH,
            FIREWALLD_IFACE,
            "enablePanicMode",
            vec![],
        )
        .expect("unit reply succeeds");
        call_ignorable_method(
            &mut client,
            FIREWALLD_PATH,
            FIREWALLD_ZONE_IFACE,
            "addService",
            vec![Value::from("public"), Value::from("ssh"), Value::Int32(0)],
        )
        .expect("string reply succeeds");
        call_ignorable_method(
            &mut client,
            FIREWALLD_PATH,
            FIREWALLD_ZONE_IFACE,
            "addService",
            vec![Value::from("public"), Value::from("ssh"), Value::Int32(0)],
        )
        .expect("ALREADY_ENABLED is ignored");
        let denied = call_ignorable_method(
            &mut client,
            FIREWALLD_PATH,
            FIREWALLD_IFACE,
            "disablePanicMode",
            vec![],
        );
        assert!(denied.is_err());

        server_thread.join().unwrap();
    }

    #[test]
    fn apply_refresh_error_keeps_firewall_available_and_visible() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        {
            let mut snap = snapshot.lock().unwrap();
            snap.firewall.busy = true;
        }
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();

        apply_refresh_error(&snapshot, Some(&write_fd), "queryPanicMode failed".to_string());

        let snap = snapshot.lock().unwrap();
        assert!(snap.firewall.initialized);
        assert!(snap.firewall.available);
        assert!(!snap.firewall.busy);
        assert_eq!(snap.firewall.last_error.as_deref(), Some("queryPanicMode failed"));
        assert!(drain_fd(&read_fd) > 0);
    }
}
