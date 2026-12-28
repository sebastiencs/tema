use std::{
    collections::HashMap,
    io::{ErrorKind, Read, Write},
    net::IpAddr,
    os::unix::net::UnixStream,
    path::Path,
    time::Duration,
};

use serde::Deserialize;

use super::{
    TailscaleBackendState, TailscaleExitNode, TailscalePeer, TailscaleProfile, TailscaleState,
};

const LOCALAPI_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum TailscaleError {
    #[error("tailscaled unavailable: {0}")]
    Unavailable(String),
    #[error("tailscale operator permission required: {0}")]
    PermissionDenied(String),
    #[error("tailscaled HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("tailscaled LocalAPI timed out: {0}")]
    Timeout(String),
    #[error("tailscaled protocol/parse error: {0}")]
    Parse(String),
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TailscalePrefs {
    pub want_running: bool,
    pub exit_node_id: Option<String>,
    pub exit_node_allow_lan: bool,
    pub corp_dns: bool,
    pub route_all: bool,
    pub shields_up: bool,
}

#[derive(Debug, Deserialize)]
struct ApiStatus {
    #[serde(rename = "BackendState", default)]
    backend_state: Option<String>,
    #[serde(rename = "AuthURL", default)]
    auth_url: Option<String>,
    #[serde(rename = "Self", default)]
    self_node: Option<ApiPeerStatus>,
    #[serde(rename = "CurrentTailnet", default)]
    current_tailnet: Option<ApiTailnetStatus>,
    #[serde(rename = "User", default)]
    user: Option<HashMap<String, Option<ApiUserProfile>>>,
    #[serde(rename = "Peer", default)]
    peer: Option<HashMap<String, Option<ApiPeerStatus>>>,
}

#[derive(Debug, Deserialize)]
struct ApiPeerStatus {
    #[serde(rename = "ID", default)]
    id: Option<String>,
    #[serde(rename = "HostName", default)]
    host_name: Option<String>,
    #[serde(rename = "DNSName", default)]
    dns_name: Option<String>,
    #[serde(rename = "TailscaleIPs", default)]
    tailscale_ips: Option<Vec<String>>,
    #[serde(rename = "UserID", default)]
    user_id: Option<serde_json::Value>,
    #[serde(rename = "Online", default)]
    online: Option<bool>,
    #[serde(rename = "ExitNodeOption", default)]
    exit_node_option: Option<bool>,
    #[serde(rename = "Location", default)]
    location: Option<ApiLocation>,
}

#[derive(Debug, Deserialize)]
struct ApiTailnetStatus {
    #[serde(rename = "Name", default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApiUserProfile {
    #[serde(rename = "LoginName", default)]
    login_name: Option<String>,
    #[serde(rename = "DisplayName", default)]
    display_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApiLocation {
    #[serde(rename = "Country", default)]
    country: Option<String>,
    #[serde(rename = "City", default)]
    city: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApiPrefs {
    #[serde(rename = "WantRunning", default)]
    want_running: Option<bool>,
    #[serde(rename = "ExitNodeID", default)]
    exit_node_id: Option<String>,
    #[serde(rename = "ExitNodeAllowLANAccess", default)]
    exit_node_allow_lan: Option<bool>,
    #[serde(rename = "CorpDNS", default)]
    corp_dns: Option<bool>,
    #[serde(rename = "RouteAll", default)]
    route_all: Option<bool>,
    #[serde(rename = "ShieldsUp", default)]
    shields_up: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct ApiLoginProfile {
    #[serde(rename = "ID", default)]
    id: Option<String>,
    #[serde(rename = "Name", default)]
    name: Option<String>,
    #[serde(rename = "UserProfile", default)]
    user_profile: Option<ApiUserProfile>,
}

/// Sends an HTTP/1.1 request over the `tailscaled` Unix domain socket and returns `(status, body)`.
pub fn localapi_request(
    socket_path: &Path,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Result<(u16, String), TailscaleError> {
    let mut stream = UnixStream::connect(socket_path).map_err(map_connect_error)?;
    stream
        .set_read_timeout(Some(LOCALAPI_TIMEOUT))
        .map_err(|e| TailscaleError::Parse(format!("failed to set socket read timeout: {e}")))?;
    stream
        .set_write_timeout(Some(LOCALAPI_TIMEOUT))
        .map_err(|e| TailscaleError::Parse(format!("failed to set socket write timeout: {e}")))?;

    let mut req = format!(
        "{method} {path} HTTP/1.1\r\n\
         Host: local-tailscaled.sock\r\n\
         Connection: close\r\n"
    );
    if let Some(payload) = body {
        req.push_str(&format!(
            "Content-Type: application/json\r\n\
             Content-Length: {}\r\n",
            payload.len()
        ));
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .and_then(|()| {
            if let Some(payload) = body {
                stream.write_all(payload.as_bytes())
            } else {
                Ok(())
            }
        })
        .and_then(|()| stream.flush())
        .map_err(|e| map_io_error("failed writing LocalAPI request", e))?;

    read_http_response(&mut stream)
}

/// Queries `/localapi/v0/status`, `/localapi/v0/prefs`, and (best-effort) `/localapi/v0/profiles/*`
/// and merges them into `TailscaleState`.
pub fn fetch_state(socket_path: &Path) -> Result<TailscaleState, TailscaleError> {
    let (status_code, status_body) =
        localapi_request(socket_path, "GET", "/localapi/v0/status", None)?;
    check_read_status(status_code, &status_body)?;

    let mut state = parse_status_json(&status_body)?;
    state.available = true;

    match localapi_request(socket_path, "GET", "/localapi/v0/prefs", None) {
        Ok((code, prefs_body)) if (200..300).contains(&code) => {
            let prefs = parse_prefs_json(&prefs_body)?;
            apply_prefs(&mut state, prefs);
        }
        Ok((403, _)) | Err(TailscaleError::PermissionDenied(_)) => {
            state.operator_required = true;
        }
        Ok((code, body)) => {
            return Err(TailscaleError::Http { status: code, body });
        }
        Err(err) => return Err(err),
    }

    if let Ok((code, profiles_body)) =
        localapi_request(socket_path, "GET", "/localapi/v0/profiles/", None)
    {
        if (200..300).contains(&code) {
            if let Ok(profiles) = parse_profiles_json(&profiles_body) {
                state.profiles = profiles;
            }
        }
    }

    if let Ok((code, current_body)) =
        localapi_request(socket_path, "GET", "/localapi/v0/profiles/current", None)
    {
        if (200..300).contains(&code) {
            if let Ok(current_id) = parse_current_profile_json(&current_body) {
                state.current_profile_id = current_id;
            }
        }
    }

    Ok(state)
}

fn patch_prefs(socket_path: &Path, payload: &serde_json::Value) -> Result<(), TailscaleError> {
    let body = payload.to_string();
    let (status, resp_body) =
        localapi_request(socket_path, "PATCH", "/localapi/v0/prefs", Some(&body))?;
    check_write_response(status, resp_body)
}

/// Updates `WantRunning` via `PATCH /localapi/v0/prefs`.
pub fn set_want_running(socket_path: &Path, running: bool) -> Result<(), TailscaleError> {
    patch_prefs(
        socket_path,
        &serde_json::json!({
            "WantRunning": running,
            "WantRunningSet": true,
        }),
    )
}

/// Updates `ExitNodeID` (and clears `ExitNodeIP` on unset) via `PATCH /localapi/v0/prefs`.
pub fn set_exit_node(socket_path: &Path, exit_node_id: Option<&str>) -> Result<(), TailscaleError> {
    let payload = match exit_node_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => serde_json::json!({
            "ExitNodeID": id,
            "ExitNodeIDSet": true,
        }),
        None => serde_json::json!({
            "ExitNodeID": "",
            "ExitNodeIDSet": true,
            "ExitNodeIP": "",
            "ExitNodeIPSet": true,
        }),
    };
    patch_prefs(socket_path, &payload)
}

/// Updates `ExitNodeAllowLANAccess` via `PATCH /localapi/v0/prefs`.
pub fn set_exit_node_allow_lan(socket_path: &Path, allow: bool) -> Result<(), TailscaleError> {
    patch_prefs(
        socket_path,
        &serde_json::json!({
            "ExitNodeAllowLANAccess": allow,
            "ExitNodeAllowLANAccessSet": true,
        }),
    )
}

/// Updates `CorpDNS` via `PATCH /localapi/v0/prefs`.
pub fn set_corp_dns(socket_path: &Path, enabled: bool) -> Result<(), TailscaleError> {
    patch_prefs(
        socket_path,
        &serde_json::json!({
            "CorpDNS": enabled,
            "CorpDNSSet": true,
        }),
    )
}

/// Updates `RouteAll` via `PATCH /localapi/v0/prefs`.
pub fn set_route_all(socket_path: &Path, enabled: bool) -> Result<(), TailscaleError> {
    patch_prefs(
        socket_path,
        &serde_json::json!({
            "RouteAll": enabled,
            "RouteAllSet": true,
        }),
    )
}

/// Updates `ShieldsUp` via `PATCH /localapi/v0/prefs`.
pub fn set_shields_up(socket_path: &Path, enabled: bool) -> Result<(), TailscaleError> {
    patch_prefs(
        socket_path,
        &serde_json::json!({
            "ShieldsUp": enabled,
            "ShieldsUpSet": true,
        }),
    )
}

/// Switches the active Tailscale profile via `POST /localapi/v0/profiles/{profile_id}`.
pub fn switch_profile(socket_path: &Path, profile_id: &str) -> Result<(), TailscaleError> {
    if profile_id.is_empty()
        || profile_id
            .chars()
            .any(|c| matches!(c, '/' | '?' | '#') || c.is_whitespace() || c.is_control())
    {
        return Err(TailscaleError::Parse(format!("invalid Tailscale profile ID: {profile_id:?}")));
    }
    let path = format!("/localapi/v0/profiles/{profile_id}");
    let (status, body) = localapi_request(socket_path, "POST", &path, None)?;
    check_write_response(status, body)
}

/// Starts interactive browser authentication via `POST /localapi/v0/login-interactive`.
pub fn login_interactive(socket_path: &Path) -> Result<(), TailscaleError> {
    let (status, body) =
        localapi_request(socket_path, "POST", "/localapi/v0/login-interactive", None)?;
    check_write_response(status, body)
}

/// Decodes a complete HTTP/1.1 response byte slice into `(status_code, body)`.
pub fn decode_http_response(raw: &[u8]) -> Result<(u16, String), TailscaleError> {
    let header_end = find_header_end(raw)
        .ok_or_else(|| TailscaleError::Parse("incomplete HTTP response headers".into()))?;
    let (status, content_length, is_chunked) = parse_http_head(&raw[..header_end])?;
    let body_slice = &raw[header_end + 4..];

    let mut empty = std::io::empty();
    let body_bytes = if is_chunked {
        read_chunked_body(&mut empty, body_slice)?
    } else if let Some(len) = content_length {
        read_exact_body(&mut empty, body_slice, len)?
    } else {
        read_eof_body(&mut empty, body_slice)?
    };

    let body = String::from_utf8(body_bytes)
        .map_err(|e| TailscaleError::Parse(format!("non-UTF-8 HTTP response body: {e}")))?;
    Ok((status, body))
}

/// Parses `/localapi/v0/status` JSON into `TailscaleState`.
pub fn parse_status_json(json: &str) -> Result<TailscaleState, TailscaleError> {
    let raw: ApiStatus = serde_json::from_str(json)
        .map_err(|e| TailscaleError::Parse(format!("invalid status JSON: {e}")))?;

    let mut state = TailscaleState {
        backend_state: raw
            .backend_state
            .as_deref()
            .map(TailscaleBackendState::from_api)
            .unwrap_or_default(),
        auth_url: non_empty(raw.auth_url),
        tailnet_name: raw.current_tailnet.and_then(|t| non_empty(t.name)),
        ..Default::default()
    };

    let users = raw.user.unwrap_or_default();
    if let Some(self_node) = raw.self_node {
        let (ipv4, ipv6) = split_ips(self_node.tailscale_ips.as_deref());
        state.self_ipv4 = ipv4;
        state.self_ipv6 = ipv6;
        state.dns_name = normalize_dns_name(self_node.dns_name);
        state.account_name = self_node
            .user_id
            .as_ref()
            .and_then(user_id_key)
            .and_then(|key| users.get(&key).and_then(|u| u.as_ref()))
            .and_then(|u| {
                non_empty(u.login_name.clone()).or_else(|| non_empty(u.display_name.clone()))
            });
    }

    if let Some(peer_map) = raw.peer {
        for (map_key, maybe_peer) in peer_map {
            let Some(peer) = maybe_peer else {
                continue;
            };
            let id = non_empty(peer.id).unwrap_or(map_key);
            let host_name = non_empty(peer.host_name).unwrap_or_default();
            let dns_name = normalize_dns_name(peer.dns_name).unwrap_or_default();
            let (ipv4, _) = split_ips(peer.tailscale_ips.as_deref());
            let online = peer.online.unwrap_or(false);
            let is_exit_node_option = peer.exit_node_option.unwrap_or(false);

            if is_exit_node_option {
                state.exit_nodes.push(TailscaleExitNode {
                    id: id.clone(),
                    host_name: host_name.clone(),
                    location: format_location(peer.location.as_ref()),
                    online,
                });
            }

            state.peers.push(TailscalePeer {
                id,
                host_name,
                dns_name,
                ipv4,
                online,
                is_exit_node_option,
            });
        }
    }

    state.exit_nodes.sort_by(|a, b| {
        (!a.online)
            .cmp(&(!b.online))
            .then_with(|| {
                a.host_name
                    .to_ascii_lowercase()
                    .cmp(&b.host_name.to_ascii_lowercase())
            })
            .then_with(|| a.host_name.cmp(&b.host_name))
            .then_with(|| a.id.cmp(&b.id))
    });

    state.peers.sort_by(|a, b| {
        (!a.online)
            .cmp(&(!b.online))
            .then_with(|| {
                a.host_name
                    .to_ascii_lowercase()
                    .cmp(&b.host_name.to_ascii_lowercase())
            })
            .then_with(|| a.host_name.cmp(&b.host_name))
            .then_with(|| a.id.cmp(&b.id))
    });

    Ok(state)
}

/// Parses `/localapi/v0/prefs` JSON into `TailscalePrefs`.
pub fn parse_prefs_json(json: &str) -> Result<TailscalePrefs, TailscaleError> {
    let raw: ApiPrefs = serde_json::from_str(json)
        .map_err(|e| TailscaleError::Parse(format!("invalid prefs JSON: {e}")))?;

    Ok(TailscalePrefs {
        want_running: raw.want_running.unwrap_or(false),
        exit_node_id: non_empty(raw.exit_node_id),
        exit_node_allow_lan: raw.exit_node_allow_lan.unwrap_or(false),
        corp_dns: raw.corp_dns.unwrap_or(false),
        route_all: raw.route_all.unwrap_or(false),
        shields_up: raw.shields_up.unwrap_or(false),
    })
}

/// Parses `/localapi/v0/profiles/` JSON into `Vec<TailscaleProfile>`.
pub fn parse_profiles_json(json: &str) -> Result<Vec<TailscaleProfile>, TailscaleError> {
    let raw: Option<Vec<Option<ApiLoginProfile>>> = serde_json::from_str(json)
        .map_err(|e| TailscaleError::Parse(format!("invalid profiles JSON: {e}")))?;

    let mut profiles = Vec::new();
    if let Some(items) = raw {
        for item in items.into_iter().flatten() {
            let Some(id) = non_empty(item.id) else {
                continue;
            };
            let name = non_empty(item.name).unwrap_or_default();
            let login_name = item
                .user_profile
                .and_then(|u| non_empty(u.login_name).or_else(|| non_empty(u.display_name)))
                .unwrap_or_default();
            profiles.push(TailscaleProfile { id, name, login_name });
        }
    }
    Ok(profiles)
}

/// Parses `/localapi/v0/profiles/current` JSON into `Option<String>` (profile ID).
pub fn parse_current_profile_json(json: &str) -> Result<Option<String>, TailscaleError> {
    let raw: Option<ApiLoginProfile> = serde_json::from_str(json)
        .map_err(|e| TailscaleError::Parse(format!("invalid current profile JSON: {e}")))?;
    Ok(raw.and_then(|p| non_empty(p.id)))
}

fn apply_prefs(state: &mut TailscaleState, prefs: TailscalePrefs) {
    state.want_running = prefs.want_running;
    state.exit_node_id = prefs.exit_node_id;
    state.exit_node_allow_lan = prefs.exit_node_allow_lan;
    state.corp_dns = prefs.corp_dns;
    state.route_all = prefs.route_all;
    state.shields_up = prefs.shields_up;
}

fn map_io_error(context: &str, err: std::io::Error) -> TailscaleError {
    match err.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => {
            TailscaleError::Timeout(format!("{context}: {err}"))
        }
        _ => TailscaleError::Parse(format!("{context}: {err}")),
    }
}

fn map_connect_error(err: std::io::Error) -> TailscaleError {
    match err.kind() {
        ErrorKind::NotFound | ErrorKind::ConnectionRefused => {
            TailscaleError::Unavailable(err.to_string())
        }
        ErrorKind::PermissionDenied => TailscaleError::PermissionDenied(err.to_string()),
        _ => TailscaleError::Unavailable(format!("Unix socket error: {err}")),
    }
}

fn check_read_status(status: u16, body: &str) -> Result<(), TailscaleError> {
    if (200..300).contains(&status) {
        Ok(())
    } else if status == 403 {
        Err(TailscaleError::PermissionDenied(permission_detail(body)))
    } else {
        Err(TailscaleError::Http { status, body: body.to_string() })
    }
}

fn check_write_response(status: u16, body: String) -> Result<(), TailscaleError> {
    if (200..300).contains(&status) {
        Ok(())
    } else if status == 403 || body.contains("Access denied") {
        Err(TailscaleError::PermissionDenied(permission_detail(&body)))
    } else {
        Err(TailscaleError::Http { status, body })
    }
}

fn permission_detail(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        "Access denied".to_string()
    } else {
        trimmed.to_string()
    }
}

fn read_http_response(stream: &mut UnixStream) -> Result<(u16, String), TailscaleError> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];

    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HTTP_HEADER_BYTES {
            return Err(TailscaleError::Parse("HTTP response headers exceed limit".into()));
        }
        let n = stream
            .read(&mut tmp)
            .map_err(|e| map_io_error("failed reading HTTP headers", e))?;
        if n == 0 {
            return Err(TailscaleError::Parse(
                "unexpected EOF before HTTP response headers completed".into(),
            ));
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let (status, content_length, is_chunked) = parse_http_head(&buf[..header_end])?;
    let initial_body = &buf[header_end + 4..];

    let body_bytes = if is_chunked {
        read_chunked_body(stream, initial_body)?
    } else if let Some(len) = content_length {
        read_exact_body(stream, initial_body, len)?
    } else {
        read_eof_body(stream, initial_body)?
    };

    let body = String::from_utf8(body_bytes)
        .map_err(|e| TailscaleError::Parse(format!("non-UTF-8 HTTP response body: {e}")))?;
    Ok((status, body))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_http_head(header_bytes: &[u8]) -> Result<(u16, Option<usize>, bool), TailscaleError> {
    let header_str = std::str::from_utf8(header_bytes)
        .map_err(|_| TailscaleError::Parse("non-UTF-8 HTTP response headers".into()))?;

    let mut lines = header_str.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| TailscaleError::Parse("missing HTTP status line".into()))?;
    let status = parse_http_status_line(status_line)?;

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;

    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, val)) = line.split_once(':') {
            let name = name.trim();
            let val = val.trim();
            if name.eq_ignore_ascii_case("content-length") {
                let len = val.parse::<usize>().map_err(|_| {
                    TailscaleError::Parse(format!("invalid Content-Length header: {val}"))
                })?;
                if len > MAX_HTTP_BODY_BYTES {
                    return Err(TailscaleError::Parse(format!(
                        "Content-Length {len} exceeds 16 MiB limit"
                    )));
                }
                content_length = Some(len);
            } else if name.eq_ignore_ascii_case("transfer-encoding")
                && val
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("chunked"))
            {
                is_chunked = true;
            }
        }
    }

    Ok((status, content_length, is_chunked))
}

fn parse_http_status_line(line: &str) -> Result<u16, TailscaleError> {
    let mut parts = line.split_ascii_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| TailscaleError::Parse("empty HTTP status line".into()))?;
    if !version.starts_with("HTTP/") {
        return Err(TailscaleError::Parse(format!("invalid HTTP status line: {line}")));
    }
    let code_str = parts
        .next()
        .ok_or_else(|| TailscaleError::Parse(format!("missing HTTP status code: {line}")))?;
    code_str
        .parse::<u16>()
        .map_err(|_| TailscaleError::Parse(format!("invalid HTTP status code: {code_str}")))
}

fn read_exact_body<R: Read>(
    reader: &mut R,
    initial: &[u8],
    len: usize,
) -> Result<Vec<u8>, TailscaleError> {
    if initial.len() >= len {
        return Ok(initial[..len].to_vec());
    }
    let mut out = Vec::with_capacity(len);
    out.extend_from_slice(initial);
    let mut tmp = [0u8; 8192];
    while out.len() < len {
        let remaining = len - out.len();
        let to_read = remaining.min(tmp.len());
        let n = reader
            .read(&mut tmp[..to_read])
            .map_err(|e| map_io_error("failed reading HTTP body", e))?;
        if n == 0 {
            return Err(TailscaleError::Parse("truncated HTTP body before Content-Length".into()));
        }
        out.extend_from_slice(&tmp[..n]);
    }
    Ok(out)
}

fn read_eof_body<R: Read>(reader: &mut R, initial: &[u8]) -> Result<Vec<u8>, TailscaleError> {
    if initial.len() > MAX_HTTP_BODY_BYTES {
        return Err(TailscaleError::Parse("HTTP response exceeds 16 MiB limit".into()));
    }
    let mut out = Vec::with_capacity(initial.len());
    out.extend_from_slice(initial);
    let mut tmp = [0u8; 8192];
    loop {
        let n = reader
            .read(&mut tmp)
            .map_err(|e| map_io_error("failed reading HTTP body", e))?;
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > MAX_HTTP_BODY_BYTES {
            return Err(TailscaleError::Parse("HTTP response exceeds 16 MiB limit".into()));
        }
        out.extend_from_slice(&tmp[..n]);
    }
    Ok(out)
}

fn read_chunked_body<R: Read>(reader: &mut R, initial: &[u8]) -> Result<Vec<u8>, TailscaleError> {
    let mut buf = initial.to_vec();
    let mut cursor = 0usize;
    let mut out = Vec::new();
    let mut tmp = [0u8; 8192];

    loop {
        let line_rel_end = loop {
            if let Some(pos) = buf[cursor..].windows(2).position(|w| w == b"\r\n") {
                break pos;
            }
            if cursor > 0 {
                buf.drain(..cursor);
                cursor = 0;
            }
            if buf.len() >= MAX_HTTP_HEADER_BYTES {
                return Err(TailscaleError::Parse("chunk header exceeds limit".into()));
            }
            let n = reader
                .read(&mut tmp)
                .map_err(|e| map_io_error("failed reading chunk header", e))?;
            if n == 0 {
                return Err(TailscaleError::Parse(
                    "unexpected EOF reading chunked HTTP body".into(),
                ));
            }
            buf.extend_from_slice(&tmp[..n]);
        };

        let line_end = cursor + line_rel_end;
        let line_str = std::str::from_utf8(&buf[cursor..line_end])
            .map_err(|_| TailscaleError::Parse("non-UTF-8 chunk size line".into()))?;
        let hex_part = line_str.split(';').next().unwrap_or("").trim();
        let chunk_size = usize::from_str_radix(hex_part, 16)
            .map_err(|_| TailscaleError::Parse(format!("invalid chunk size: {hex_part}")))?;
        cursor = line_end + 2;

        if chunk_size == 0 {
            loop {
                let trailer_rel_end = loop {
                    if let Some(pos) = buf[cursor..].windows(2).position(|w| w == b"\r\n") {
                        break pos;
                    }
                    if cursor > 0 {
                        buf.drain(..cursor);
                        cursor = 0;
                    }
                    let n = reader
                        .read(&mut tmp)
                        .map_err(|e| map_io_error("failed reading chunk trailer", e))?;
                    if n == 0 {
                        return Ok(out);
                    }
                    buf.extend_from_slice(&tmp[..n]);
                };
                let is_empty = trailer_rel_end == 0;
                cursor += trailer_rel_end + 2;
                if is_empty {
                    return Ok(out);
                }
            }
        }

        let new_total = out
            .len()
            .checked_add(chunk_size)
            .filter(|&total| total <= MAX_HTTP_BODY_BYTES)
            .ok_or_else(|| {
                TailscaleError::Parse("chunked HTTP response exceeds 16 MiB limit".into())
            })?;
        out.reserve(new_total - out.len());

        let needed = chunk_size + 2;
        while buf.len() - cursor < needed {
            if cursor > 0 {
                buf.drain(..cursor);
                cursor = 0;
            }
            let n = reader
                .read(&mut tmp)
                .map_err(|e| map_io_error("failed reading chunk data", e))?;
            if n == 0 {
                return Err(TailscaleError::Parse(
                    "unexpected EOF inside HTTP chunk payload".into(),
                ));
            }
            buf.extend_from_slice(&tmp[..n]);
        }

        if &buf[cursor + chunk_size..cursor + chunk_size + 2] != b"\r\n" {
            return Err(TailscaleError::Parse(
                "missing CRLF terminator after HTTP chunk data".into(),
            ));
        }

        out.extend_from_slice(&buf[cursor..cursor + chunk_size]);
        cursor += needed;
    }
}

fn non_empty(raw: Option<String>) -> Option<String> {
    raw.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn normalize_dns_name(raw: Option<String>) -> Option<String> {
    raw.and_then(|s| {
        let trimmed = s.trim().trim_end_matches('.');
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn user_id_key(val: &serde_json::Value) -> Option<String> {
    match val {
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        _ => None,
    }
}

fn split_ips(ips: Option<&[String]>) -> (Option<String>, Option<String>) {
    let mut ipv4 = None;
    let mut ipv6 = None;
    if let Some(list) = ips {
        for raw in list {
            let s = raw.trim();
            if s.is_empty() {
                continue;
            }
            if let Ok(addr) = s.parse::<IpAddr>() {
                match addr {
                    IpAddr::V4(_) if ipv4.is_none() => ipv4 = Some(s.to_string()),
                    IpAddr::V6(_) if ipv6.is_none() => ipv6 = Some(s.to_string()),
                    _ => {}
                }
            }
        }
    }
    (ipv4, ipv6)
}

fn format_location(loc: Option<&ApiLocation>) -> Option<String> {
    let loc = loc?;
    let city = non_empty(loc.city.clone());
    let country = non_empty(loc.country.clone());
    match (city, country) {
        (Some(c), Some(co)) => Some(format!("{c}, {co}")),
        (Some(c), None) => Some(c),
        (None, Some(co)) => Some(co),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        std::{
            os::unix::net::UnixListener,
            path::PathBuf,
            sync::atomic::{AtomicUsize, Ordering},
            thread,
        },
    };

    static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempSocketDir {
        dir: PathBuf,
    }

    impl TempSocketDir {
        fn new(prefix: &str) -> Self {
            let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("tema-tailscale-test-{prefix}-{}-{id}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self { dir }
        }

        fn sock_path(&self) -> PathBuf {
            self.dir.join("tailscaled.sock")
        }
    }

    impl Drop for TempSocketDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    const STATUS_FIXTURE: &str = r#"{
        "BackendState": "Running",
        "AuthURL": "",
        "Self": {
            "ID": "nSelf",
            "HostName": "workstation",
            "DNSName": "workstation.tail1234.ts.net.",
            "TailscaleIPs": ["100.64.0.10", "fd7a:115c:a1e0::10"],
            "UserID": 42,
            "Online": true
        },
        "CurrentTailnet": {
            "Name": "example.com"
        },
        "User": {
            "42": {
                "LoginName": "alice@example.com",
                "DisplayName": "Alice"
            }
        },
        "Peer": {
            "k1": {
                "ID": "nOfflineExit",
                "HostName": "alpha-exit",
                "DNSName": "alpha-exit.tail1234.ts.net.",
                "TailscaleIPs": ["100.64.0.2"],
                "Online": false,
                "ExitNodeOption": true,
                "Location": { "City": "Tokyo", "Country": "Japan" }
            },
            "k2": {
                "ID": "nOnlineZebra",
                "HostName": "zebra-box",
                "DNSName": "zebra-box.tail1234.ts.net.",
                "TailscaleIPs": ["100.64.0.3"],
                "Online": true,
                "ExitNodeOption": false
            },
            "k3": {
                "ID": "nOnlineExit",
                "HostName": "beta-exit",
                "DNSName": "beta-exit.tail1234.ts.net.",
                "TailscaleIPs": ["100.64.0.4", "fd7a:115c:a1e0::4"],
                "Online": true,
                "ExitNodeOption": true,
                "Location": { "Country": "Germany" }
            }
        }
    }"#;

    const PREFS_FIXTURE: &str = r#"{
        "WantRunning": true,
        "ExitNodeID": "",
        "ExitNodeAllowLANAccess": true,
        "CorpDNS": true,
        "RouteAll": false,
        "ShieldsUp": true
    }"#;

    #[test]
    fn parses_status_and_prefs_json_fixtures() {
        let mut state = parse_status_json(STATUS_FIXTURE).expect("parse status fixture");
        assert!(!state.available);
        assert_eq!(state.backend_state, TailscaleBackendState::Running);
        assert_eq!(state.backend_state.label(), "Connected");
        assert_eq!(state.auth_url, None);
        assert_eq!(state.self_ipv4.as_deref(), Some("100.64.0.10"));
        assert_eq!(state.self_ipv6.as_deref(), Some("fd7a:115c:a1e0::10"));
        assert_eq!(state.dns_name.as_deref(), Some("workstation.tail1234.ts.net"));
        assert_eq!(state.tailnet_name.as_deref(), Some("example.com"));
        assert_eq!(state.account_name.as_deref(), Some("alice@example.com"));

        // Peers sorted online-first, then hostname.
        assert_eq!(state.peers.len(), 3);
        assert_eq!(state.peers[0].id, "nOnlineExit");
        assert_eq!(state.peers[1].id, "nOnlineZebra");
        assert_eq!(state.peers[2].id, "nOfflineExit");
        assert_eq!(state.peers[0].dns_name, "beta-exit.tail1234.ts.net");
        assert_eq!(state.peers[0].ipv4.as_deref(), Some("100.64.0.4"));

        // Exit nodes sorted online-first, then hostname.
        assert_eq!(state.exit_nodes.len(), 2);
        assert_eq!(state.exit_nodes[0].id, "nOnlineExit");
        assert_eq!(state.exit_nodes[0].location.as_deref(), Some("Germany"));
        assert_eq!(state.exit_nodes[1].id, "nOfflineExit");
        assert_eq!(state.exit_nodes[1].location.as_deref(), Some("Tokyo, Japan"));

        let prefs = parse_prefs_json(PREFS_FIXTURE).expect("parse prefs fixture");
        assert!(prefs.want_running);
        assert_eq!(prefs.exit_node_id, None);
        assert!(prefs.exit_node_allow_lan);
        assert!(prefs.corp_dns);
        assert!(!prefs.route_all);
        assert!(prefs.shields_up);

        apply_prefs(&mut state, prefs);
        assert!(state.want_running);
        assert_eq!(state.exit_node_id, None);
        assert!(state.shields_up);

        // Tolerates Go's null/omitted fields and empty strings.
        let null_status = r#"{
            "BackendState": "NeedsLogin",
            "AuthURL": "https://login.tailscale.com/a/abc123",
            "Self": null,
            "CurrentTailnet": null,
            "User": null,
            "Peer": null
        }"#;
        let parsed_null = parse_status_json(null_status).expect("parse null status");
        assert_eq!(parsed_null.backend_state, TailscaleBackendState::NeedsLogin);
        assert_eq!(parsed_null.backend_state.label(), "Needs Login");
        assert_eq!(parsed_null.auth_url.as_deref(), Some("https://login.tailscale.com/a/abc123"));
        assert_eq!(parsed_null.self_ipv4, None);
        assert_eq!(parsed_null.tailnet_name, None);
        assert!(parsed_null.peers.is_empty());
        assert!(parsed_null.exit_nodes.is_empty());

        let empty_strings = r#"{
            "BackendState": "Stopped",
            "AuthURL": "",
            "Self": { "DNSName": "", "TailscaleIPs": null },
            "CurrentTailnet": { "Name": "" }
        }"#;
        let parsed_empty = parse_status_json(empty_strings).expect("parse empty strings");
        assert_eq!(parsed_empty.backend_state, TailscaleBackendState::Stopped);
        assert_eq!(parsed_empty.auth_url, None);
        assert_eq!(parsed_empty.dns_name, None);
        assert_eq!(parsed_empty.tailnet_name, None);
    }

    #[test]
    fn decodes_content_length_and_chunked_http_responses() {
        let content_length_raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 13\r\n\r\n{\"ok\":true}\n!";
        let (status, body) =
            decode_http_response(content_length_raw).expect("decode content-length");
        assert_eq!(status, 200);
        assert_eq!(body, "{\"ok\":true}\n!");

        let chunked_raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n7;ext=1\r\n{\"WantR\r\n10\r\nunning\":true}\n\r\n\r\n0\r\n\r\n";
        let (status, body) = decode_http_response(chunked_raw).expect("decode chunked");
        assert_eq!(status, 200);
        assert_eq!(body, "{\"WantRunning\":true}\n\r\n");

        let forbidden_raw = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 13\r\n\r\nAccess denied";
        let (status, body) = decode_http_response(forbidden_raw).expect("decode 403");
        assert_eq!(status, 403);
        assert_eq!(body, "Access denied");

        let truncated_raw = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nshort";
        assert!(matches!(decode_http_response(truncated_raw), Err(TailscaleError::Parse(_))));

        let bad_chunk_raw =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nZZZ\r\nbad\r\n0\r\n\r\n";
        assert!(matches!(decode_http_response(bad_chunk_raw), Err(TailscaleError::Parse(_))));
    }

    fn read_mock_request(stream: &mut UnixStream) -> (String, String) {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        let header_end = loop {
            if let Some(pos) = find_header_end(&buf) {
                break pos;
            }
            let n = stream.read(&mut tmp).expect("read mock request");
            assert!(n > 0, "unexpected EOF reading mock request");
            buf.extend_from_slice(&tmp[..n]);
        };
        let head = std::str::from_utf8(&buf[..header_end])
            .expect("utf8 head")
            .to_string();
        let content_len = head
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("content-length") {
                    v.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        while buf.len() < header_end + 4 + content_len {
            let n = stream.read(&mut tmp).expect("read mock body");
            assert!(n > 0, "unexpected EOF reading mock body");
            buf.extend_from_slice(&tmp[..n]);
        }
        let body = String::from_utf8(buf[header_end + 4..header_end + 4 + content_len].to_vec())
            .expect("utf8 body");
        (head, body)
    }

    #[test]
    fn localapi_unix_socket_roundtrip_and_403_permission_denied() {
        let temp = TempSocketDir::new("roundtrip");
        let sock_path = temp.sock_path();
        let listener = UnixListener::bind(&sock_path).expect("bind mock unix socket");

        let server = thread::spawn(move || {
            let profiles_fixture = r#"[{"ID":"prof-1","Name":"work","UserProfile":{"LoginName":"alice@example.com"}}]"#;
            let current_fixture = r#"{"ID":"prof-1","Name":"work"}"#;
            let mut second_fetch = false;

            // Expect 10 requests:
            //   1..=4: first fetch_state (status, prefs, profiles, current)
            //   5:     set_want_running
            //   6:     login_interactive -> 403
            //   7..=10: second fetch_state (status 200, prefs 403, profiles 403, current 404)
            for _ in 0..10 {
                let (mut stream, _) = listener.accept().expect("accept client");
                let (head, body) = read_mock_request(&mut stream);
                let req_line = head.lines().next().unwrap_or("");
                let mut parts = req_line.split_ascii_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");

                match (method, path) {
                    ("GET", "/localapi/v0/status") => {
                        assert!(head.contains("Host: local-tailscaled.sock"));
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                            STATUS_FIXTURE.len(),
                            STATUS_FIXTURE
                        );
                        stream.write_all(resp.as_bytes()).expect("write status");
                    }
                    ("GET", "/localapi/v0/prefs") if !second_fetch => {
                        let chunk = format!(
                            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                            PREFS_FIXTURE.len(),
                            PREFS_FIXTURE
                        );
                        stream.write_all(chunk.as_bytes()).expect("write prefs");
                    }
                    ("GET", "/localapi/v0/prefs") => {
                        stream
                            .write_all(
                                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 13\r\n\r\nAccess denied",
                            )
                            .expect("write 403 prefs");
                    }
                    ("GET", "/localapi/v0/profiles/") if !second_fetch => {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                            profiles_fixture.len(),
                            profiles_fixture
                        );
                        stream.write_all(resp.as_bytes()).expect("write profiles");
                    }
                    ("GET", "/localapi/v0/profiles/") => {
                        stream
                            .write_all(
                                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 13\r\n\r\nAccess denied",
                            )
                            .expect("write 403 profiles");
                    }
                    ("GET", "/localapi/v0/profiles/current") if !second_fetch => {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                            current_fixture.len(),
                            current_fixture
                        );
                        stream
                            .write_all(resp.as_bytes())
                            .expect("write current profile");
                    }
                    ("GET", "/localapi/v0/profiles/current") => {
                        stream
                            .write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\n\r\nnot found",
                            )
                            .expect("write 404 current profile");
                    }
                    ("PATCH", "/localapi/v0/prefs") => {
                        assert_eq!(body, r#"{"WantRunning":true,"WantRunningSet":true}"#);
                        stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                            .expect("write patch prefs");
                    }
                    ("POST", "/localapi/v0/login-interactive") => {
                        second_fetch = true;
                        stream
                            .write_all(
                                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 13\r\n\r\nAccess denied",
                            )
                            .expect("write 403 login");
                    }
                    other => panic!("unexpected LocalAPI request: {other:?}"),
                }
            }
        });

        let state = fetch_state(&sock_path).expect("fetch_state");
        assert!(state.available);
        assert!(!state.operator_required);
        assert_eq!(state.backend_state, TailscaleBackendState::Running);
        assert!(state.want_running);
        assert_eq!(state.self_ipv4.as_deref(), Some("100.64.0.10"));
        assert_eq!(
            state.profiles,
            vec![TailscaleProfile {
                id: "prof-1".to_string(),
                name: "work".to_string(),
                login_name: "alice@example.com".to_string(),
            }]
        );
        assert_eq!(state.current_profile_id.as_deref(), Some("prof-1"));

        set_want_running(&sock_path, true).expect("set_want_running");

        let err = login_interactive(&sock_path).expect_err("login_interactive 403");
        assert!(matches!(err, TailscaleError::PermissionDenied(_)));

        let partial = fetch_state(&sock_path).expect("fetch_state with 403 prefs");
        assert!(partial.available);
        assert!(partial.operator_required);
        assert_eq!(partial.backend_state, TailscaleBackendState::Running);
        assert_eq!(partial.self_ipv4.as_deref(), Some("100.64.0.10"));
        assert!(partial.profiles.is_empty());
        assert_eq!(partial.current_profile_id, None);

        server.join().expect("server thread");

        let missing = temp.dir.join("nonexistent.sock");
        assert!(matches!(fetch_state(&missing), Err(TailscaleError::Unavailable(_))));
    }

    #[test]
    fn parses_profiles_and_current_profile_json() {
        let profiles_json = r#"[
            {"ID":"p1","Name":"work","UserProfile":{"LoginName":"alice@corp.com","DisplayName":"Alice"}},
            {"ID":"p2","Name":"","UserProfile":{"LoginName":"","DisplayName":"Bob"}},
            {"ID":"p3","Name":"minimal","UserProfile":null},
            {"ID":"","Name":"ignored"},
            null
        ]"#;
        let profiles = parse_profiles_json(profiles_json).expect("parse profiles");
        assert_eq!(
            profiles,
            vec![
                TailscaleProfile {
                    id: "p1".to_string(),
                    name: "work".to_string(),
                    login_name: "alice@corp.com".to_string(),
                },
                TailscaleProfile {
                    id: "p2".to_string(),
                    name: String::new(),
                    login_name: "Bob".to_string(),
                },
                TailscaleProfile {
                    id: "p3".to_string(),
                    name: "minimal".to_string(),
                    login_name: String::new(),
                },
            ]
        );

        assert!(parse_profiles_json("null")
            .expect("null profiles")
            .is_empty());
        assert!(matches!(parse_profiles_json("{"), Err(TailscaleError::Parse(_))));

        assert_eq!(
            parse_current_profile_json(r#"{"ID":"p1","Name":"work"}"#).expect("parse current"),
            Some("p1".to_string())
        );
        assert_eq!(parse_current_profile_json(r#"{"ID":""}"#).expect("empty current ID"), None);
        assert_eq!(parse_current_profile_json("null").expect("null current"), None);
        assert_eq!(parse_current_profile_json("{}").expect("empty obj current"), None);
        assert!(matches!(parse_current_profile_json("{"), Err(TailscaleError::Parse(_))));
    }

    #[test]
    fn exit_node_clear_and_prefs_patch_payloads() {
        let temp = TempSocketDir::new("prefs-patches");
        let sock_path = temp.sock_path();
        let listener = UnixListener::bind(&sock_path).expect("bind mock unix socket");

        let server = thread::spawn(move || {
            let mut captured = Vec::with_capacity(8);
            for _ in 0..8 {
                let (mut stream, _) = listener.accept().expect("accept client");
                let (head, body) = read_mock_request(&mut stream);
                let req_line = head.lines().next().unwrap_or("").to_string();
                captured.push((req_line, body));
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                    .expect("write ok");
            }
            captured
        });

        set_exit_node(&sock_path, Some("nExit1")).expect("set_exit_node some");
        set_exit_node(&sock_path, None).expect("set_exit_node none");
        set_exit_node(&sock_path, Some("  ")).expect("set_exit_node blank");
        set_exit_node_allow_lan(&sock_path, true).expect("set_exit_node_allow_lan");
        set_corp_dns(&sock_path, false).expect("set_corp_dns");
        set_route_all(&sock_path, true).expect("set_route_all");
        set_shields_up(&sock_path, true).expect("set_shields_up");
        switch_profile(&sock_path, "prof-2").expect("switch_profile");

        for invalid in ["", "a/b", "a?b", "a#b", "a b", "prof\n2", "prof\0"] {
            assert!(
                matches!(switch_profile(&sock_path, invalid), Err(TailscaleError::Parse(_))),
                "expected Parse error for profile_id {invalid:?}"
            );
        }

        let captured = server.join().expect("server thread");
        assert_eq!(captured.len(), 8);

        // 1. set_exit_node(Some("nExit1"))
        assert!(captured[0]
            .0
            .starts_with("PATCH /localapi/v0/prefs HTTP/1.1"));
        let v0: serde_json::Value = serde_json::from_str(&captured[0].1).unwrap();
        assert_eq!(v0, serde_json::json!({"ExitNodeID": "nExit1", "ExitNodeIDSet": true}));

        // 2 & 3. set_exit_node(None) and blank clear both ExitNodeID and ExitNodeIP
        for idx in [1, 2] {
            assert!(captured[idx]
                .0
                .starts_with("PATCH /localapi/v0/prefs HTTP/1.1"));
            let v: serde_json::Value = serde_json::from_str(&captured[idx].1).unwrap();
            assert_eq!(
                v,
                serde_json::json!({
                    "ExitNodeID": "",
                    "ExitNodeIDSet": true,
                    "ExitNodeIP": "",
                    "ExitNodeIPSet": true,
                })
            );
        }

        // 4. set_exit_node_allow_lan(true)
        let v3: serde_json::Value = serde_json::from_str(&captured[3].1).unwrap();
        assert_eq!(
            v3,
            serde_json::json!({"ExitNodeAllowLANAccess": true, "ExitNodeAllowLANAccessSet": true})
        );

        // 5. set_corp_dns(false)
        let v4: serde_json::Value = serde_json::from_str(&captured[4].1).unwrap();
        assert_eq!(v4, serde_json::json!({"CorpDNS": false, "CorpDNSSet": true}));

        // 6. set_route_all(true)
        let v5: serde_json::Value = serde_json::from_str(&captured[5].1).unwrap();
        assert_eq!(v5, serde_json::json!({"RouteAll": true, "RouteAllSet": true}));

        // 7. set_shields_up(true)
        let v6: serde_json::Value = serde_json::from_str(&captured[6].1).unwrap();
        assert_eq!(v6, serde_json::json!({"ShieldsUp": true, "ShieldsUpSet": true}));

        // 8. switch_profile("prof-2")
        assert!(captured[7]
            .0
            .starts_with("POST /localapi/v0/profiles/prof-2 HTTP/1.1"));
        assert!(captured[7].1.is_empty());
    }

    #[test]
    fn map_io_error_maps_timeout_and_would_block_to_timeout_variant() {
        let timed_out = map_io_error("reading headers", std::io::Error::from(ErrorKind::TimedOut));
        assert!(matches!(timed_out, TailscaleError::Timeout(_)));

        let would_block = map_io_error("reading body", std::io::Error::from(ErrorKind::WouldBlock));
        assert!(matches!(would_block, TailscaleError::Timeout(_)));

        let broken_pipe =
            map_io_error("writing request", std::io::Error::from(ErrorKind::BrokenPipe));
        assert!(matches!(broken_pipe, TailscaleError::Parse(_)));
    }
}
