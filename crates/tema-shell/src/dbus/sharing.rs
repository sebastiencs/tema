use std::{
    os::fd::OwnedFd,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use tema_dbus::{
    blocking::BlockingClient,
    bus::decode_string_reply,
    wire::{Message, Value, WireError},
    DbusError,
};

use super::{notify_wakeup, update_snapshot, SharedDbusSnapshot};

pub const SYSTEMD1_DEST: &str = "org.freedesktop.systemd1";
pub const SYSTEMD1_PATH: &str = "/org/freedesktop/systemd1";
pub const SYSTEMD1_MANAGER_IFACE: &str = "org.freedesktop.systemd1.Manager";
pub const SYSTEMD1_UNIT_IFACE: &str = "org.freedesktop.systemd1.Unit";

const SHARING_SYSTEM_TIMEOUT: Duration = Duration::from_secs(120);
const SHARING_SESSION_TIMEOUT: Duration = Duration::from_secs(5);
const SYSTEMD_SYSTEM_RUNTIME_DIR: &str = "/run/systemd/system";
const SAMBA_CONF_PATH: &str = "/etc/samba/smb.conf";
const SHARING_SETTLE_POLL_INTERVAL: Duration = Duration::from_millis(200);
const SHARING_SETTLE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SharingCategory {
    Screen,
    File,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SharingUnitScope {
    User,
    System,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharingServiceEntry {
    pub id: String,
    pub display_name: String,
    pub description: String,
    pub category: SharingCategory,
    pub scope: SharingUnitScope,
    pub unit_name: String,
    pub active: bool,
    pub active_state: String,
    pub endpoint: Option<String>,
    pub share_paths: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SharingState {
    pub initialized: bool,
    pub busy: bool,
    pub systemd_available: bool,
    pub services: Vec<SharingServiceEntry>,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SharingCommand {
    Refresh,
    SetServiceActive { scope: SharingUnitScope, unit_name: String, active: bool },
}

struct SharingServiceDescriptor {
    id: &'static str,
    display_name: &'static str,
    description: &'static str,
    category: SharingCategory,
    scopes: &'static [SharingUnitScope],
    units: &'static [&'static str],
    default_port: u16,
    scheme: &'static str,
}

const KNOWN_SHARING_SERVICES: &[SharingServiceDescriptor] = &[
    SharingServiceDescriptor {
        id: "wayvnc",
        display_name: "WayVNC",
        description: "VNC server via wlroots screencopy",
        category: SharingCategory::Screen,
        scopes: &[SharingUnitScope::User],
        units: &["wayvnc.service"],
        default_port: 5900,
        scheme: "vnc",
    },
    SharingServiceDescriptor {
        id: "sunshine",
        display_name: "Sunshine",
        description: "Low-latency Moonlight game & desktop streaming",
        category: SharingCategory::Screen,
        scopes: &[SharingUnitScope::User],
        units: &["sunshine.service"],
        default_port: 47990,
        scheme: "https",
    },
    SharingServiceDescriptor {
        id: "krfb",
        display_name: "Krfb",
        description: "Portal-based VNC desktop sharing",
        category: SharingCategory::Screen,
        scopes: &[SharingUnitScope::User],
        units: &["krfb.service"],
        default_port: 5900,
        scheme: "vnc",
    },
    SharingServiceDescriptor {
        id: "rustdesk",
        display_name: "RustDesk",
        description: "Remote desktop server",
        category: SharingCategory::Screen,
        scopes: &[SharingUnitScope::User, SharingUnitScope::System],
        units: &["rustdesk.service"],
        default_port: 21118,
        scheme: "rustdesk",
    },
    SharingServiceDescriptor {
        id: "smb",
        display_name: "Samba (SMB)",
        description: "Windows & macOS local network file sharing",
        category: SharingCategory::File,
        scopes: &[SharingUnitScope::System],
        units: &["smb.service", "smbd.service"],
        default_port: 445,
        scheme: "smb",
    },
    SharingServiceDescriptor {
        id: "webdav",
        display_name: "User WebDAV",
        description: "Local WebDAV file server",
        category: SharingCategory::File,
        scopes: &[SharingUnitScope::User],
        units: &["webdav.service", "rclone-webdav.service"],
        default_port: 8080,
        scheme: "http",
    },
];

fn is_builtin_smb_section(name: &str) -> bool {
    name.eq_ignore_ascii_case("global")
        || name.eq_ignore_ascii_case("homes")
        || name.eq_ignore_ascii_case("printers")
        || name.eq_ignore_ascii_case("print$")
}

/// Parses `[section]` names and optional `path = ...` from Samba `smb.conf` content,
/// ignoring `#` / `;` comment lines and skipping `[global]`, `[homes]`, `[printers]`,
/// and `[print$]` (case-insensitive).
/// Formats each entry as `"{name}: {path}"` when `path` is present, or `"{name}"` otherwise.
pub fn parse_smb_shares(smb_conf: &str) -> Vec<String> {
    let mut shares = Vec::new();
    let mut current_name: Option<String> = None;
    let mut current_path: Option<String> = None;

    let flush_section = |shares: &mut Vec<String>, name: Option<String>, path: Option<String>| {
        if let Some(name) = name {
            match path {
                Some(path) => shares.push(format!("{name}: {path}")),
                None => shares.push(name),
            }
        }
    };

    for line in smb_conf.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('[') {
            if let Some((raw_name, _)) = rest.split_once(']') {
                flush_section(&mut shares, current_name.take(), current_path.take());
                let name = raw_name.trim();
                if !name.is_empty() && !is_builtin_smb_section(name) {
                    current_name = Some(name.to_string());
                }
            }
            continue;
        }
        if current_name.is_some() {
            if let Some((key, val)) = trimmed.split_once('=') {
                if key.trim().eq_ignore_ascii_case("path") {
                    let path = val.trim();
                    if !path.is_empty() {
                        current_path = Some(path.to_string());
                    }
                }
            }
        }
    }

    flush_section(&mut shares, current_name, current_path);
    shares
}

/// Parses `address=...` and `port=...` from wayvnc config (`$XDG_CONFIG_HOME/wayvnc/config`,
/// fallback `$HOME/.config/wayvnc/config`), ignoring `#` comments and blank lines.
/// Substitutes `default_host` for empty or wildcard bind addresses (`"0.0.0.0"`, `"::"`),
/// wraps bare IPv6 literals containing `:` in `[...]`, and defaults port to `5900`.
/// Returns formatted `"vnc://{addr}:{port}"`.
pub fn parse_wayvnc_endpoint(config_text: Option<&str>, default_host: &str) -> String {
    let mut configured_addr: Option<String> = None;
    let mut port: u16 = 5900;

    if let Some(text) = config_text {
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let Some((key, val)) = trimmed.split_once('=') else {
                continue;
            };
            let key = key.trim();
            let val = val.trim().trim_matches(|c| c == '"' || c == '\'').trim();
            match key {
                "address" => {
                    if !val.is_empty() {
                        configured_addr = Some(val.to_string());
                    }
                }
                "port" => {
                    if let Ok(parsed) = val.parse::<u16>() {
                        if parsed > 0 {
                            port = parsed;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let fallback_host = match default_host.trim() {
        "" => "localhost",
        h => h,
    };
    let raw_host = configured_addr
        .as_deref()
        .map(str::trim)
        .filter(|addr| !addr.is_empty() && *addr != "0.0.0.0" && *addr != "::")
        .unwrap_or(fallback_host);

    let formatted_host =
        if raw_host.contains(':') && !(raw_host.starts_with('[') && raw_host.ends_with(']')) {
            format!("[{raw_host}]")
        } else {
            raw_host.to_string()
        };

    format!("vnc://{formatted_host}:{port}")
}

fn read_trimmed_non_empty(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn local_hostname() -> String {
    read_trimmed_non_empty(Path::new("/proc/sys/kernel/hostname"))
        .or_else(|| read_trimmed_non_empty(Path::new("/etc/hostname")))
        .unwrap_or_else(|| "localhost".to_string())
}

fn wayvnc_config_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join("wayvnc/config"));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|home| PathBuf::from(home).join(".config/wayvnc/config"))
}

fn is_known_sharing_unit(scope: SharingUnitScope, unit_name: &str) -> bool {
    KNOWN_SHARING_SERVICES
        .iter()
        .any(|desc| desc.scopes.contains(&scope) && desc.units.contains(&unit_name))
}

fn is_transient_active_state(active_state: &str) -> bool {
    matches!(active_state, "activating" | "deactivating" | "reloading")
}

fn is_unit_missing_error(err: &DbusError) -> bool {
    if let DbusError::RemoteError { name, message } = err {
        let name_lower = name.to_ascii_lowercase();
        if name_lower.contains("nosuchunit")
            || name_lower.contains("filenotfound")
            || name_lower.contains("loadfailed")
        {
            return true;
        }
        let msg_lower = message.to_ascii_lowercase();
        if msg_lower.contains("nosuchunit")
            || msg_lower.contains("filenotfound")
            || msg_lower.contains("loadfailed")
        {
            return true;
        }
    }
    let lower = err.to_string().to_ascii_lowercase();
    lower.contains("nosuchunit") || lower.contains("filenotfound") || lower.contains("loadfailed")
}

fn decode_object_path_reply(msg: &Message) -> Result<String, WireError> {
    match msg.body() {
        [Value::ObjectPath(path)] => Ok(path.clone()),
        _ => Err(WireError::InvalidSignature("expected single object path reply (o)".to_string())),
    }
}

fn get_unit_string_property(
    client: &mut BlockingClient,
    unit_path: &str,
    property: &str,
    timeout: Duration,
) -> Result<Option<String>, String> {
    let msg = Message::property_get(SYSTEMD1_DEST, unit_path, SYSTEMD1_UNIT_IFACE, property);
    let reply = client
        .call(msg, &[], timeout)
        .map_err(|err| err.to_string())?;
    let [first] = reply.msg.body() else {
        return Ok(None);
    };
    let mut val = first;
    while let Value::Variant(inner) = val {
        val = inner.as_ref();
    }
    match val {
        Value::String(s) => Ok(Some(s.clone())),
        Value::ObjectPath(p) => Ok(Some(p.clone())),
        _ => Ok(None),
    }
}

fn probe_unit(
    client: &mut BlockingClient,
    unit_name: &str,
    timeout: Duration,
) -> Result<Option<String>, String> {
    let state_msg = Message::method_call(
        SYSTEMD1_DEST,
        SYSTEMD1_PATH,
        SYSTEMD1_MANAGER_IFACE,
        "GetUnitFileState",
    )
    .arg(unit_name);
    let state_reply = match client.call(state_msg, &[], timeout) {
        Ok(reply) => reply,
        Err(err) if is_unit_missing_error(&err) => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };
    let unit_file_state = decode_string_reply(&state_reply.msg).map_err(|err| err.to_string())?;
    if matches!(unit_file_state.as_str(), "masked" | "masked-runtime") {
        return Ok(None);
    }

    let load_msg =
        Message::method_call(SYSTEMD1_DEST, SYSTEMD1_PATH, SYSTEMD1_MANAGER_IFACE, "LoadUnit")
            .arg(unit_name);
    let load_reply = match client.call(load_msg, &[], timeout) {
        Ok(reply) => reply,
        Err(err) if is_unit_missing_error(&err) => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };
    let unit_path = decode_object_path_reply(&load_reply.msg).map_err(|err| err.to_string())?;

    let load_state = get_unit_string_property(client, &unit_path, "LoadState", timeout)?;
    if load_state.as_deref() != Some("loaded") {
        return Ok(None);
    }

    get_unit_string_property(client, &unit_path, "ActiveState", timeout)
}

fn wait_for_unit_settled(client: &mut BlockingClient, unit_name: &str, timeout: Duration) {
    let started = Instant::now();
    while started.elapsed() < SHARING_SETTLE_TIMEOUT {
        match probe_unit(client, unit_name, timeout) {
            Ok(Some(state)) if is_transient_active_state(&state) => {
                thread::sleep(SHARING_SETTLE_POLL_INTERVAL);
            }
            Ok(_) | Err(_) => break,
        }
    }
}

fn refresh_sharing(
    mut system_client: Option<&mut BlockingClient>,
    snapshot: &SharedDbusSnapshot,
    wakeup_write_fd: Option<&OwnedFd>,
    keep_busy: bool,
    preserved_error: Option<String>,
) {
    if !Path::new(SYSTEMD_SYSTEM_RUNTIME_DIR).exists() {
        update_snapshot(snapshot, wakeup_write_fd, |snap| {
            let prev = snap.sharing.clone();
            snap.sharing = SharingState {
                initialized: true,
                busy: false,
                systemd_available: false,
                services: Vec::new(),
                last_error: preserved_error,
            };
            snap.sharing != prev
        });
        return;
    }

    let mut session_client = BlockingClient::connect_session(SHARING_SESSION_TIMEOUT).ok();
    let host = local_hostname();
    let mut services = Vec::new();
    let mut first_probe_error: Option<String> = None;

    for desc in KNOWN_SHARING_SERVICES {
        let mut matched: Option<(SharingUnitScope, &str, String)> = None;
        'probe: for &scope in desc.scopes {
            let (client, timeout) = match scope {
                SharingUnitScope::User => (session_client.as_mut(), SHARING_SESSION_TIMEOUT),
                SharingUnitScope::System => (system_client.as_deref_mut(), SHARING_SYSTEM_TIMEOUT),
            };
            let Some(client) = client else {
                continue;
            };
            for &unit_name in desc.units {
                match probe_unit(client, unit_name, timeout) {
                    Ok(Some(active_state)) => {
                        matched = Some((scope, unit_name, active_state));
                        break 'probe;
                    }
                    Ok(None) => {}
                    Err(err) => {
                        if first_probe_error.is_none() {
                            first_probe_error = Some(err);
                        }
                    }
                }
            }
        }

        let Some((scope, unit_name, active_state)) = matched else {
            continue;
        };

        let active = matches!(active_state.as_str(), "active" | "activating");
        let endpoint = if desc.id == "wayvnc" {
            let config_text = wayvnc_config_path().and_then(|p| std::fs::read_to_string(p).ok());
            Some(parse_wayvnc_endpoint(config_text.as_deref(), &host))
        } else {
            Some(format!("{}://{host}:{}", desc.scheme, desc.default_port))
        };
        let share_paths = if desc.id == "smb" {
            std::fs::read_to_string(SAMBA_CONF_PATH)
                .ok()
                .map(|conf| parse_smb_shares(&conf))
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        services.push(SharingServiceEntry {
            id: desc.id.to_string(),
            display_name: desc.display_name.to_string(),
            description: desc.description.to_string(),
            category: desc.category,
            scope,
            unit_name: unit_name.to_string(),
            active,
            active_state,
            endpoint,
            share_paths,
        });
    }

    let last_error = if services.is_empty() && preserved_error.is_none() {
        first_probe_error.map(|e| format!("Failed to query sharing services: {e}"))
    } else {
        preserved_error
    };

    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        let prev = snap.sharing.clone();
        snap.sharing = SharingState {
            initialized: true,
            busy: keep_busy,
            systemd_available: true,
            services,
            last_error,
        };
        snap.sharing != prev
    });
}

fn call_systemd_unit_action(
    client: &mut BlockingClient,
    unit_name: &str,
    active: bool,
    timeout: Duration,
) -> Result<(), DbusError> {
    let method = if active { "StartUnit" } else { "StopUnit" };
    let msg = Message::method_call(SYSTEMD1_DEST, SYSTEMD1_PATH, SYSTEMD1_MANAGER_IFACE, method)
        .allow_interactive_auth()
        .arg(unit_name)
        .arg("replace");
    let reply = client.call(msg, &[], timeout)?;
    let _job = decode_object_path_reply(&reply.msg)?;
    Ok(())
}

fn apply_bus_unavailable(
    snapshot: &SharedDbusSnapshot,
    wakeup_write_fd: Option<&OwnedFd>,
    bus_label: &str,
) {
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        snap.sharing.busy = false;
        snap.sharing.last_error = Some(format!("{bus_label} D-Bus unavailable"));
        true
    });
}

fn set_service_active(
    mut system_client: Option<&mut BlockingClient>,
    snapshot: &SharedDbusSnapshot,
    wakeup_write_fd: Option<&OwnedFd>,
    scope: SharingUnitScope,
    unit_name: &str,
    active: bool,
) {
    if !is_known_sharing_unit(scope, unit_name) {
        update_snapshot(snapshot, wakeup_write_fd, |snap| {
            snap.sharing.busy = false;
            snap.sharing.last_error = Some(format!("Unknown sharing unit: {unit_name}"));
            true
        });
        return;
    }

    let mut session_client = match scope {
        SharingUnitScope::User => BlockingClient::connect_session(SHARING_SESSION_TIMEOUT).ok(),
        SharingUnitScope::System => None,
    };

    let (action_result, timeout) = match scope {
        SharingUnitScope::User => match session_client.as_mut() {
            Some(client) => (
                call_systemd_unit_action(client, unit_name, active, SHARING_SESSION_TIMEOUT),
                SHARING_SESSION_TIMEOUT,
            ),
            None => {
                apply_bus_unavailable(snapshot, wakeup_write_fd, "Session");
                return;
            }
        },
        SharingUnitScope::System => match system_client.as_deref_mut() {
            Some(client) => (
                call_systemd_unit_action(client, unit_name, active, SHARING_SYSTEM_TIMEOUT),
                SHARING_SYSTEM_TIMEOUT,
            ),
            None => {
                apply_bus_unavailable(snapshot, wakeup_write_fd, "System");
                return;
            }
        },
    };

    match action_result {
        Ok(()) => {
            refresh_sharing(system_client.as_deref_mut(), snapshot, wakeup_write_fd, true, None);
            match scope {
                SharingUnitScope::User => {
                    if let Some(client) = session_client.as_mut() {
                        wait_for_unit_settled(client, unit_name, timeout);
                    }
                }
                SharingUnitScope::System => {
                    if let Some(client) = system_client.as_deref_mut() {
                        wait_for_unit_settled(client, unit_name, timeout);
                    }
                }
            }
            refresh_sharing(system_client, snapshot, wakeup_write_fd, false, None);
        }
        Err(err) => {
            let verb = if active { "start" } else { "stop" };
            log::warn!("systemd1 failed to {verb} {unit_name}: {err}");
            let msg = format!("Failed to {verb} {unit_name}: {err}");
            refresh_sharing(system_client, snapshot, wakeup_write_fd, false, Some(msg));
        }
    }
}

/// Spawns a detached worker thread (`"tema-sharing-op"`) to execute a sharing command
/// without blocking the D-Bus runtime loop or `DbusRuntime::drop()`.
pub(super) fn spawn_sharing_command(
    snapshot: SharedDbusSnapshot,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
    cmd: SharingCommand,
) {
    {
        let mut guard = snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.sharing.busy {
            return;
        }
        let snap = Arc::make_mut(&mut *guard);
        snap.sharing.busy = true;
        snap.sharing.last_error = None;
    }
    notify_wakeup(wakeup_write_fd.as_deref());

    let snap_bg = Arc::clone(&snapshot);
    let wake_bg = wakeup_write_fd.clone();
    if let Err(err) = thread::Builder::new()
        .name("tema-sharing-op".to_string())
        .spawn(move || {
            let mut sys = BlockingClient::connect_system(SHARING_SYSTEM_TIMEOUT).ok();
            execute_sharing_command(sys.as_mut(), &snap_bg, wake_bg.as_deref(), cmd);
        })
    {
        log::warn!("failed to spawn tema-sharing-op thread: {err}");
        update_snapshot(&snapshot, wakeup_write_fd.as_deref(), |snap| {
            snap.sharing.busy = false;
            snap.sharing.last_error = Some(format!("Failed to start sharing task: {err}"));
            true
        });
    }
}

fn execute_sharing_command(
    system_client: Option<&mut BlockingClient>,
    snapshot: &SharedDbusSnapshot,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: SharingCommand,
) {
    match cmd {
        SharingCommand::Refresh => {
            refresh_sharing(system_client, snapshot, wakeup_write_fd, false, None);
        }
        SharingCommand::SetServiceActive { scope, unit_name, active } => {
            set_service_active(system_client, snapshot, wakeup_write_fd, scope, &unit_name, active);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_smb_shares_extracts_user_shares_and_skips_builtin_sections() {
        let smb_conf = r#"
# Samba config file
; Global settings
[global]
   workgroup = WORKGROUP
   path = /should/be/ignored

[HOMES]
   comment = Home Directories
   browseable = no

[Printers]
   path = /var/spool/samba
   printable = yes

[print$]
   path = /var/lib/samba/printers

[Media]
   comment = Shared Media
   path = /srv/samba/media
   read only = yes

[Documents]
   # No explicit path line
   browseable = yes

[Projects]
   ; inline comment before path
   PATH = /home/alice/Projects
"#;

        assert_eq!(
            parse_smb_shares(smb_conf),
            vec![
                "Media: /srv/samba/media".to_string(),
                "Documents".to_string(),
                "Projects: /home/alice/Projects".to_string(),
            ]
        );
    }

    #[test]
    fn parse_wayvnc_endpoint_parses_config_and_falls_back_to_default() {
        assert_eq!(parse_wayvnc_endpoint(None, "workstation"), "vnc://workstation:5900");

        let commented_only = "# address=10.0.0.99\n# port=5999\n\n";
        assert_eq!(
            parse_wayvnc_endpoint(Some(commented_only), "workstation"),
            "vnc://workstation:5900"
        );

        let wildcard_v4 = "address=0.0.0.0\nport=5901\n";
        assert_eq!(parse_wayvnc_endpoint(Some(wildcard_v4), "tema-box"), "vnc://tema-box:5901");

        let wildcard_v6 = "address = ::\nport = 5902\n";
        assert_eq!(parse_wayvnc_endpoint(Some(wildcard_v6), "tema-box"), "vnc://tema-box:5902");

        let explicit_v4 = "address=192.168.1.42\nport=5905\n";
        assert_eq!(parse_wayvnc_endpoint(Some(explicit_v4), "tema-box"), "vnc://192.168.1.42:5905");

        let bare_v6 = "address=::1\nport=5900\n";
        assert_eq!(parse_wayvnc_endpoint(Some(bare_v6), "tema-box"), "vnc://[::1]:5900");

        let bracketed_v6 = "address=[fe80::1]\nport=5903\n";
        assert_eq!(parse_wayvnc_endpoint(Some(bracketed_v6), "tema-box"), "vnc://[fe80::1]:5903");

        let bad_port = "address=10.0.0.5\nport=notaport\n";
        assert_eq!(parse_wayvnc_endpoint(Some(bad_port), ""), "vnc://10.0.0.5:5900");
    }

    #[test]
    fn transient_active_state_and_missing_unit_error_classification() {
        for transient in ["activating", "deactivating", "reloading"] {
            assert!(
                is_transient_active_state(transient),
                "{transient:?} should be treated as transient"
            );
        }
        for settled in ["active", "inactive", "failed", "unknown", ""] {
            assert!(
                !is_transient_active_state(settled),
                "{settled:?} should not be treated as transient"
            );
        }

        let no_such_unit = DbusError::RemoteError {
            name: "org.freedesktop.systemd1.NoSuchUnit".to_string(),
            message: "Unit foo.service not loaded.".to_string(),
        };
        let file_not_found = DbusError::RemoteError {
            name: "org.freedesktop.DBus.Error.FileNotFound".to_string(),
            message: String::new(),
        };
        let load_failed = DbusError::RemoteError {
            name: "org.freedesktop.systemd1.LoadFailed".to_string(),
            message: String::new(),
        };
        let no_reply = DbusError::RemoteError {
            name: "org.freedesktop.DBus.Error.NoReply".to_string(),
            message: "Message recipient disconnected from message bus".to_string(),
        };
        let access_denied = DbusError::RemoteError {
            name: "org.freedesktop.DBus.Error.AccessDenied".to_string(),
            message: "Interactive authentication required.".to_string(),
        };

        assert!(is_unit_missing_error(&no_such_unit));
        assert!(is_unit_missing_error(&file_not_found));
        assert!(is_unit_missing_error(&load_failed));
        assert!(!is_unit_missing_error(&no_reply));
        assert!(!is_unit_missing_error(&access_denied));
    }

    fn read_frame(stream: &mut std::os::unix::net::UnixStream) -> Message {
        use std::io::Read;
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

    fn mock_client() -> (BlockingClient, std::os::unix::net::UnixStream) {
        use std::{collections::VecDeque, os::unix::net::UnixStream};
        let (client_stream, server_stream) = UnixStream::pair().unwrap();
        let client = BlockingClient::from_handshake(tema_dbus::handshake::HandshakeResult {
            stream: client_stream,
            unique_name: ":1.99".to_string(),
            unix_fds_supported: false,
            buffered_bytes: Vec::new(),
            buffered_fds: VecDeque::new(),
        });
        (client, server_stream)
    }

    #[test]
    fn call_systemd_unit_action_sets_allow_interactive_auth_for_start_and_stop() {
        use {
            std::io::Write,
            tema_dbus::wire::{MessageType, FLAG_ALLOW_INTERACTIVE_AUTHORIZATION},
        };

        let (mut client, mut server) = mock_client();
        let server_thread = thread::spawn(move || {
            let start_req = read_frame(&mut server);
            assert_eq!(start_req.kind, MessageType::MethodCall);
            assert_ne!(
                start_req.flags & FLAG_ALLOW_INTERACTIVE_AUTHORIZATION,
                0,
                "FLAG_ALLOW_INTERACTIVE_AUTHORIZATION must be set on StartUnit",
            );
            assert_eq!(start_req.destination(), Some(SYSTEMD1_DEST));
            assert_eq!(start_req.path(), Some(SYSTEMD1_PATH));
            assert_eq!(start_req.interface(), Some(SYSTEMD1_MANAGER_IFACE));
            assert_eq!(start_req.member(), Some("StartUnit"));
            assert_eq!(
                start_req.body(),
                &[Value::String("wayvnc.service".into()), Value::String("replace".into())]
            );
            let start_reply = Message::method_return(start_req.serial(), Some(":1.99".into()))
                .arg(Value::ObjectPath("/org/freedesktop/systemd1/job/1".into()));
            server.write_all(&start_reply.encode().unwrap()).unwrap();

            let stop_req = read_frame(&mut server);
            assert_eq!(stop_req.kind, MessageType::MethodCall);
            assert_ne!(
                stop_req.flags & FLAG_ALLOW_INTERACTIVE_AUTHORIZATION,
                0,
                "FLAG_ALLOW_INTERACTIVE_AUTHORIZATION must be set on StopUnit",
            );
            assert_eq!(stop_req.destination(), Some(SYSTEMD1_DEST));
            assert_eq!(stop_req.path(), Some(SYSTEMD1_PATH));
            assert_eq!(stop_req.interface(), Some(SYSTEMD1_MANAGER_IFACE));
            assert_eq!(stop_req.member(), Some("StopUnit"));
            assert_eq!(
                stop_req.body(),
                &[Value::String("wayvnc.service".into()), Value::String("replace".into())]
            );
            let stop_reply = Message::method_return(stop_req.serial(), Some(":1.99".into()))
                .arg(Value::ObjectPath("/org/freedesktop/systemd1/job/2".into()));
            server.write_all(&stop_reply.encode().unwrap()).unwrap();
        });

        call_systemd_unit_action(&mut client, "wayvnc.service", true, SHARING_SESSION_TIMEOUT)
            .expect("StartUnit succeeds");
        call_systemd_unit_action(&mut client, "wayvnc.service", false, SHARING_SESSION_TIMEOUT)
            .expect("StopUnit succeeds");
        server_thread.join().unwrap();
    }

    #[test]
    fn probe_unit_unwraps_variant_properties_and_handles_missing_unit() {
        use std::io::Write;

        let (mut client, mut server) = mock_client();
        let server_thread = thread::spawn(move || {
            let req1 = read_frame(&mut server);
            assert_eq!(req1.member(), Some("GetUnitFileState"));
            assert_eq!(req1.body(), &[Value::String("wayvnc.service".into())]);
            server
                .write_all(
                    &Message::method_return(req1.serial(), Some(":1.99".into()))
                        .arg("enabled")
                        .encode()
                        .unwrap(),
                )
                .unwrap();

            let req2 = read_frame(&mut server);
            assert_eq!(req2.member(), Some("LoadUnit"));
            assert_eq!(req2.body(), &[Value::String("wayvnc.service".into())]);
            server
                .write_all(
                    &Message::method_return(req2.serial(), Some(":1.99".into()))
                        .arg(Value::ObjectPath(
                            "/org/freedesktop/systemd1/unit/wayvnc_2eservice".into(),
                        ))
                        .encode()
                        .unwrap(),
                )
                .unwrap();

            let req3 = read_frame(&mut server);
            assert_eq!(req3.path(), Some("/org/freedesktop/systemd1/unit/wayvnc_2eservice"));
            assert_eq!(req3.interface(), Some("org.freedesktop.DBus.Properties"));
            assert_eq!(req3.member(), Some("Get"));
            assert_eq!(
                req3.body(),
                &[Value::String(SYSTEMD1_UNIT_IFACE.into()), Value::String("LoadState".into())]
            );
            server
                .write_all(
                    &Message::method_return(req3.serial(), Some(":1.99".into()))
                        .arg(Value::Variant(Box::new(Value::String("loaded".into()))))
                        .encode()
                        .unwrap(),
                )
                .unwrap();

            let req4 = read_frame(&mut server);
            assert_eq!(req4.member(), Some("Get"));
            assert_eq!(
                req4.body(),
                &[Value::String(SYSTEMD1_UNIT_IFACE.into()), Value::String("ActiveState".into())]
            );
            server
                .write_all(
                    &Message::method_return(req4.serial(), Some(":1.99".into()))
                        .arg(Value::Variant(Box::new(Value::String("active".into()))))
                        .encode()
                        .unwrap(),
                )
                .unwrap();

            let req5 = read_frame(&mut server);
            assert_eq!(req5.member(), Some("GetUnitFileState"));
            server
                .write_all(
                    &Message::error(
                        req5.serial(),
                        "org.freedesktop.systemd1.NoSuchUnit",
                        Some(":1.99".into()),
                    )
                    .arg("Unit missing.service not loaded.")
                    .encode()
                    .unwrap(),
                )
                .unwrap();
        });

        assert_eq!(
            probe_unit(&mut client, "wayvnc.service", SHARING_SESSION_TIMEOUT).unwrap(),
            Some("active".to_string())
        );
        assert_eq!(
            probe_unit(&mut client, "missing.service", SHARING_SESSION_TIMEOUT).unwrap(),
            None
        );
        server_thread.join().unwrap();
    }
}
