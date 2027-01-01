use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, DirBuilder, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

use crate::config::CalDavAccountConfig;

pub const CALDAV_REFRESH_INTERVAL_SECS: u64 = 900; // 15 minutes
pub const CALDAV_HTTP_TIMEOUT_SECS: u64 = 10;
pub const CALDAV_MAX_BODY_BYTES: u64 = 2 * 1024 * 1024; // 2 MiB
pub const PASSWORD_CMD_TIMEOUT_SECS: u64 = 5;
pub const PASSWORD_CMD_MAX_BYTES: usize = 4096;

const CALDAV_CACHE_MAX_BYTES: u64 = 16 * 1024 * 1024; // 16 MiB
static CACHE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CalDavCacheFile {
    pub url: String,
    pub label: String,
    /// Map of resource `href` -> `(etag, raw_ics_text)`.
    pub resources: BTreeMap<String, (String, String)>,
}

/// Runs `argv` directly via `Command::new(&argv[0]).args(&argv[1..])` (NEVER `sh -c`),
/// with a 5-second timeout and 4 KiB output cap, returning the trimmed first line (never logged!).
pub fn run_password_cmd(argv: &[String]) -> Result<String, String> {
    run_password_cmd_with_timeout(argv, Duration::from_secs(PASSWORD_CMD_TIMEOUT_SECS))
}

fn run_password_cmd_with_timeout(argv: &[String], timeout: Duration) -> Result<String, String> {
    if argv.is_empty() || argv[0].trim().is_empty() {
        return Err("password-cmd executable must not be empty".to_string());
    }

    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::mem_hygiene::scrub_child_env(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("failed to spawn password-cmd `{}`: {err}", argv[0]))?;

    let stdout_pipe = child.stdout.take();
    let reader_handle = stdout_pipe.map(|pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let mut limited = pipe.take(PASSWORD_CMD_MAX_BYTES as u64);
            let _ = limited.read_to_end(&mut buf);
            let mut inner = limited.into_inner();
            let _ = std::io::copy(&mut inner, &mut std::io::sink());
            buf
        })
    });

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("password-cmd timed out".to_string());
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("failed waiting for password-cmd: {err}"));
            }
        }
    };

    if !status.success() {
        return Err(format!("password-cmd exited with status {status}"));
    }

    let bytes = match reader_handle {
        Some(handle) => handle.join().unwrap_or_default(),
        None => Vec::new(),
    };
    let text = String::from_utf8_lossy(&bytes);
    let first_line = text.split(['\r', '\n']).next().unwrap_or("").trim();
    Ok(first_line.to_string())
}

/// Pure-Rust Base64 encoder for HTTP `Authorization: Basic ...` header.
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = chunk.get(1).copied().unwrap_or(0) as usize;
        let b2 = chunk.get(2).copied().unwrap_or(0) as usize;

        out.push(TABLE[(b0 >> 2) & 0x3f] as char);
        out.push(TABLE[((b0 & 0x03) << 4) | ((b1 >> 4) & 0x0f)] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((b1 & 0x0f) << 2) | ((b2 >> 6) & 0x03)] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[b2 & 0x3f] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn unescape_xml_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp_idx) = rest.find('&') {
        out.push_str(&rest[..amp_idx]);
        let after_amp = &rest[amp_idx + 1..];
        if let Some(semi_idx) = after_amp.find(';') {
            let entity = &after_amp[..semi_idx];
            let decoded_char = match entity {
                "lt" => Some('<'),
                "gt" => Some('>'),
                "amp" => Some('&'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if let Some(dec) = entity.strip_prefix('#') => {
                    dec.parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded_char {
                out.push(ch);
                rest = &after_amp[semi_idx + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}

fn escape_xml_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn local_xml_name(raw_name: &str) -> &str {
    raw_name.rsplit(':').next().unwrap_or(raw_name)
}

fn find_tag_end(xml: &str, start_after_lt: usize) -> Option<usize> {
    let bytes = xml.as_bytes();
    let mut i = start_after_lt;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(i),
            None => {}
        }
        i += 1;
    }
    None
}

enum XmlToken<'a> {
    Start(&'a str),
    End(&'a str),
    Text(&'a str),
    CData(&'a str),
}

fn tokenize_xml(xml: &str) -> Vec<XmlToken<'_>> {
    let mut tokens = Vec::new();
    let mut i = 0usize;
    let len = xml.len();

    while i < len {
        if let Some(rel_lt) = xml[i..].find('<') {
            if rel_lt > 0 {
                tokens.push(XmlToken::Text(&xml[i..i + rel_lt]));
            }
            let lt_pos = i + rel_lt;
            let rest = &xml[lt_pos..];

            if let Some(after_cdata) = rest.strip_prefix("<![CDATA[") {
                if let Some(end_idx) = after_cdata.find("]]>") {
                    tokens.push(XmlToken::CData(&after_cdata[..end_idx]));
                    i = lt_pos + "<![CDATA[".len() + end_idx + "]]>".len();
                } else {
                    tokens.push(XmlToken::CData(after_cdata));
                    break;
                }
            } else if let Some(after_comment) = rest.strip_prefix("<!--") {
                if let Some(end_idx) = after_comment.find("-->") {
                    i = lt_pos + "<!--".len() + end_idx + "-->".len();
                } else {
                    break;
                }
            } else if let Some(after_pi) = rest.strip_prefix("<?") {
                if let Some(end_idx) = after_pi.find("?>") {
                    i = lt_pos + "<?".len() + end_idx + "?>".len();
                } else {
                    break;
                }
            } else if rest.starts_with("<!") {
                if let Some(gt_idx) = find_tag_end(xml, lt_pos + 2) {
                    i = gt_idx + 1;
                } else {
                    break;
                }
            } else if let Some(gt_idx) = find_tag_end(xml, lt_pos + 1) {
                let raw_tag = xml[lt_pos + 1..gt_idx].trim();
                if let Some(end_name) = raw_tag.strip_prefix('/') {
                    let name = end_name.split_whitespace().next().unwrap_or("").trim();
                    if !name.is_empty() {
                        tokens.push(XmlToken::End(local_xml_name(name)));
                    }
                } else if !raw_tag.is_empty() {
                    let self_closing = raw_tag.ends_with('/');
                    let tag_body = raw_tag.strip_suffix('/').unwrap_or(raw_tag).trim();
                    let name = tag_body.split_whitespace().next().unwrap_or("");
                    if !name.is_empty() {
                        let local = local_xml_name(name);
                        tokens.push(XmlToken::Start(local));
                        if self_closing {
                            tokens.push(XmlToken::End(local));
                        }
                    }
                }
                i = gt_idx + 1;
            } else {
                break;
            }
        } else {
            tokens.push(XmlToken::Text(&xml[i..]));
            break;
        }
    }

    tokens
}

fn is_http_2xx(status: &str) -> bool {
    let mut parts = status.split_whitespace();
    let Some(proto) = parts.next() else {
        return true;
    };
    if !proto.to_ascii_uppercase().starts_with("HTTP/") {
        return true;
    }
    parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .is_some_and(|code| (200..300).contains(&code))
}

fn normalize_etag(raw: &str) -> String {
    let trimmed = raw.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed)
        .trim();
    unquoted.to_string()
}

#[derive(Default)]
struct MultistatusResponse {
    href: String,
    etag: String,
    calendar_data: String,
    status_ok: bool,
}

#[derive(Default)]
struct PropstatState {
    etag: String,
    calendar_data: String,
    status: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveField {
    None,
    Href,
    Status,
    GetEtag,
    CalendarData,
}

fn parse_multistatus_responses(xml: &str) -> Vec<MultistatusResponse> {
    let mut out = Vec::new();
    let mut in_response = false;
    let mut in_propstat = false;
    let mut in_prop = false;
    let mut current_resp = MultistatusResponse::default();
    let mut current_propstat = PropstatState::default();
    let mut active = ActiveField::None;
    let mut field_buf = String::new();

    for token in tokenize_xml(xml) {
        match token {
            XmlToken::Start(name) => {
                if name.eq_ignore_ascii_case("response") {
                    in_response = true;
                    in_propstat = false;
                    in_prop = false;
                    active = ActiveField::None;
                    field_buf.clear();
                    current_resp = MultistatusResponse { status_ok: true, ..Default::default() };
                } else if in_response {
                    if name.eq_ignore_ascii_case("propstat") {
                        in_propstat = true;
                        in_prop = false;
                        active = ActiveField::None;
                        field_buf.clear();
                        current_propstat = PropstatState::default();
                    } else if in_propstat && name.eq_ignore_ascii_case("prop") {
                        in_prop = true;
                    } else if !in_prop && name.eq_ignore_ascii_case("href") {
                        active = ActiveField::Href;
                        field_buf.clear();
                    } else if !in_prop && name.eq_ignore_ascii_case("status") {
                        active = ActiveField::Status;
                        field_buf.clear();
                    } else if in_prop && name.eq_ignore_ascii_case("getetag") {
                        active = ActiveField::GetEtag;
                        field_buf.clear();
                    } else if in_prop && name.eq_ignore_ascii_case("calendar-data") {
                        active = ActiveField::CalendarData;
                        field_buf.clear();
                    }
                }
            }
            XmlToken::Text(t) => {
                if active != ActiveField::None {
                    field_buf.push_str(&unescape_xml_entities(t));
                }
            }
            XmlToken::CData(c) => {
                if active != ActiveField::None {
                    field_buf.push_str(c);
                }
            }
            XmlToken::End(name) => {
                if !in_response {
                    continue;
                }
                if name.eq_ignore_ascii_case("response") {
                    if current_resp.status_ok && !current_resp.href.is_empty() {
                        out.push(std::mem::take(&mut current_resp));
                    }
                    in_response = false;
                    in_propstat = false;
                    in_prop = false;
                    active = ActiveField::None;
                    field_buf.clear();
                } else if in_propstat && name.eq_ignore_ascii_case("propstat") {
                    let ok = current_propstat.status.trim().is_empty()
                        || is_http_2xx(&current_propstat.status);
                    if ok {
                        if current_resp.etag.is_empty() && !current_propstat.etag.is_empty() {
                            current_resp.etag = std::mem::take(&mut current_propstat.etag);
                        }
                        if current_resp.calendar_data.is_empty()
                            && !current_propstat.calendar_data.is_empty()
                        {
                            current_resp.calendar_data =
                                std::mem::take(&mut current_propstat.calendar_data);
                        }
                    }
                    in_propstat = false;
                    in_prop = false;
                    active = ActiveField::None;
                    field_buf.clear();
                } else if in_prop && name.eq_ignore_ascii_case("prop") {
                    in_prop = false;
                    active = ActiveField::None;
                } else if active == ActiveField::Href && name.eq_ignore_ascii_case("href") {
                    if current_resp.href.is_empty() {
                        current_resp.href = field_buf.trim().to_string();
                    }
                    active = ActiveField::None;
                    field_buf.clear();
                } else if active == ActiveField::Status && name.eq_ignore_ascii_case("status") {
                    if in_propstat {
                        current_propstat.status = field_buf.trim().to_string();
                    } else if !field_buf.trim().is_empty() && !is_http_2xx(&field_buf) {
                        current_resp.status_ok = false;
                    }
                    active = ActiveField::None;
                    field_buf.clear();
                } else if active == ActiveField::GetEtag && name.eq_ignore_ascii_case("getetag") {
                    let normalized = normalize_etag(&field_buf);
                    if !normalized.is_empty() {
                        current_propstat.etag = normalized;
                    }
                    active = ActiveField::None;
                    field_buf.clear();
                } else if active == ActiveField::CalendarData
                    && name.eq_ignore_ascii_case("calendar-data")
                {
                    if !field_buf.trim().is_empty() {
                        current_propstat.calendar_data = std::mem::take(&mut field_buf);
                    } else {
                        field_buf.clear();
                    }
                    active = ActiveField::None;
                }
            }
        }
    }

    out
}

/// Parses a WebDAV `PROPFIND` XML multistatus response into `(href, etag)` pairs
/// (handling arbitrary XML namespace prefixes, XML entities, and quoted ETags).
pub fn parse_propfind_etags(xml: &str) -> Vec<(String, String)> {
    parse_multistatus_responses(xml)
        .into_iter()
        .filter(|resp| !resp.href.ends_with('/') && !resp.etag.is_empty())
        .map(|resp| (resp.href, resp.etag))
        .collect()
}

/// Parses a WebDAV `REPORT` (`calendar-multiget`) XML multistatus response into `(href, etag, ics_data)` tuples
/// (handling `<![CDATA[...]]>` and XML entity unescaping `&lt;`, `&gt;`, `&amp;`, `&quot;`, `&apos;`).
pub fn parse_report_calendar_data(xml: &str) -> Vec<(String, String, String)> {
    parse_multistatus_responses(xml)
        .into_iter()
        .filter(|resp| !resp.href.ends_with('/') && !resp.calendar_data.trim().is_empty())
        .map(|resp| (resp.href, resp.etag, resp.calendar_data))
        .collect()
}

fn fnv1a_hex(input: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &byte in input.as_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn caldav_cache_path(url: &str) -> Option<PathBuf> {
    let base = if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        PathBuf::from(xdg).join("tema-shell/caldav")
    } else {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|home| PathBuf::from(home).join(".cache/tema-shell/caldav"))?
    };
    Some(base.join(format!("{}.json", fnv1a_hex(url))))
}

/// Loads cached `CalDavCacheFile` from `$XDG_CACHE_HOME/tema-shell/caldav/<fnv1a-hex>.json`
/// (and path-based `load_caldav_cache_from(path: &Path)` for race-free unit tests).
pub fn load_caldav_cache(url: &str) -> Option<CalDavCacheFile> {
    let path = caldav_cache_path(url)?;
    load_caldav_cache_from(&path)
}

pub fn load_caldav_cache_from(path: &Path) -> Option<CalDavCacheFile> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() > CALDAV_CACHE_MAX_BYTES {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str::<CalDavCacheFile>(&text).ok()
}

/// Atomically writes `CalDavCacheFile` with `0o700` dir and `0o600` file mode
/// (and path-based `save_caldav_cache_to(path: &Path, cache: &CalDavCacheFile)` for race-free unit tests).
pub fn save_caldav_cache(cache: &CalDavCacheFile) -> Result<(), String> {
    let Some(path) = caldav_cache_path(&cache.url) else {
        return Err("cannot determine CalDAV cache directory (HOME/XDG_CACHE_HOME unset)".into());
    };
    save_caldav_cache_to(&path, cache)
}

pub fn save_caldav_cache_to(path: &Path, cache: &CalDavCacheFile) -> Result<(), String> {
    let json = serde_json::to_string(cache)
        .map_err(|err| format!("failed to serialize CalDAV cache: {err}"))?;
    let parent = path
        .parent()
        .ok_or_else(|| format!("CalDAV cache path has no parent: {}", path.display()))?;
    if !parent.as_os_str().is_empty() {
        match DirBuilder::new().recursive(true).mode(0o700).create(parent) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(format!(
                    "failed to create CalDAV cache dir {}: {err}",
                    parent.display()
                ));
            }
        }
    }

    let seq = CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".caldav.{}.{seq}.tmp", std::process::id());
    let tmp_path = parent.join(tmp_name);

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp_path)
        .map_err(|err| {
            format!("failed to create temp CalDAV cache {}: {err}", tmp_path.display())
        })?;

    if let Err(err) = file.write_all(json.as_bytes()).and_then(|()| file.flush()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed to write temp CalDAV cache {}: {err}", tmp_path.display()));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed to rename CalDAV cache {}: {err}", path.display()));
    }

    Ok(())
}

fn url_path(url_or_href: &str) -> &str {
    let without_query = url_or_href.split(['?', '#']).next().unwrap_or(url_or_href);
    let after_scheme = without_query
        .strip_prefix("https://")
        .or_else(|| without_query.strip_prefix("http://"));
    match after_scheme {
        Some(rest) => match rest.find('/') {
            Some(idx) => &rest[idx..],
            None => "/",
        },
        None => without_query,
    }
}

fn webdav_request(
    agent: &ureq::Agent,
    method: &str,
    url: &str,
    auth_header: Option<&str>,
    body: String,
) -> Result<String, String> {
    let mut builder = ureq::http::Request::builder()
        .method(method)
        .uri(url)
        .header("Content-Type", "application/xml; charset=utf-8")
        .header("Depth", "1");
    if let Some(auth) = auth_header {
        builder = builder.header("Authorization", auth);
    }
    let req = builder
        .body(body)
        .map_err(|err| format!("failed to build CalDAV {method} request: {err}"))?;
    let mut resp = agent
        .run(req)
        .map_err(|err| format!("CalDAV {method} request failed: {err}"))?;
    resp.body_mut()
        .with_config()
        .limit(CALDAV_MAX_BODY_BYTES)
        .read_to_string()
        .map_err(|err| format!("failed to read CalDAV {method} response body: {err}"))
}

/// Performs an ETag-incremental CalDAV sync (`PROPFIND` Depth: 1 -> diff against `cache.resources`
/// -> `REPORT` `calendar-multiget` only for new/changed `href`s -> prune deleted `href`s -> save `0o600` cache).
/// Uses `account.label` (fallback `"CalDAV"`) for `CalDavCacheFile.label`.
/// Returns `(updated_cache, did_network_transfer)`.
pub fn sync_caldav_account(
    account: &CalDavAccountConfig,
    existing: Option<CalDavCacheFile>,
) -> Result<(CalDavCacheFile, bool), String> {
    let label = account
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("CalDAV")
        .to_string();

    let auth_header = if let Some(ref user) = account.username {
        let password = if account.password_cmd.is_empty() {
            String::new()
        } else {
            run_password_cmd(&account.password_cmd)?
        };
        let creds = format!("{user}:{password}");
        Some(format!("Basic {}", base64_encode(creds.as_bytes())))
    } else {
        None
    };

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(CALDAV_HTTP_TIMEOUT_SECS)))
        .allow_non_standard_methods(true)
        .build()
        .into();

    const PROPFIND_BODY: &str =
        r#"<D:propfind xmlns:D="DAV:"><D:prop><D:getetag/></D:prop></D:propfind>"#;
    let propfind_xml = webdav_request(
        &agent,
        "PROPFIND",
        &account.url,
        auth_header.as_deref(),
        PROPFIND_BODY.to_string(),
    )?;

    let collection_path = url_path(&account.url).trim_end_matches('/');
    let remote_etags: Vec<(String, String)> = parse_propfind_etags(&propfind_xml)
        .into_iter()
        .filter(|(href, _)| url_path(href).trim_end_matches('/') != collection_path)
        .collect();

    let mut resources = existing.map(|c| c.resources).unwrap_or_default();
    let live_hrefs: HashSet<String> = remote_etags.iter().map(|(h, _)| h.clone()).collect();
    resources.retain(|href, _| live_hrefs.contains(href));

    let mut changed_hrefs: Vec<(String, String)> = Vec::new();
    for (href, etag) in &remote_etags {
        let unchanged = resources
            .get(href)
            .is_some_and(|(cached_etag, _)| cached_etag == etag);
        if !unchanged {
            changed_hrefs.push((href.clone(), etag.clone()));
        }
    }

    let did_network_transfer = !changed_hrefs.is_empty();
    if did_network_transfer {
        let mut report_body = String::from(
            r#"<C:calendar-multiget xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><D:prop><D:getetag/><C:calendar-data/></D:prop>"#,
        );
        for (href, _) in &changed_hrefs {
            report_body.push_str("<D:href>");
            report_body.push_str(&escape_xml_text(href));
            report_body.push_str("</D:href>");
        }
        report_body.push_str("</C:calendar-multiget>");

        let report_xml =
            webdav_request(&agent, "REPORT", &account.url, auth_header.as_deref(), report_body)?;

        let propfind_etag_map: HashMap<String, String> = changed_hrefs.into_iter().collect();
        for (href, report_etag, ics_data) in parse_report_calendar_data(&report_xml) {
            let final_etag = if !report_etag.is_empty() {
                report_etag
            } else {
                propfind_etag_map.get(&href).cloned().unwrap_or_default()
            };
            if !final_etag.is_empty() {
                resources.insert(href, (final_etag, ics_data));
            }
        }
    }

    let updated = CalDavCacheFile { url: account.url.clone(), label, resources };
    save_caldav_cache(&updated)?;
    Ok((updated, did_network_transfer))
}

#[cfg(test)]
pub mod tests {
    use std::{
        os::unix::fs::PermissionsExt,
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::*;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_test_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("tema-caldav-{label}-{}-{nanos}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    #[test]
    fn parse_propfind_and_report_multistatus_xml() {
        let propfind_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:" xmlns:cal="urn:ietf:params:xml:ns:caldav">
  <d:response>
    <d:href>/dav/calendars/alice/work/</d:href>
    <d:propstat>
      <d:prop>
        <d:getetag>"collection-tag"</d:getetag>
      </d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
  <d:response>
    <d:href>/dav/calendars/alice/work/standup.ics</d:href>
    <d:propstat>
      <d:prop>
        <d:getetag>&quot;etag-standup-1&quot;</d:getetag>
      </d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
  <ns0:response xmlns:ns0="DAV:">
    <ns0:href>/dav/calendars/alice/work/a&amp;b.ics</ns0:href>
    <ns0:propstat>
      <ns0:prop>
        <ns0:getetag>"etag-ab-2"</ns0:getetag>
      </ns0:prop>
      <ns0:status>HTTP/1.1 200 OK</ns0:status>
    </ns0:propstat>
  </ns0:response>
  <d:response>
    <d:href>/dav/calendars/alice/work/empty-etag.ics</d:href>
    <d:propstat>
      <d:prop>
        <d:getetag>""</d:getetag>
      </d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
  <d:response>
    <d:href>/dav/calendars/alice/work/missing.ics</d:href>
    <d:propstat>
      <d:prop>
        <d:getetag/>
      </d:prop>
      <d:status>HTTP/1.1 404 Not Found</d:status>
    </d:propstat>
  </d:response>
</d:multistatus>"#;

        let etags = parse_propfind_etags(propfind_xml);
        assert_eq!(
            etags,
            vec![
                ("/dav/calendars/alice/work/standup.ics".to_string(), "etag-standup-1".to_string()),
                ("/dav/calendars/alice/work/a&b.ics".to_string(), "etag-ab-2".to_string()),
            ]
        );

        let report_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>/dav/calendars/alice/work/standup.ics</D:href>
    <D:propstat>
      <D:prop>
        <D:getetag>"etag-standup-1"</D:getetag>
        <C:calendar-data>BEGIN:VCALENDAR&#13;&#10;BEGIN:VEVENT&#13;&#10;SUMMARY:R&amp;D &lt;Sync&gt; &quot;Daily&quot; &apos;AM&apos;&#13;&#10;END:VEVENT&#13;&#10;END:VCALENDAR</C:calendar-data>
      </D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
  <response xmlns="DAV:" xmlns:cal="urn:ietf:params:xml:ns:caldav">
    <href>/dav/calendars/alice/work/a&amp;b.ics</href>
    <propstat>
      <prop>
        <getetag>&quot;etag-ab-2&quot;</getetag>
        <cal:calendar-data><![CDATA[BEGIN:VCALENDAR
BEGIN:VEVENT
SUMMARY:Literal &amp; <CDATA>
END:VEVENT
END:VCALENDAR]]></cal:calendar-data>
      </prop>
      <status>HTTP/1.1 200 OK</status>
    </propstat>
  </response>
</D:multistatus>"#;

        let reported = parse_report_calendar_data(report_xml);
        assert_eq!(reported.len(), 2);
        assert_eq!(reported[0].0, "/dav/calendars/alice/work/standup.ics");
        assert_eq!(reported[0].1, "etag-standup-1");
        assert_eq!(
            reported[0].2,
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nSUMMARY:R&D <Sync> \"Daily\" 'AM'\r\nEND:VEVENT\r\nEND:VCALENDAR"
        );
        assert_eq!(reported[1].0, "/dav/calendars/alice/work/a&b.ics");
        assert_eq!(reported[1].1, "etag-ab-2");
        assert_eq!(
            reported[1].2,
            "BEGIN:VCALENDAR\nBEGIN:VEVENT\nSUMMARY:Literal &amp; <CDATA>\nEND:VEVENT\nEND:VCALENDAR"
        );

        assert_eq!(base64_encode(b"alice:s3cr3t"), "YWxpY2U6czNjcjN0");
        assert_eq!(base64_encode(b"ab"), "YWI=");
        assert_eq!(base64_encode(b"a"), "YQ==");
        assert_eq!(base64_encode(b""), "");
    }

    #[test]
    fn run_password_cmd_reads_stdout_and_enforces_timeout() {
        let out = run_password_cmd(&[
            "printf".to_string(),
            "first-line-secret\nsecond-line-ignored\n".to_string(),
        ])
        .expect("printf should succeed");
        assert_eq!(out, "first-line-secret");

        assert!(run_password_cmd(&[]).is_err());
        assert!(run_password_cmd(&["   ".to_string()]).is_err());
        assert!(run_password_cmd(&["false".to_string()]).is_err());

        let err = run_password_cmd_with_timeout(
            &["sleep".to_string(), "5".to_string()],
            Duration::from_millis(100),
        )
        .expect_err("sleeping command should time out");
        assert!(err.contains("timed out"), "unexpected error: {err}");
    }

    #[test]
    fn caldav_cache_atomic_roundtrip_sets_0600_mode() {
        let dir = unique_test_dir("cache");
        let cache_dir = dir.join("nested/caldav");
        let cache_path = cache_dir.join("test-account.json");

        let mut resources = BTreeMap::new();
        resources.insert(
            "/dav/work/ev1.ics".to_string(),
            ("etag-1".to_string(), "BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n".to_string()),
        );
        let cache = CalDavCacheFile {
            url: "https://cal.example.com/dav/work/".to_string(),
            label: "Work".to_string(),
            resources,
        };

        save_caldav_cache_to(&cache_path, &cache).expect("save cache");
        let loaded = load_caldav_cache_from(&cache_path).expect("load saved cache");
        assert_eq!(loaded, cache);

        let dir_mode = fs::metadata(&cache_dir)
            .expect("cache dir metadata")
            .permissions()
            .mode()
            & 0o777;
        let file_mode = fs::metadata(&cache_path)
            .expect("cache file metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);

        let _ = fs::remove_dir_all(&dir);
    }
}
