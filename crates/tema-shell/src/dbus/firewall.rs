use std::{
    collections::{BTreeMap, HashMap},
    os::fd::OwnedFd,
    sync::{Arc, Mutex},
    thread,
};

use zbus::OwnedObjectPath;

use super::{update_snapshot, DbusSnapshot};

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

fn is_ignorable_firewall_error(err: &zbus::Error) -> bool {
    if let zbus::Error::MethodError(name, detail, _) = err {
        if name.as_str().contains("ALREADY_ENABLED") || name.as_str().contains("NOT_ENABLED") {
            return true;
        }
        if let Some(msg) = detail.as_deref() {
            if msg.contains("ALREADY_ENABLED") || msg.contains("NOT_ENABLED") {
                return true;
            }
        }
    }
    let text = err.to_string();
    text.contains("ALREADY_ENABLED") || text.contains("NOT_ENABLED")
}

fn format_dbus_error(err: &zbus::Error) -> String {
    if let zbus::Error::MethodError(_, Some(detail), _) = err {
        let trimmed = detail.trim();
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

async fn get_zone_config_path(
    conn: &zbus::Connection,
    zone: &str,
) -> Result<OwnedObjectPath, zbus::Error> {
    let reply = conn
        .call_method(
            Some(FIREWALLD_DEST),
            FIREWALLD_CONFIG_PATH,
            Some(FIREWALLD_CONFIG_IFACE),
            "getZoneByName",
            &(zone,),
        )
        .await?;
    reply.body().deserialize::<OwnedObjectPath>()
}

async fn call_ignorable_method<
    B: serde::ser::Serialize + zbus::zvariant::DynamicType,
    R: for<'d> zbus::zvariant::DynamicDeserialize<'d>,
>(
    conn: &zbus::Connection,
    path: &str,
    iface: &str,
    method: &str,
    body: &B,
) -> Result<(), zbus::Error> {
    let proxy: zbus::Proxy<'_> = zbus::proxy::Builder::new(conn)
        .destination(FIREWALLD_DEST)
        .path(path)
        .interface(iface)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await?;
    match proxy
        .call_with_flags::<_, _, R>(method, zbus::proxy::MethodFlags::ALLOW_INTERACTIVE_AUTH, body)
        .await
    {
        Ok(_) => Ok(()),
        Err(err) if is_ignorable_firewall_error(&err) => Ok(()),
        Err(err) => Err(err),
    }
}

async fn refresh_firewall(
    conn: Option<&zbus::Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    preserved_error: Option<String>,
) {
    let Some(conn) = conn else {
        apply_unavailable(snapshot, wakeup_write_fd);
        return;
    };

    let default_zone = match conn
        .call_method(
            Some(FIREWALLD_DEST),
            FIREWALLD_PATH,
            Some(FIREWALLD_IFACE),
            "getDefaultZone",
            &(),
        )
        .await
    {
        Ok(reply) => match reply.body().deserialize::<String>() {
            Ok(zone) => zone,
            Err(err) => {
                log::debug!("firewalld getDefaultZone deserialize failed: {err}");
                apply_unavailable(snapshot, wakeup_write_fd);
                return;
            }
        },
        Err(err) => {
            log::debug!("firewalld getDefaultZone failed (treating as unavailable): {err}");
            apply_unavailable(snapshot, wakeup_write_fd);
            return;
        }
    };

    let panic_mode = match conn
        .call_method(
            Some(FIREWALLD_DEST),
            FIREWALLD_PATH,
            Some(FIREWALLD_IFACE),
            "queryPanicMode",
            &(),
        )
        .await
    {
        Ok(reply) => match reply.body().deserialize::<bool>() {
            Ok(enabled) => enabled,
            Err(err) => {
                apply_refresh_error(
                    snapshot,
                    wakeup_write_fd,
                    preserved_error.unwrap_or_else(|| format_dbus_error(&err)),
                );
                return;
            }
        },
        Err(err) => {
            apply_refresh_error(
                snapshot,
                wakeup_write_fd,
                preserved_error.unwrap_or_else(|| format_dbus_error(&err)),
            );
            return;
        }
    };

    let active_zones = match conn
        .call_method(
            Some(FIREWALLD_DEST),
            FIREWALLD_PATH,
            Some(FIREWALLD_ZONE_IFACE),
            "getActiveZones",
            &(),
        )
        .await
    {
        Ok(reply) => match reply
            .body()
            .deserialize::<HashMap<String, HashMap<String, Vec<String>>>>()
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
        },
        Err(err) => {
            apply_refresh_error(
                snapshot,
                wakeup_write_fd,
                preserved_error.unwrap_or_else(|| format_dbus_error(&err)),
            );
            return;
        }
    };

    let mut zone_interfaces: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (zone_name, props) in active_zones {
        let interfaces = props.get("interfaces").cloned().unwrap_or_default();
        zone_interfaces.insert(zone_name, interfaces);
    }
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
        let services = match conn
            .call_method(
                Some(FIREWALLD_DEST),
                FIREWALLD_PATH,
                Some(FIREWALLD_ZONE_IFACE),
                "getServices",
                &(name.as_str(),),
            )
            .await
        {
            Ok(reply) => match reply.body().deserialize::<Vec<String>>() {
                Ok(list) => list,
                Err(err) => {
                    apply_refresh_error(
                        snapshot,
                        wakeup_write_fd,
                        preserved_error.unwrap_or_else(|| format_dbus_error(&err)),
                    );
                    return;
                }
            },
            Err(err) => {
                apply_refresh_error(
                    snapshot,
                    wakeup_write_fd,
                    preserved_error.unwrap_or_else(|| format_dbus_error(&err)),
                );
                return;
            }
        };

        let raw_ports = match conn
            .call_method(
                Some(FIREWALLD_DEST),
                FIREWALLD_PATH,
                Some(FIREWALLD_ZONE_IFACE),
                "getPorts",
                &(name.as_str(),),
            )
            .await
        {
            Ok(reply) => match reply.body().deserialize::<Vec<Vec<String>>>() {
                Ok(list) => list,
                Err(err) => {
                    apply_refresh_error(
                        snapshot,
                        wakeup_write_fd,
                        preserved_error.unwrap_or_else(|| format_dbus_error(&err)),
                    );
                    return;
                }
            },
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

async fn run_mutation(conn: &zbus::Connection, cmd: FirewallCommand) -> Result<(), String> {
    match cmd {
        FirewallCommand::Refresh => Ok(()),
        FirewallCommand::SetPanicMode(enable) => {
            let method = if enable { "enablePanicMode" } else { "disablePanicMode" };
            call_ignorable_method::<_, ()>(conn, FIREWALLD_PATH, FIREWALLD_IFACE, method, &())
                .await
                .map_err(|err| format_dbus_error(&err))
        }
        FirewallCommand::SetServiceAllowed { zone, service, allowed } => {
            if allowed {
                call_ignorable_method::<_, String>(
                    conn,
                    FIREWALLD_PATH,
                    FIREWALLD_ZONE_IFACE,
                    "addService",
                    &(zone.as_str(), service.as_str(), 0i32),
                )
                .await
                .map_err(|err| format_dbus_error(&err))?;
            } else {
                call_ignorable_method::<_, String>(
                    conn,
                    FIREWALLD_PATH,
                    FIREWALLD_ZONE_IFACE,
                    "removeService",
                    &(zone.as_str(), service.as_str()),
                )
                .await
                .map_err(|err| format_dbus_error(&err))?;
            }

            let zone_path = get_zone_config_path(conn, &zone)
                .await
                .map_err(|err| format_dbus_error(&err))?;
            let config_method = if allowed { "addService" } else { "removeService" };
            call_ignorable_method::<_, ()>(
                conn,
                zone_path.as_str(),
                FIREWALLD_CONFIG_ZONE_IFACE,
                config_method,
                &(service.as_str(),),
            )
            .await
            .map_err(|err| format_dbus_error(&err))
        }
        FirewallCommand::AddPort { zone, port, protocol } => {
            let valid_port = validate_firewall_port(&port)?;
            let proto = protocol.as_str();
            call_ignorable_method::<_, String>(
                conn,
                FIREWALLD_PATH,
                FIREWALLD_ZONE_IFACE,
                "addPort",
                &(zone.as_str(), valid_port.as_str(), proto, 0i32),
            )
            .await
            .map_err(|err| format_dbus_error(&err))?;

            let zone_path = get_zone_config_path(conn, &zone)
                .await
                .map_err(|err| format_dbus_error(&err))?;
            call_ignorable_method::<_, ()>(
                conn,
                zone_path.as_str(),
                FIREWALLD_CONFIG_ZONE_IFACE,
                "addPort",
                &(valid_port.as_str(), proto),
            )
            .await
            .map_err(|err| format_dbus_error(&err))
        }
        FirewallCommand::RemovePort { zone, port, protocol } => {
            let valid_port = validate_firewall_port(&port)?;
            let proto = protocol.as_str();
            call_ignorable_method::<_, String>(
                conn,
                FIREWALLD_PATH,
                FIREWALLD_ZONE_IFACE,
                "removePort",
                &(zone.as_str(), valid_port.as_str(), proto),
            )
            .await
            .map_err(|err| format_dbus_error(&err))?;

            let zone_path = get_zone_config_path(conn, &zone)
                .await
                .map_err(|err| format_dbus_error(&err))?;
            call_ignorable_method::<_, ()>(
                conn,
                zone_path.as_str(),
                FIREWALLD_CONFIG_ZONE_IFACE,
                "removePort",
                &(valid_port.as_str(), proto),
            )
            .await
            .map_err(|err| format_dbus_error(&err))
        }
    }
}

/// Spawns a detached worker thread (`"tema-firewall-op"`) to execute a `firewalld` command
/// without blocking the D-Bus runtime loop or `DbusRuntime::drop()`.
pub(super) fn spawn_firewall_command(
    conn: Option<zbus::Connection>,
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_fd: Option<Arc<OwnedFd>>,
    cmd: FirewallCommand,
) {
    let mut should_spawn = false;
    update_snapshot(&snapshot, wakeup_fd.as_deref(), |snap| {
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
    let wakeup_bg = wakeup_fd.clone();
    if let Err(err) = thread::Builder::new()
        .name("tema-firewall-op".to_string())
        .spawn(move || {
            zbus::block_on(execute_firewall_command(conn, &snap_bg, wakeup_bg.as_deref(), cmd));
        })
    {
        log::warn!("failed to spawn tema-firewall-op thread: {err}");
        apply_error(
            &snapshot,
            wakeup_fd.as_deref(),
            format!("Failed to start firewall worker: {err}"),
        );
    }
}

pub(super) async fn execute_firewall_command(
    conn: Option<zbus::Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_fd: Option<&OwnedFd>,
    cmd: FirewallCommand,
) {
    match cmd {
        FirewallCommand::Refresh => {
            refresh_firewall(conn.as_ref(), snapshot, wakeup_fd, None).await;
        }
        mutation => {
            let Some(system_conn) = conn.as_ref() else {
                apply_error(snapshot, wakeup_fd, "System D-Bus unavailable".to_string());
                return;
            };
            match run_mutation(system_conn, mutation).await {
                Ok(()) => refresh_firewall(Some(system_conn), snapshot, wakeup_fd, None).await,
                Err(err_msg) => {
                    log::warn!("firewalld operation failed: {err_msg}");
                    refresh_firewall(Some(system_conn), snapshot, wakeup_fd, Some(err_msg)).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*, crate::dbus::create_wakeup_pipe, std::os::fd::AsRawFd,
        zbus::names::OwnedErrorName,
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

        zbus::block_on(execute_firewall_command(
            None,
            &snapshot,
            Some(&write_fd),
            FirewallCommand::Refresh,
        ));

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

        zbus::block_on(execute_firewall_command(
            None,
            &snapshot,
            Some(&write_fd),
            FirewallCommand::SetPanicMode(true),
        ));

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
        let dummy_msg = zbus::Message::method_call(FIREWALLD_PATH, "addService")
            .build(&())
            .expect("valid dummy message");
        let name = OwnedErrorName::try_from("org.fedoraproject.FirewallD1.Exception").unwrap();
        let already = zbus::Error::MethodError(
            name.clone(),
            Some("ALREADY_ENABLED: 'ssh' already in 'public'".to_string()),
            dummy_msg.clone(),
        );
        let not_enabled = zbus::Error::MethodError(
            name.clone(),
            Some("NOT_ENABLED: '8080/tcp' not in 'public'".to_string()),
            dummy_msg.clone(),
        );
        let denied = zbus::Error::MethodError(
            name,
            Some("ACCESS_DENIED: Polkit authorization failed".to_string()),
            dummy_msg,
        );

        assert!(is_ignorable_firewall_error(&already));
        assert!(is_ignorable_firewall_error(&not_enabled));
        assert!(!is_ignorable_firewall_error(&denied));
    }

    #[test]
    fn call_ignorable_method_sets_allow_interactive_auth_and_handles_unit_and_string_replies() {
        use {
            std::{collections::VecDeque, io, os::fd::BorrowedFd},
            zbus::connection::socket::{ReadHalf, Socket, Split, WriteHalf},
        };

        #[derive(Debug)]
        struct MockReadHalf {
            rx: async_channel::Receiver<Vec<u8>>,
            pending: VecDeque<u8>,
        }

        #[zbus::export::async_trait::async_trait]
        impl ReadHalf for MockReadHalf {
            async fn recvmsg(&mut self, buf: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
                if self.pending.is_empty() {
                    let bytes = self
                        .rx
                        .recv()
                        .await
                        .map_err(|_| io::Error::new(io::ErrorKind::UnexpectedEof, "closed"))?;
                    self.pending.extend(bytes);
                }
                let n = buf.len().min(self.pending.len());
                for slot in &mut buf[..n] {
                    *slot = self.pending.pop_front().unwrap();
                }
                Ok((n, Vec::new()))
            }
        }

        #[derive(Debug)]
        struct MockWriteHalf {
            tx: async_channel::Sender<zbus::Message>,
        }

        #[zbus::export::async_trait::async_trait]
        impl WriteHalf for MockWriteHalf {
            async fn send_message(&mut self, msg: &zbus::Message) -> zbus::Result<()> {
                self.tx.send(msg.clone()).await.map_err(|e| {
                    zbus::Error::InputOutput(io::Error::new(io::ErrorKind::BrokenPipe, e).into())
                })
            }

            async fn sendmsg(
                &mut self,
                _buffer: &[u8],
                _fds: &[BorrowedFd<'_>],
            ) -> io::Result<usize> {
                unreachable!("send_message is overridden")
            }

            async fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }

            async fn close(&mut self) -> io::Result<()> {
                self.tx.close();
                Ok(())
            }
        }

        struct MockSocket {
            read: MockReadHalf,
            write: MockWriteHalf,
        }

        impl Socket for MockSocket {
            type ReadHalf = MockReadHalf;
            type WriteHalf = MockWriteHalf;

            fn split(self) -> Split<Self::ReadHalf, Self::WriteHalf> {
                Split::new(self.read, self.write)
            }
        }

        zbus::block_on(async {
            let (client_out_tx, server_in_rx) = async_channel::unbounded::<zbus::Message>();
            let (server_out_tx, client_in_rx) = async_channel::unbounded::<Vec<u8>>();
            let socket = MockSocket {
                read: MockReadHalf { rx: client_in_rx, pending: VecDeque::new() },
                write: MockWriteHalf { tx: client_out_tx },
            };
            let guid = zbus::Guid::from_static_str("0123456789abcdef0123456789abcdef").unwrap();

            let client = zbus::connection::Builder::authenticated_socket(socket, guid)
                .build()
                .await
                .expect("client build");

            let client_fut = async {
                call_ignorable_method::<_, ()>(
                    &client,
                    FIREWALLD_PATH,
                    FIREWALLD_IFACE,
                    "enablePanicMode",
                    &(),
                )
                .await?;
                call_ignorable_method::<_, String>(
                    &client,
                    FIREWALLD_PATH,
                    FIREWALLD_ZONE_IFACE,
                    "addService",
                    &("public", "ssh", 0i32),
                )
                .await?;
                call_ignorable_method::<_, String>(
                    &client,
                    FIREWALLD_PATH,
                    FIREWALLD_ZONE_IFACE,
                    "addService",
                    &("public", "ssh", 0i32),
                )
                .await?;
                let denied = call_ignorable_method::<_, ()>(
                    &client,
                    FIREWALLD_PATH,
                    FIREWALLD_IFACE,
                    "disablePanicMode",
                    &(),
                )
                .await;
                assert!(denied.is_err());
                Ok::<(), zbus::Error>(())
            };

            let server_fut = async {
                let mut seen_methods = Vec::new();
                for idx in 0..4 {
                    let msg = server_in_rx.recv().await.expect("incoming dbus call");
                    let header = msg.header();
                    assert_eq!(header.message_type(), zbus::message::Type::MethodCall);
                    assert!(
                        header
                            .primary()
                            .flags()
                            .contains(zbus::message::Flags::ALLOW_INTERACTIVE_AUTH),
                        "ALLOW_INTERACTIVE_AUTH must be set on mutating firewalld calls",
                    );
                    assert_ne!(
                        header.interface().map(|i| i.as_str()),
                        Some("org.freedesktop.DBus.Properties"),
                        "proxy must not query Properties.GetAll",
                    );
                    let member = header.member().expect("member name").as_str().to_string();
                    seen_methods.push(member);

                    let reply = match idx {
                        0 => zbus::Message::method_return(&header).build(&())?,
                        1 => zbus::Message::method_return(&header).build(&"public")?,
                        2 => {
                            zbus::Message::error(&header, "org.fedoraproject.FirewallD1.Exception")
                                .build(&"ALREADY_ENABLED: 'ssh' already in 'public'")?
                        }
                        3 => {
                            zbus::Message::error(&header, "org.fedoraproject.FirewallD1.Exception")
                                .build(&"ACCESS_DENIED: Polkit authorization failed")?
                        }
                        _ => unreachable!(),
                    };
                    server_out_tx
                        .send(reply.data().to_vec())
                        .await
                        .expect("send reply");
                }
                assert_eq!(
                    seen_methods,
                    vec!["enablePanicMode", "addService", "addService", "disablePanicMode"]
                );
                Ok::<(), zbus::Error>(())
            };

            futures_lite::future::try_zip(client_fut, server_fut)
                .await
                .expect("client and server firewall calls");
        });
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
