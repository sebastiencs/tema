use std::time::Duration;

use crate::network::run_command_with_timeout;

use super::{WarpConnectionState, WarpMode, WarpState};

const VERSION_TIMEOUT: Duration = Duration::from_secs(2);
const CMD_TIMEOUT: Duration = Duration::from_secs(4);

fn strip_prefix_ascii_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn first_non_empty(primary: &str, secondary: &str, fallback: &str) -> String {
    let p = primary.trim();
    if !p.is_empty() {
        return p.to_string();
    }
    let s = secondary.trim();
    if !s.is_empty() {
        return s.to_string();
    }
    fallback.to_string()
}

/// Parses `warp-cli status` output into `(WarpConnectionState, Option<detail>)`.
pub fn parse_status_output(output: &str) -> (WarpConnectionState, Option<String>) {
    let mut status_text: Option<&str> = None;
    let mut reason: Option<String> = None;

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = strip_prefix_ascii_ci(line, "Status update:") {
            let val = rest.trim();
            if !val.is_empty() {
                status_text = Some(val);
            }
        } else if let Some(rest) = strip_prefix_ascii_ci(line, "Reason:") {
            let val = rest.trim();
            if !val.is_empty() {
                reason = Some(val.to_string());
            }
        } else if status_text.is_none() {
            status_text = Some(line);
        }
    }

    let Some(text) = status_text else {
        return (WarpConnectionState::Disconnected, reason);
    };

    let lower = text.to_ascii_lowercase();
    let state = if lower.contains("disconnecting") {
        WarpConnectionState::Disconnecting
    } else if lower.contains("disconnected") {
        WarpConnectionState::Disconnected
    } else if lower.contains("connecting") {
        WarpConnectionState::Connecting
    } else if lower.contains("connected") {
        WarpConnectionState::Connected
    } else if lower.contains("unable")
        || lower.contains("error")
        || lower.contains("fail")
        || lower.contains("registration missing")
    {
        WarpConnectionState::Error
    } else {
        WarpConnectionState::Disconnected
    };

    let detail = reason.or_else(|| {
        if state == WarpConnectionState::Error {
            Some(text.to_string())
        } else {
            None
        }
    });

    (state, detail)
}

/// Parses `warp-cli settings` output to extract the active `Mode:` setting.
/// Maps `DoT` to `WarpMode::Doh` and `WarpWithDoT` to `WarpMode::WarpWithDoh`.
pub fn parse_settings_mode(output: &str) -> WarpMode {
    for raw_line in output.lines() {
        let mut line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('(') {
            if let Some(idx) = line.find(')') {
                line = line[idx + 1..].trim();
            }
        }
        let Some(rest) = strip_prefix_ascii_ci(line, "Mode:") else {
            continue;
        };
        let normalized: String = rest
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .flat_map(|c| c.to_lowercase())
            .collect();
        return match normalized.as_str() {
            "warp" => WarpMode::Warp,
            "doh" | "dot" => WarpMode::Doh,
            "warpwithdoh" | "warp+doh" | "warpwithdot" | "warp+dot" => WarpMode::WarpWithDoh,
            _ => WarpMode::Warp,
        };
    }
    WarpMode::Warp
}

/// Probes `warp-cli --version` and, when installed, queries `warp-cli status` and `warp-cli settings`.
pub fn fetch_state() -> WarpState {
    match run_command_with_timeout("warp-cli", &["--version"], VERSION_TIMEOUT) {
        Ok((true, _, _)) => {}
        Ok((false, _, _)) | Err(_) => return WarpState::default(),
    }

    let mut state = WarpState { installed: true, ..Default::default() };

    match run_command_with_timeout("warp-cli", &["status"], CMD_TIMEOUT) {
        Ok((true, out, _)) => {
            let (conn_state, detail) = parse_status_output(&out);
            state.state = conn_state;
            state.status_detail = detail;
        }
        Ok((false, out, err)) => {
            state.state = WarpConnectionState::Error;
            state.last_error = Some(first_non_empty(&err, &out, "warp-cli status failed"));
            return state;
        }
        Err(err) => {
            state.state = WarpConnectionState::Error;
            state.last_error = Some(err);
            return state;
        }
    }

    match run_command_with_timeout("warp-cli", &["settings"], CMD_TIMEOUT) {
        Ok((true, out, _)) => {
            state.mode = parse_settings_mode(&out);
        }
        Ok((false, out, err)) => {
            if state.last_error.is_none() {
                state.last_error = Some(first_non_empty(&err, &out, "warp-cli settings failed"));
            }
        }
        Err(err) => {
            if state.last_error.is_none() {
                state.last_error = Some(err);
            }
        }
    }

    state
}

fn run_simple(args: &[&str], fallback_err: &str) -> Result<(), String> {
    match run_command_with_timeout("warp-cli", args, CMD_TIMEOUT)? {
        (true, _, _) => Ok(()),
        (false, out, err) => Err(first_non_empty(&err, &out, fallback_err)),
    }
}

/// Connects Cloudflare WARP via `warp-cli connect`.
pub fn connect() -> Result<(), String> {
    run_simple(&["connect"], "warp-cli connect failed")
}

/// Disconnects Cloudflare WARP via `warp-cli disconnect`.
pub fn disconnect() -> Result<(), String> {
    run_simple(&["disconnect"], "warp-cli disconnect failed")
}

/// Sets the Cloudflare WARP mode via `warp-cli mode <arg>`, falling back to `warp-cli set-mode <arg>`
/// if the primary invocation exits non-zero.
pub fn set_mode(mode: WarpMode) -> Result<(), String> {
    let arg = mode.cli_arg();
    match run_command_with_timeout("warp-cli", &["mode", arg], CMD_TIMEOUT)? {
        (true, _, _) => Ok(()),
        (false, out, err) => {
            match run_command_with_timeout("warp-cli", &["set-mode", arg], CMD_TIMEOUT)? {
                (true, _, _) => Ok(()),
                (false, fb_out, fb_err) => {
                    let primary = first_non_empty(&fb_err, &fb_out, "");
                    if !primary.is_empty() {
                        Err(primary)
                    } else {
                        Err(first_non_empty(&err, &out, "warp-cli mode failed"))
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_warp_status_and_settings_modes() {
        assert_eq!(
            parse_status_output("Status update: Connected\nSuccess\n"),
            (WarpConnectionState::Connected, None)
        );
        assert_eq!(
            parse_status_output("Status update: Connecting\n"),
            (WarpConnectionState::Connecting, None)
        );
        assert_eq!(
            parse_status_output("Status update: Disconnected\n"),
            (WarpConnectionState::Disconnected, None)
        );
        assert_eq!(
            parse_status_output("Status update: Disconnected\nReason: Manual Disconnection\n"),
            (WarpConnectionState::Disconnected, Some("Manual Disconnection".to_string()))
        );
        assert_eq!(
            parse_status_output("Status update: Unable\nReason: Registration Missing\n"),
            (WarpConnectionState::Error, Some("Registration Missing".to_string()))
        );
        assert_eq!(
            parse_status_output("Status update: Unable to connect\n"),
            (WarpConnectionState::Error, Some("Unable to connect".to_string()))
        );
        assert_eq!(parse_status_output(""), (WarpConnectionState::Disconnected, None));

        assert_eq!(
            parse_settings_mode("(Default)\tAlways On:\tfalse\n(Default)\tMode:\tWarp\n"),
            WarpMode::Warp
        );
        assert_eq!(parse_settings_mode("Mode: DoH\n"), WarpMode::Doh);
        assert_eq!(parse_settings_mode("(Custom) Mode: WarpWithDoH\n"), WarpMode::WarpWithDoh);
        assert_eq!(parse_settings_mode("Mode: DoT\n"), WarpMode::Doh);
        assert_eq!(parse_settings_mode("Mode: WarpWithDoT\n"), WarpMode::WarpWithDoh);
        assert_eq!(parse_settings_mode("Mode: warp+doh\n"), WarpMode::WarpWithDoh);
        assert_eq!(parse_settings_mode("Fallback mode: DoH\n"), WarpMode::Warp);
        assert_eq!(parse_settings_mode(""), WarpMode::Warp);

        assert_eq!(WarpConnectionState::Disconnected.label(), "Disconnected");
        assert_eq!(WarpConnectionState::Connecting.label(), "Connecting");
        assert_eq!(WarpConnectionState::Connected.label(), "Connected");
        assert_eq!(WarpConnectionState::Disconnecting.label(), "Disconnecting");
        assert_eq!(WarpConnectionState::Error.label(), "Error");

        assert_eq!(WarpMode::Warp.cli_arg(), "warp");
        assert_eq!(WarpMode::Doh.cli_arg(), "doh");
        assert_eq!(WarpMode::WarpWithDoh.cli_arg(), "warp+doh");
    }

    #[test]
    fn parse_status_output_distinguishes_disconnecting_from_connecting() {
        assert_eq!(
            parse_status_output("Status update: Disconnecting\n"),
            (WarpConnectionState::Disconnecting, None)
        );
        assert_eq!(
            parse_status_output("Status update: Disconnecting\nReason: User request\n"),
            (WarpConnectionState::Disconnecting, Some("User request".to_string()))
        );
        assert_eq!(
            parse_status_output("Status update: Connecting\n"),
            (WarpConnectionState::Connecting, None)
        );
    }
}
