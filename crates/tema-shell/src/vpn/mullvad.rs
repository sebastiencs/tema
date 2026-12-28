use std::{collections::HashSet, time::Duration};

use serde_json::Value;

use {
    super::{MullvadConnectionState, MullvadCountry, MullvadQuantumMode, MullvadState},
    crate::network::run_command_with_timeout,
};

const VERSION_TIMEOUT: Duration = Duration::from_secs(2);
const QUERY_TIMEOUT: Duration = Duration::from_secs(4);
const MUTATION_TIMEOUT: Duration = Duration::from_secs(4);

fn is_binary_missing_err(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("no such file") || lower.contains("not found") || lower.contains("os error 2")
}

/// Query current Mullvad CLI availability, connection state, relays, lockdown mode, and
/// quantum-resistant tunnel setting.
pub fn fetch_state() -> MullvadState {
    match run_command_with_timeout("mullvad", &["version"], VERSION_TIMEOUT) {
        Ok((true, _, _)) => {}
        Ok((false, out, err)) => {
            return MullvadState {
                installed: true,
                last_error: Some(format_cli_failure(&["version"], &out, &err)),
                ..Default::default()
            };
        }
        Err(err) if is_binary_missing_err(&err) => return MullvadState::default(),
        Err(err) => {
            return MullvadState { installed: true, last_error: Some(err), ..Default::default() };
        }
    }

    let mut state = MullvadState { installed: true, ..Default::default() };

    match run_command_with_timeout("mullvad", &["status", "--json"], QUERY_TIMEOUT) {
        Ok((true, out, _)) => {
            if let Some((conn_state, detail)) = parse_status_json(&out) {
                state.state = conn_state;
                if conn_state == MullvadConnectionState::Blocked {
                    state.blocked_reason = detail;
                } else {
                    state.relay_location = detail;
                }
            } else {
                query_status_text(&mut state);
            }
        }
        Ok((false, _, _)) => query_status_text(&mut state),
        Err(err) => state.last_error = Some(err),
    }

    if state.last_error.is_some() {
        return state;
    }

    if let Ok((true, out, _)) =
        run_command_with_timeout("mullvad", &["relay", "list"], QUERY_TIMEOUT)
    {
        state.countries = parse_relay_list(&out);
    }

    if let Ok((true, out, _)) =
        run_command_with_timeout("mullvad", &["relay", "get"], QUERY_TIMEOUT)
    {
        state.selected_country = parse_relay_get(&out);
    }

    if let Ok((true, out, _)) =
        run_command_with_timeout("mullvad", &["lockdown-mode", "get"], QUERY_TIMEOUT)
    {
        state.lockdown_mode = parse_lockdown_get(&out);
    }

    if let Ok((true, out, _)) =
        run_command_with_timeout("mullvad", &["tunnel", "get"], QUERY_TIMEOUT)
    {
        state.quantum_resistant = parse_quantum_get(&out);
    }

    state
}

fn query_status_text(state: &mut MullvadState) {
    match run_command_with_timeout("mullvad", &["status"], QUERY_TIMEOUT) {
        Ok((true, out, _)) => {
            let (conn_state, detail) = parse_status_text(&out);
            state.state = conn_state;
            if conn_state == MullvadConnectionState::Blocked {
                state.blocked_reason = detail;
            } else {
                state.relay_location = detail;
            }
        }
        Ok((false, out, err)) => {
            state.last_error = Some(format_cli_failure(&["status"], &out, &err));
        }
        Err(err) => {
            state.last_error = Some(err);
        }
    }
}

/// Connect to Mullvad VPN.
pub fn connect() -> Result<(), String> {
    run_mullvad(&["connect"], MUTATION_TIMEOUT).map(|_| ())
}

/// Disconnect from Mullvad VPN.
pub fn disconnect() -> Result<(), String> {
    run_mullvad(&["disconnect"], MUTATION_TIMEOUT).map(|_| ())
}

/// Set the Mullvad relay country constraint by ISO 2-letter code (e.g. `"se"`).
pub fn set_country(country_code: &str) -> Result<(), String> {
    let code = country_code.trim();
    if code.is_empty() {
        return Err("Mullvad country code cannot be empty".to_string());
    }
    run_mullvad(&["relay", "set", "location", code], MUTATION_TIMEOUT).map(|_| ())
}

/// Enable or disable Mullvad Lockdown Mode (kill switch when disconnected).
pub fn set_lockdown(enabled: bool) -> Result<(), String> {
    let arg = if enabled { "on" } else { "off" };
    run_mullvad(&["lockdown-mode", "set", arg], MUTATION_TIMEOUT).map(|_| ())
}

/// Configure WireGuard quantum-resistant tunnel mode, falling back to the legacy
/// `tunnel set wireguard --quantum-resistant` subcommand when the newer flag position fails.
pub fn set_quantum(mode: MullvadQuantumMode) -> Result<(), String> {
    let arg = mode.cli_arg();
    let primary = ["tunnel", "set", "--quantum-resistant", arg];
    match run_command_with_timeout("mullvad", &primary, MUTATION_TIMEOUT) {
        Ok((true, _, _)) => Ok(()),
        Ok((false, primary_out, primary_err)) => {
            let fallback = ["tunnel", "set", "wireguard", "--quantum-resistant", arg];
            match run_command_with_timeout("mullvad", &fallback, MUTATION_TIMEOUT) {
                Ok((true, _, _)) => Ok(()),
                Ok((false, out, err)) => {
                    let msg = if !err.trim().is_empty() || !out.trim().is_empty() {
                        format_cli_failure(&fallback, &out, &err)
                    } else {
                        format_cli_failure(&primary, &primary_out, &primary_err)
                    };
                    Err(msg)
                }
                Err(err) => Err(err),
            }
        }
        Err(err) => Err(err),
    }
}

fn run_mullvad(args: &[&str], timeout: Duration) -> Result<String, String> {
    let (ok, out, err) = run_command_with_timeout("mullvad", args, timeout)?;
    if ok {
        Ok(out)
    } else {
        Err(format_cli_failure(args, &out, &err))
    }
}

fn format_cli_failure(args: &[&str], stdout: &str, stderr: &str) -> String {
    if !stderr.trim().is_empty() {
        stderr.trim().to_string()
    } else if !stdout.trim().is_empty() {
        stdout.trim().to_string()
    } else {
        format!("mullvad {} failed", args.join(" "))
    }
}

/// Parse `mullvad status --json` output into `(state, relay_location)`.
pub fn parse_status_json(raw: &str) -> Option<(MullvadConnectionState, Option<String>)> {
    let val: Value = serde_json::from_str(raw).ok()?;
    let state_val = val.get("state")?;
    let conn_state = match state_val {
        Value::String(s) => parse_state_keyword(s)?,
        Value::Object(map) => {
            if map.contains_key("connected") {
                MullvadConnectionState::Connected
            } else if map.contains_key("connecting") {
                MullvadConnectionState::Connecting
            } else if map.contains_key("disconnected") {
                MullvadConnectionState::Disconnected
            } else if map.contains_key("disconnecting") {
                MullvadConnectionState::Disconnecting
            } else if map.contains_key("blocked") || map.contains_key("error") {
                MullvadConnectionState::Blocked
            } else {
                return None;
            }
        }
        _ => return None,
    };

    if conn_state == MullvadConnectionState::Blocked {
        return Some((conn_state, extract_blocked_reason_json(&val, state_val)));
    }

    if !matches!(conn_state, MullvadConnectionState::Connected | MullvadConnectionState::Connecting)
    {
        return Some((conn_state, None));
    }

    let details = val.get("details");
    let location = details
        .and_then(|d| d.get("location"))
        .or_else(|| val.get("location"));

    let hostname = location
        .and_then(|l| l.get("hostname"))
        .and_then(Value::as_str)
        .or_else(|| details.and_then(|d| d.get("relay")).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let city = location
        .and_then(|l| l.get("city"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let country = location
        .and_then(|l| l.get("country"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let place = match (city, country) {
        (Some(city), Some(country)) => Some(format!("{city}, {country}")),
        (None, Some(country)) => Some(country.to_string()),
        (Some(city), None) => Some(city.to_string()),
        (None, None) => None,
    };

    let relay_location = format_relay_and_place(hostname, place.as_deref());
    Some((conn_state, relay_location))
}

fn non_empty_json_str(val: Option<&Value>) -> Option<String> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn extract_blocked_reason_json(val: &Value, state_val: &Value) -> Option<String> {
    if let Value::Object(map) = state_val {
        for key in ["blocked", "error"] {
            if let Some(inner) = map.get(key) {
                if let Some(s) = non_empty_json_str(Some(inner)) {
                    return Some(s);
                }
                if let Value::Object(inner_map) = inner {
                    for field in ["reason", "details", "message"] {
                        if let Some(s) = non_empty_json_str(inner_map.get(field)) {
                            return Some(s);
                        }
                    }
                }
            }
        }
    }

    if let Some(details) = val.get("details") {
        if let Some(s) = non_empty_json_str(Some(details)) {
            return Some(s);
        }
        if let Value::Object(details_map) = details {
            for field in ["reason", "details", "message"] {
                if let Some(s) = non_empty_json_str(details_map.get(field)) {
                    return Some(s);
                }
            }
        }
    }

    non_empty_json_str(val.get("reason"))
}

fn parse_state_keyword(raw: &str) -> Option<MullvadConnectionState> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "connected" => Some(MullvadConnectionState::Connected),
        "connecting" => Some(MullvadConnectionState::Connecting),
        "disconnected" => Some(MullvadConnectionState::Disconnected),
        "disconnecting" => Some(MullvadConnectionState::Disconnecting),
        "blocked" | "error" => Some(MullvadConnectionState::Blocked),
        _ => None,
    }
}

fn format_relay_and_place(relay: Option<&str>, place: Option<&str>) -> Option<String> {
    match (relay, place) {
        (Some(r), Some(p)) => Some(format!("{r} · {p}")),
        (Some(r), None) => Some(r.to_string()),
        (None, Some(p)) => Some(p.to_string()),
        (None, None) => None,
    }
}

/// Parse plain-text `mullvad status` output into `(state, relay_location)`.
pub fn parse_status_text(raw: &str) -> (MullvadConnectionState, Option<String>) {
    let mut lines = raw.lines().map(str::trim).filter(|l| !l.is_empty());
    let Some(first_line) = lines.next() else {
        return (MullvadConnectionState::Disconnected, None);
    };

    let lower = first_line.to_ascii_lowercase();
    let conn_state = if lower.starts_with("disconnecting") {
        MullvadConnectionState::Disconnecting
    } else if lower.starts_with("disconnected") {
        MullvadConnectionState::Disconnected
    } else if lower.starts_with("connecting") {
        MullvadConnectionState::Connecting
    } else if lower.starts_with("connected") {
        MullvadConnectionState::Connected
    } else if lower.starts_with("blocked") || lower.starts_with("error") {
        MullvadConnectionState::Blocked
    } else {
        MullvadConnectionState::Disconnected
    };

    if conn_state == MullvadConnectionState::Blocked {
        let reason = first_line
            .split_once(':')
            .map(|(_, rest)| rest.trim())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        return (conn_state, reason);
    }

    if !matches!(conn_state, MullvadConnectionState::Connected | MullvadConnectionState::Connecting)
    {
        return (conn_state, None);
    }

    // Legacy single-line format: "Connected to se-got-wg-001 in Gothenburg, Sweden"
    if let Some((_, after_to)) = first_line.split_once(" to ") {
        let rest = after_to.trim().trim_end_matches('.').trim();
        if let Some((relay, place)) = rest.split_once(" in ") {
            let relay = relay.trim();
            let place = place.trim();
            return (
                conn_state,
                format_relay_and_place(
                    (!relay.is_empty()).then_some(relay),
                    (!place.is_empty()).then_some(place),
                ),
            );
        }
        if !rest.is_empty() {
            return (conn_state, Some(rest.to_string()));
        }
    }

    // Multi-line format: "Relay: <host>" and "Visible location: <country, city>. IPv4: ..."
    let mut relay: Option<&str> = None;
    let mut visible_loc: Option<&str> = None;
    for line in raw.lines().map(str::trim) {
        if let Some((k, v)) = line.split_once(':') {
            let k_lower = k.trim().to_ascii_lowercase();
            let v = v.trim();
            if k_lower == "relay" && !v.is_empty() {
                relay = Some(v);
            } else if k_lower == "visible location" && !v.is_empty() {
                let loc = v
                    .split(". IPv4:")
                    .next()
                    .unwrap_or(v)
                    .split(". IPv6:")
                    .next()
                    .unwrap_or(v)
                    .trim_end_matches('.')
                    .trim();
                if !loc.is_empty() {
                    visible_loc = Some(loc);
                }
            }
        }
    }

    (conn_state, format_relay_and_place(relay, visible_loc))
}

/// Parse `mullvad relay list` top-level country headers (`Sweden (se)`) sorted by name.
pub fn parse_relay_list(raw: &str) -> Vec<MullvadCountry> {
    let mut seen = HashSet::new();
    let mut countries = Vec::new();

    for line in raw.lines() {
        if line.is_empty() || line.starts_with(char::is_whitespace) {
            continue;
        }
        let trimmed = line.trim().trim_end_matches(':').trim();
        let Some(open) = trimmed.rfind('(') else {
            continue;
        };
        if !trimmed.ends_with(')') {
            continue;
        }
        let name = trimmed[..open].trim();
        let code = trimmed[open + 1..trimmed.len() - 1]
            .trim()
            .to_ascii_lowercase();
        if name.is_empty() || code.len() != 2 || !code.chars().all(|c| c.is_ascii_alphabetic()) {
            continue;
        }
        if seen.insert(code.clone()) {
            countries.push(MullvadCountry { code, name: name.to_string() });
        }
    }

    countries.sort_by(|a, b| a.name.cmp(&b.name));
    countries
}

/// Parse `mullvad relay get` output and extract the 2-letter selected country code if set.
pub fn parse_relay_get(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let trimmed = line.trim();
        let Some((key, val)) = trimmed.split_once(':') else {
            continue;
        };
        let key_lower = key.trim().to_ascii_lowercase();
        if key_lower != "location" && key_lower != "country" {
            continue;
        }
        let val = val.trim();
        if val.is_empty() || val.eq_ignore_ascii_case("any") {
            return None;
        }
        let first = val
            .split("->")
            .next()
            .unwrap_or(val)
            .split(',')
            .next()
            .unwrap_or(val)
            .trim();
        if let (Some(open), Some(close)) = (first.rfind('('), first.rfind(')')) {
            if open < close {
                let code = first[open + 1..close].trim();
                if code.len() == 2 && code.chars().all(|c| c.is_ascii_alphabetic()) {
                    return Some(code.to_ascii_lowercase());
                }
            }
        }
        if first.len() == 2 && first.chars().all(|c| c.is_ascii_alphabetic()) {
            return Some(first.to_ascii_lowercase());
        }
        if let Some((prefix, _)) = first.split_once('-') {
            if prefix.len() == 2 && prefix.chars().all(|c| c.is_ascii_alphabetic()) {
                return Some(prefix.to_ascii_lowercase());
            }
        }
    }
    None
}

/// Parse `mullvad lockdown-mode get` output (`block` / `on` -> `true`).
pub fn parse_lockdown_get(raw: &str) -> bool {
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val = trimmed
            .split_once(':')
            .map(|(_, v)| v.trim())
            .unwrap_or(trimmed)
            .to_ascii_lowercase();
        let token = val.split_whitespace().next().unwrap_or("");
        match token {
            "block" | "on" | "enabled" | "true" => return true,
            "ignore" | "off" | "disabled" | "false" => return false,
            _ => {}
        }
    }
    false
}

/// Parse `mullvad tunnel get` output for the WireGuard quantum-resistant tunnel mode.
pub fn parse_quantum_get(raw: &str) -> MullvadQuantumMode {
    for line in raw.lines() {
        let trimmed = line.trim();
        if !trimmed.to_ascii_lowercase().contains("quantum") {
            continue;
        }
        if let Some((_, val)) = trimmed.split_once(':') {
            match val.trim().to_ascii_lowercase().as_str() {
                "on" | "yes" | "true" => return MullvadQuantumMode::On,
                "off" | "no" | "false" => return MullvadQuantumMode::Off,
                "auto" | "automatic" => return MullvadQuantumMode::Auto,
                _ => {}
            }
        }
    }

    match raw.trim().to_ascii_lowercase().as_str() {
        "on" => MullvadQuantumMode::On,
        "off" => MullvadQuantumMode::Off,
        _ => MullvadQuantumMode::Auto,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_status_json_text_relays_lockdown_and_quantum() {
        let connected_json = r#"{
            "state": "connected",
            "details": {
                "location": {
                    "country": "Sweden",
                    "city": "Gothenburg",
                    "hostname": "se-got-wg-001"
                }
            }
        }"#;
        assert_eq!(
            parse_status_json(connected_json),
            Some((
                MullvadConnectionState::Connected,
                Some("se-got-wg-001 · Gothenburg, Sweden".to_string())
            ))
        );

        let disconnected_json = r#"{
            "state": "disconnected",
            "details": {
                "location": {
                    "country": "France",
                    "city": "Paris",
                    "hostname": null
                }
            }
        }"#;
        assert_eq!(
            parse_status_json(disconnected_json),
            Some((MullvadConnectionState::Disconnected, None))
        );
        assert_eq!(parse_status_json("not json"), None);

        assert_eq!(
            parse_status_text("Connected to se-got-wg-001 in Gothenburg, Sweden"),
            (
                MullvadConnectionState::Connected,
                Some("se-got-wg-001 · Gothenburg, Sweden".to_string())
            )
        );
        assert_eq!(
            parse_status_text(
                "Connecting\n\nRelay:               de-fra-wg-002\nVisible location:    Germany, Frankfurt am Main. IPv4: 185.213.155.1\n"
            ),
            (
                MullvadConnectionState::Connecting,
                Some("de-fra-wg-002 · Germany, Frankfurt am Main".to_string())
            )
        );
        assert_eq!(
            parse_status_text(
                "Disconnected\n\nVisible location:    France, Paris. IPv4: 1.2.3.4\n"
            ),
            (MullvadConnectionState::Disconnected, None)
        );
        assert_eq!(
            parse_status_text("Blocked: Failure to configure tunnel"),
            (MullvadConnectionState::Blocked, Some("Failure to configure tunnel".to_string()))
        );

        let relay_list = "\
Sweden (se)
\tGothenburg (got)
\t\tse-got-wg-001 (185.213.154.68) - WireGuard
Germany (de)
\tFrankfurt (fra)
\t\tde-fra-wg-002 (185.213.155.1) - WireGuard
Australia (au)
\tSydney (syd)
";
        assert_eq!(
            parse_relay_list(relay_list),
            vec![
                MullvadCountry { code: "au".to_string(), name: "Australia".to_string() },
                MullvadCountry { code: "de".to_string(), name: "Germany".to_string() },
                MullvadCountry { code: "se".to_string(), name: "Sweden".to_string() },
            ]
        );

        assert_eq!(
            parse_relay_get("Current constraints:\n\tLocation: se\n"),
            Some("se".to_string())
        );
        assert_eq!(
            parse_relay_get("Relay constraints:\n\tCountry: Sweden (se)\n"),
            Some("se".to_string())
        );
        assert_eq!(parse_relay_get("Relay constraints:\n\tLocation: any\n"), None);

        assert!(parse_lockdown_get("Lockdown mode: block\n"));
        assert!(parse_lockdown_get("on"));
        assert!(!parse_lockdown_get("Lockdown mode: ignore\n"));
        assert!(!parse_lockdown_get("off"));

        let tunnel_get_on = "\
Tunnel options:
\tOpenVPN:
\t\tMSS fix: any
\tWireGuard:
\t\tMTU: any
\t\tQuantum-resistant tunnel: on
";
        assert_eq!(parse_quantum_get(tunnel_get_on), MullvadQuantumMode::On);
        assert_eq!(parse_quantum_get("Quantum resistance: off"), MullvadQuantumMode::Off);
        assert_eq!(parse_quantum_get("Quantum-resistant tunnel: auto"), MullvadQuantumMode::Auto);
    }

    #[test]
    fn parse_status_text_preserves_blocked_reason() {
        assert_eq!(
            parse_status_text("Blocked: Failure to configure tunnel"),
            (MullvadConnectionState::Blocked, Some("Failure to configure tunnel".to_string()))
        );
        assert_eq!(parse_status_text("Blocked:   "), (MullvadConnectionState::Blocked, None));
        assert_eq!(parse_status_text("Blocked"), (MullvadConnectionState::Blocked, None));
        assert_eq!(
            parse_status_json(r#"{"state":"blocked","details":{"reason":"Firewall active"}}"#),
            Some((MullvadConnectionState::Blocked, Some("Firewall active".to_string())))
        );
        assert_eq!(
            parse_status_json(r#"{"state":{"error":{"reason":"Daemon error"}}}"#),
            Some((MullvadConnectionState::Blocked, Some("Daemon error".to_string())))
        );
        assert!(is_binary_missing_err(
            "failed to run mullvad: No such file or directory (os error 2)"
        ));
        assert!(!is_binary_missing_err("command timed out after 2s"));
    }
}
