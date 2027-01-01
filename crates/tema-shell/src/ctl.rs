use std::{
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::Shutdown,
    os::unix::{
        fs::PermissionsExt,
        io::{AsRawFd, BorrowedFd, RawFd},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    time::Duration,
};

use {
    nix::{
        errno::Errno,
        poll::{poll, PollFd, PollFlags, PollTimeout},
    },
    serde::{Deserialize, Serialize},
};

use crate::screenshot::ScreenshotMode;

const MAX_REQUEST_LINE_BYTES: u64 = 4096;
const MAX_STREAM_LINE_BYTES: usize = 64 * 1024;
const MAX_LOCK_NOTIFICATION_SUBSCRIBERS: usize = 8;
const SERVER_IO_TIMEOUT: Duration = Duration::from_millis(200);
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LauncherMode {
    #[default]
    All,
    Apps,
    Windows,
    Calc,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LockNotificationItem {
    pub app_name: String,
    pub summary: String,
    pub body: Option<String>,
    pub urgency: u8,
    pub age_secs: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BrightnessCtlAction {
    Get,
    Set { percent: u8 },
    Up { step: u8 },
    Down { step: u8 },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BrightnessDisplayReply {
    pub output: String,
    pub percent: u8,
    pub kind: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum OsdTriggerKind {
    Volume { percent: u8, muted: bool },
    MicMute { muted: bool },
    Brightness { percent: u8 },
    Custom { label: String, progress: Option<u8> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RecordCtlAction {
    Start,
    Stop,
    Toggle,
    Status,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "kebab-case")]
pub enum CtlRequest {
    Reload,
    ToggleAudio,
    ToggleCalendar,
    ToggleControlCenter,
    ToggleDnd,
    ToggleStats,
    ToggleDebugHud,
    ToggleClipboard,
    ToggleEmoji,
    ToggleLauncher {
        #[serde(default)]
        mode: LauncherMode,
    },
    GetDnd,
    SetDnd {
        enabled: bool,
    },
    SendTestNotification,
    ListNotificationApps,
    PreviewNotificationSound,
    GetLockNotifications,
    SubscribeLockNotifications,
    Screenshot {
        mode: ScreenshotMode,
        #[serde(default)]
        delay_secs: u8,
        #[serde(default)]
        edit: bool,
    },
    Record {
        action: RecordCtlAction,
    },
    Osd {
        kind: OsdTriggerKind,
    },
    Brightness {
        action: BrightnessCtlAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
    },
    Inspect,
    Quit,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CtlReply {
    Ok,
    Dnd {
        enabled: bool,
    },
    NotificationApps {
        apps: Vec<String>,
    },
    LockNotifications {
        mode: String,
        total_count: usize,
        items: Vec<LockNotificationItem>,
    },
    Brightness {
        displays: Vec<BrightnessDisplayReply>,
    },
    RecordingStatus {
        active: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        elapsed_secs: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_path: Option<String>,
    },
    Error {
        message: String,
    },
}

/// A parsed control request paired with its open client socket for sending a custom [`CtlReply`].
/// If dropped without calling [`Self::reply`], automatically sends [`CtlReply::Ok`].
pub struct PendingCtlRequest {
    pub request: CtlRequest,
    stream: Option<UnixStream>,
}

impl PendingCtlRequest {
    pub fn reply(mut self, reply: CtlReply) {
        if let Some(stream) = self.stream.take() {
            write_ctl_reply(stream, &reply);
        }
    }

    /// Take ownership of the underlying client stream without sending [`CtlReply::Ok`] on drop.
    pub fn take_stream(mut self) -> Option<UnixStream> {
        self.stream.take()
    }
}

impl Drop for PendingCtlRequest {
    fn drop(&mut self) {
        if let Some(stream) = self.stream.take() {
            write_ctl_reply(stream, &CtlReply::Ok);
        }
    }
}

pub fn default_ctl_socket_path() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir).join("tema-shell.sock"),
        _ => PathBuf::from("/tmp/tema-shell.sock"),
    }
}

pub fn parse_ctl_cli_arg(arg: &str) -> Result<CtlRequest, String> {
    match arg {
        "reload" => Ok(CtlRequest::Reload),
        "toggle-audio" => Ok(CtlRequest::ToggleAudio),
        "calendar" | "toggle-calendar" => Ok(CtlRequest::ToggleCalendar),
        "toggle-control-center" => Ok(CtlRequest::ToggleControlCenter),
        "toggle-dnd" => Ok(CtlRequest::ToggleDnd),
        "toggle-stats" => Ok(CtlRequest::ToggleStats),
        "toggle-debug-hud" => Ok(CtlRequest::ToggleDebugHud),
        "clipboard" | "toggle-clipboard" => Ok(CtlRequest::ToggleClipboard),
        "emoji" | "toggle-emoji" => Ok(CtlRequest::ToggleEmoji),
        "toggle-launcher" => Ok(CtlRequest::ToggleLauncher { mode: LauncherMode::All }),
        "record" => Ok(CtlRequest::Record { action: RecordCtlAction::Toggle }),
        "inspect" => Ok(CtlRequest::Inspect),
        "quit" => Ok(CtlRequest::Quit),
        _ => Err(format!(
            "unknown control command '{arg}' (expected one of: reload, toggle-audio, toggle-calendar, toggle-control-center, toggle-dnd, toggle-stats, toggle-debug-hud, clipboard, emoji, toggle-launcher, screenshot, record, osd, brightness, inspect, quit)"
        )),
    }
}

pub fn parse_ctl_cli_args(args: &[String]) -> Result<CtlRequest, String> {
    let Some(cmd) = args.first() else {
        return Err(
            "missing control command after `ctl` (expected one of: reload, toggle-audio, toggle-calendar, toggle-control-center, toggle-dnd, toggle-stats, toggle-debug-hud, clipboard, emoji, toggle-launcher, screenshot, record, osd, brightness, inspect, quit)".to_string(),
        );
    };

    if cmd == "toggle-launcher" {
        if let Some(extra) = args.get(2) {
            return Err(format!("unexpected argument after toggle-launcher mode: {extra}"));
        }
        let mode = match args.get(1).map(String::as_str) {
            None | Some("all") => LauncherMode::All,
            Some("apps") => LauncherMode::Apps,
            Some("windows") => LauncherMode::Windows,
            Some("calc") => LauncherMode::Calc,
            Some(other) => {
                return Err(format!(
                    "unknown launcher mode '{other}' (expected one of: all, apps, windows, calc)"
                ));
            }
        };
        return Ok(CtlRequest::ToggleLauncher { mode });
    }

    if cmd == "osd" {
        return parse_osd_ctl_args(&args[1..]);
    }

    if cmd == "brightness" {
        return parse_brightness_ctl_args(&args[1..]);
    }

    if cmd == "record" {
        return parse_record_ctl_args(&args[1..]);
    }

    if cmd != "screenshot" {
        if let Some(extra) = args.get(1) {
            return Err(format!("unexpected argument after ctl command: {extra}"));
        }
        return parse_ctl_cli_arg(cmd);
    }

    let mut idx = 1;
    let mut mode: Option<ScreenshotMode> = None;
    let mut delay_secs: Option<u8> = None;
    let mut edit = false;

    while idx < args.len() {
        let token = args[idx].as_str();
        match token {
            "full" | "zone" | "window" => {
                if mode.is_some() {
                    return Err(format!("unexpected duplicate screenshot mode '{token}'"));
                }
                mode = Some(match token {
                    "full" => ScreenshotMode::Full,
                    "zone" => ScreenshotMode::Zone,
                    "window" => ScreenshotMode::Window,
                    _ => unreachable!(),
                });
                idx += 1;
            }
            "--delay" => {
                if delay_secs.is_some() {
                    return Err("duplicate --delay flag".to_string());
                }
                let raw = args.get(idx + 1).ok_or_else(|| {
                    "missing value after --delay (expected integer 0..=60)".to_string()
                })?;
                let parsed = raw.parse::<u8>().map_err(|_| {
                    format!("invalid --delay value '{raw}' (expected integer 0..=60)")
                })?;
                if parsed > 60 {
                    return Err(format!(
                        "invalid --delay value {parsed} (must be between 0 and 60 seconds)"
                    ));
                }
                delay_secs = Some(parsed);
                idx += 2;
            }
            "--edit" => {
                if edit {
                    return Err("duplicate --edit flag".to_string());
                }
                edit = true;
                idx += 1;
            }
            _ => {
                return Err(format!(
                    "unexpected screenshot argument '{token}' (expected [full|zone|window] [--delay <0..=60>] [--edit])"
                ));
            }
        }
    }

    Ok(CtlRequest::Screenshot {
        mode: mode.unwrap_or(ScreenshotMode::Full),
        delay_secs: delay_secs.unwrap_or(0),
        edit,
    })
}

fn parse_bounded_percent(raw: &str, max: u8, what: &str) -> Result<u8, String> {
    let parsed = raw
        .parse::<u8>()
        .map_err(|_| format!("invalid {what} '{raw}' (expected integer 0..={max})"))?;
    if parsed > max {
        return Err(format!("invalid {what} {parsed} (must be between 0 and {max})"));
    }
    Ok(parsed)
}

fn parse_osd_ctl_args(args: &[String]) -> Result<CtlRequest, String> {
    let Some(subcmd) = args.first() else {
        return Err(
            "missing osd subcommand (expected one of: volume, mic, brightness, custom)".to_string()
        );
    };

    let kind = match subcmd.as_str() {
        "volume" => {
            let mut percent: Option<u8> = None;
            let mut muted = false;
            for arg in &args[1..] {
                if arg == "--muted" {
                    if muted {
                        return Err("duplicate --muted flag".to_string());
                    }
                    muted = true;
                } else if arg.starts_with("--") {
                    return Err(format!("unexpected flag '{arg}' for `osd volume`"));
                } else if percent.is_some() {
                    return Err(format!("unexpected argument '{arg}' after `osd volume <0-150>`"));
                } else {
                    percent = Some(parse_bounded_percent(arg, 150, "volume percent")?);
                }
            }
            let percent = percent.ok_or_else(|| {
                "missing volume percent after `osd volume` (expected integer 0..=150)".to_string()
            })?;
            OsdTriggerKind::Volume { percent, muted }
        }
        "mic" => {
            let raw = args.get(1).ok_or_else(|| {
                "missing state after `osd mic` (expected `muted` or `unmuted`)".to_string()
            })?;
            if let Some(extra) = args.get(2) {
                return Err(format!("unexpected argument '{extra}' after `osd mic`"));
            }
            let muted = match raw.as_str() {
                "muted" => true,
                "unmuted" => false,
                other => {
                    return Err(format!(
                        "invalid `osd mic` state '{other}' (expected `muted` or `unmuted`)"
                    ));
                }
            };
            OsdTriggerKind::MicMute { muted }
        }
        "brightness" => {
            let raw = args.get(1).ok_or_else(|| {
                "missing brightness percent after `osd brightness` (expected integer 0..=100)"
                    .to_string()
            })?;
            if let Some(extra) = args.get(2) {
                return Err(format!("unexpected argument '{extra}' after `osd brightness`"));
            }
            let percent = parse_bounded_percent(raw, 100, "brightness percent")?;
            OsdTriggerKind::Brightness { percent }
        }
        "custom" => {
            let mut idx = 1;
            let mut label: Option<String> = None;
            let mut progress: Option<u8> = None;
            while idx < args.len() {
                match args[idx].as_str() {
                    "--progress" => {
                        if progress.is_some() {
                            return Err("duplicate --progress flag".to_string());
                        }
                        let raw = args.get(idx + 1).ok_or_else(|| {
                            "missing value after --progress (expected integer 0..=100)".to_string()
                        })?;
                        progress = Some(parse_bounded_percent(raw, 100, "--progress value")?);
                        idx += 2;
                    }
                    other if other.starts_with("--") => {
                        return Err(format!("unexpected flag '{other}' for `osd custom`"));
                    }
                    raw_label => {
                        if label.is_some() {
                            return Err(format!(
                                "unexpected argument '{raw_label}' after `osd custom <label>`"
                            ));
                        }
                        if raw_label.trim().is_empty() {
                            return Err("custom OSD label must not be empty".to_string());
                        }
                        label = Some(raw_label.to_string());
                        idx += 1;
                    }
                }
            }
            let label = label.ok_or_else(|| {
                "missing label for `osd custom` (expected `osd custom <label> [--progress <0-100>]`)"
                    .to_string()
            })?;
            OsdTriggerKind::Custom { label, progress }
        }
        other => {
            return Err(format!(
                "unknown osd subcommand '{other}' (expected one of: volume, mic, brightness, custom)"
            ));
        }
    };

    Ok(CtlRequest::Osd { kind })
}

fn parse_brightness_ctl_args(args: &[String]) -> Result<CtlRequest, String> {
    let mut idx = 0;
    let mut output: Option<String> = None;
    let mut positionals: Vec<&str> = Vec::new();

    while idx < args.len() {
        let token = args[idx].as_str();
        if token == "--output" {
            if output.is_some() {
                return Err("duplicate --output flag".to_string());
            }
            let raw = args
                .get(idx + 1)
                .ok_or_else(|| "missing output name after --output".to_string())?;
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("--output name must not be empty".to_string());
            }
            output = Some(trimmed.to_string());
            idx += 2;
        } else if token.starts_with("--") {
            return Err(format!("unexpected flag '{token}' for `brightness`"));
        } else {
            positionals.push(token);
            idx += 1;
        }
    }

    let action = match positionals.first().copied() {
        None => BrightnessCtlAction::Get,
        Some("get") => {
            if let Some(extra) = positionals.get(1) {
                return Err(format!("unexpected argument '{extra}' after `brightness get`"));
            }
            BrightnessCtlAction::Get
        }
        Some("set") => {
            let raw = positionals.get(1).ok_or_else(|| {
                "missing brightness percent after `brightness set` (expected integer 0..=100)"
                    .to_string()
            })?;
            if let Some(extra) = positionals.get(2) {
                return Err(format!(
                    "unexpected argument '{extra}' after `brightness set <0-100>`"
                ));
            }
            let percent = parse_bounded_percent(raw, 100, "brightness percent")?;
            BrightnessCtlAction::Set { percent }
        }
        Some("up") => {
            if let Some(extra) = positionals.get(2) {
                return Err(format!("unexpected argument '{extra}' after `brightness up [step]`"));
            }
            let step = match positionals.get(1) {
                Some(raw) => parse_bounded_percent(raw, 100, "brightness step")?,
                None => 5,
            };
            BrightnessCtlAction::Up { step }
        }
        Some("down") => {
            if let Some(extra) = positionals.get(2) {
                return Err(format!(
                    "unexpected argument '{extra}' after `brightness down [step]`"
                ));
            }
            let step = match positionals.get(1) {
                Some(raw) => parse_bounded_percent(raw, 100, "brightness step")?,
                None => 5,
            };
            BrightnessCtlAction::Down { step }
        }
        Some(other) => {
            return Err(format!(
                "unknown brightness subcommand '{other}' (expected one of: get, set, up, down)"
            ));
        }
    };

    Ok(CtlRequest::Brightness { action, output })
}

fn parse_record_ctl_args(args: &[String]) -> Result<CtlRequest, String> {
    if let Some(extra) = args.get(1) {
        return Err(format!("unexpected argument after record subcommand: {extra}"));
    }
    let action = match args.first().map(String::as_str) {
        None | Some("toggle") => RecordCtlAction::Toggle,
        Some("start") => RecordCtlAction::Start,
        Some("stop") => RecordCtlAction::Stop,
        Some("status") => RecordCtlAction::Status,
        Some(other) => {
            return Err(format!(
                "unknown record subcommand '{other}' (expected one of: start, stop, toggle, status)"
            ));
        }
    };
    Ok(CtlRequest::Record { action })
}

#[derive(Debug)]
pub struct CtlServer {
    listener: UnixListener,
    path: PathBuf,
    lock_notif_subscribers: Vec<UnixStream>,
}

impl CtlServer {
    pub fn bind(path: PathBuf) -> std::io::Result<Self> {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }

        let listener = UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        Ok(Self { listener, path, lock_notif_subscribers: Vec::new() })
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.listener.as_raw_fd()
    }

    /// Register a new lock-notification subscriber after sending the initial snapshot non-blockingly.
    pub fn add_lock_notification_subscriber(&mut self, stream: UnixStream, initial: &CtlReply) {
        let Some(json) = serialize_reply_line(initial) else {
            return;
        };
        if stream.set_nonblocking(true).is_err() {
            return;
        }
        if !write_stream_line_nonblocking(&stream, &json) {
            return;
        }
        if self.lock_notif_subscribers.len() >= MAX_LOCK_NOTIFICATION_SUBSCRIBERS {
            self.lock_notif_subscribers.remove(0);
        }
        self.lock_notif_subscribers.push(stream);
    }

    pub fn has_lock_notification_subscribers(&self) -> bool {
        !self.lock_notif_subscribers.is_empty()
    }

    pub fn lock_notification_subscriber_fds(&self) -> Vec<RawFd> {
        self.lock_notif_subscribers
            .iter()
            .map(AsRawFd::as_raw_fd)
            .collect()
    }

    /// Drop any subscriber whose socket has closed or errored.
    pub fn prune_closed_lock_notification_subscribers(&mut self) {
        self.lock_notif_subscribers.retain(is_subscriber_open);
    }

    /// Broadcast a lock-notification snapshot non-blockingly to all active subscribers.
    pub fn broadcast_lock_notifications(&mut self, reply: &CtlReply) {
        if self.lock_notif_subscribers.is_empty() {
            return;
        }
        let Some(json) = serialize_reply_line(reply) else {
            return;
        };
        self.lock_notif_subscribers
            .retain(|stream| write_stream_line_nonblocking(stream, &json));
    }

    pub fn drain_requests(&mut self) -> Vec<CtlRequest> {
        self.drain_pending_requests()
            .into_iter()
            .map(|p| p.request.clone())
            .collect()
    }

    /// Drain all queued requests, returning handles so the caller can send custom replies
    /// (such as [`CtlReply::Dnd`]).
    pub fn drain_pending_requests(&mut self) -> Vec<PendingCtlRequest> {
        let mut requests = Vec::new();
        loop {
            match self.listener.accept() {
                Ok((stream, _addr)) => {
                    if let Some(req) = handle_client(stream) {
                        requests.push(req);
                    }
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) => {
                    log::warn!("ctl accept failed: {err}");
                    break;
                }
            }
        }
        requests
    }
}

impl Drop for CtlServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn write_ctl_reply(mut stream: UnixStream, reply: &CtlReply) {
    if let Ok(mut json) = serde_json::to_string(reply) {
        json.push('\n');
        let _ = stream.write_all(json.as_bytes());
        let _ = stream.flush();
    }
    let _ = stream.shutdown(Shutdown::Both);
}

fn handle_client(stream: UnixStream) -> Option<PendingCtlRequest> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(SERVER_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(SERVER_IO_TIMEOUT));

    let mut line = String::new();
    let result = {
        let mut reader = BufReader::new((&stream).take(MAX_REQUEST_LINE_BYTES));
        match reader.read_line(&mut line) {
            Ok(0) => Err("empty request".to_string()),
            Ok(n) if n as u64 >= MAX_REQUEST_LINE_BYTES && !line.ends_with('\n') => {
                Err("request line exceeds 4096 bytes".to_string())
            }
            Ok(_) if !line.ends_with('\n') => Err("request must be newline-terminated".to_string()),
            Ok(_) => serde_json::from_str::<CtlRequest>(line.trim())
                .map_err(|err| format!("invalid control request: {err}")),
            Err(err) => Err(format!("failed to read request: {err}")),
        }
    };

    match result {
        Ok(request) => Some(PendingCtlRequest { request, stream: Some(stream) }),
        Err(message) => {
            write_ctl_reply(stream, &CtlReply::Error { message });
            None
        }
    }
}

pub fn send_ctl_request(path: &Path, req: &CtlRequest) -> Result<CtlReply, String> {
    send_ctl_request_with_timeout(path, req, CLIENT_IO_TIMEOUT)
}

/// Send a control request with a custom read/write timeout.
pub fn send_ctl_request_with_timeout(
    path: &Path,
    req: &CtlRequest,
    timeout: Duration,
) -> Result<CtlReply, String> {
    let mut stream = UnixStream::connect(path)
        .map_err(|err| format!("failed to connect to {}: {err}", path.display()))?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|err| format!("failed to set read timeout: {err}"))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|err| format!("failed to set write timeout: {err}"))?;

    let mut payload =
        serde_json::to_string(req).map_err(|err| format!("failed to serialize request: {err}"))?;
    payload.push('\n');
    stream
        .write_all(payload.as_bytes())
        .map_err(|err| format!("failed to write request: {err}"))?;
    stream
        .flush()
        .map_err(|err| format!("failed to flush request: {err}"))?;

    let mut line = String::new();
    let mut reader = BufReader::new(&stream);
    reader
        .read_line(&mut line)
        .map_err(|err| format!("failed to read reply: {err}"))?;
    if line.trim().is_empty() {
        return Err("empty reply from server".to_string());
    }

    serde_json::from_str::<CtlReply>(line.trim())
        .map_err(|err| format!("invalid server reply: {err}"))
}

fn serialize_reply_line(reply: &CtlReply) -> Option<String> {
    let mut json = serde_json::to_string(reply).ok()?;
    json.push('\n');
    Some(json)
}

fn write_stream_line_nonblocking(stream: &UnixStream, line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut written = 0usize;
    let fd = stream.as_raw_fd();
    while written < bytes.len() {
        let rc = unsafe {
            libc::send(
                fd,
                bytes[written..].as_ptr().cast::<libc::c_void>(),
                bytes.len() - written,
                libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
            )
        };
        if rc > 0 {
            written += rc as usize;
        } else if rc == 0 {
            return false;
        } else {
            let errno = std::io::Error::last_os_error().raw_os_error();
            if errno == Some(libc::EINTR) {
                continue;
            }
            return false;
        }
    }
    true
}

fn is_subscriber_open(stream: &UnixStream) -> bool {
    let fd = stream.as_raw_fd();
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    let mut fds = [PollFd::new(borrowed, PollFlags::empty())];
    loop {
        match poll(&mut fds, PollTimeout::ZERO) {
            Ok(_) => break,
            Err(Errno::EINTR) => continue,
            Err(_) => return false,
        }
    }
    if fds[0].revents().is_some_and(|rev| {
        rev.intersects(PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL)
    }) {
        return false;
    }

    let mut byte = 0u8;
    loop {
        let rc = unsafe {
            libc::recv(
                fd,
                (&mut byte as *mut u8).cast::<libc::c_void>(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if rc == 0 {
            return false;
        }
        if rc > 0 {
            return true;
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return err.kind() == ErrorKind::WouldBlock;
    }
}

/// Non-blocking client stream for `CtlRequest::SubscribeLockNotifications`.
#[derive(Debug)]
pub struct LockNotificationsStream {
    stream: UnixStream,
    buf: Vec<u8>,
}

impl LockNotificationsStream {
    /// Connect to `path`, send `CtlRequest::SubscribeLockNotifications`, and switch to non-blocking reads.
    pub fn connect(path: &Path, timeout: Duration) -> Result<Self, String> {
        let mut stream = UnixStream::connect(path)
            .map_err(|err| format!("failed to connect to {}: {err}", path.display()))?;
        stream
            .set_read_timeout(Some(timeout))
            .map_err(|err| format!("failed to set read timeout: {err}"))?;
        stream
            .set_write_timeout(Some(timeout))
            .map_err(|err| format!("failed to set write timeout: {err}"))?;

        let mut payload = serde_json::to_string(&CtlRequest::SubscribeLockNotifications)
            .map_err(|err| format!("failed to serialize request: {err}"))?;
        payload.push('\n');
        stream
            .write_all(payload.as_bytes())
            .map_err(|err| format!("failed to write request: {err}"))?;
        stream
            .flush()
            .map_err(|err| format!("failed to flush request: {err}"))?;
        stream
            .set_nonblocking(true)
            .map_err(|err| format!("failed to set nonblocking: {err}"))?;

        Ok(Self { stream, buf: Vec::new() })
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }

    /// Drain all complete `CtlReply::LockNotifications` lines currently available without blocking.
    /// Returns `Ok(replies)` on success (possibly empty on `WouldBlock`), or `Err(reason)` on EOF/error.
    pub fn drain_replies(&mut self) -> Result<Vec<CtlReply>, String> {
        let mut replies = Vec::new();
        let mut chunk = [0u8; 4096];

        loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    if replies.is_empty() {
                        return Err("eof".to_string());
                    }
                    break;
                }
                Ok(n) => {
                    self.buf.extend_from_slice(&chunk[..n]);
                    while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                        if pos > MAX_STREAM_LINE_BYTES {
                            return Err(format!(
                                "stream reply line exceeded {MAX_STREAM_LINE_BYTES} bytes"
                            ));
                        }
                        let parsed = {
                            let line_str = std::str::from_utf8(&self.buf[..pos])
                                .map_err(|err| format!("invalid utf-8 in stream reply: {err}"))?;
                            serde_json::from_str::<CtlReply>(line_str.trim())
                                .map_err(|err| format!("invalid server reply: {err}"))
                        };
                        self.buf.drain(..=pos);
                        replies.push(parsed?);
                    }
                    if self.buf.len() > MAX_STREAM_LINE_BYTES {
                        return Err(format!(
                            "stream reply line exceeded {MAX_STREAM_LINE_BYTES} bytes"
                        ));
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) => return Err(format!("failed to read stream reply: {err}")),
            }
        }

        Ok(replies)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("tema-shell-{label}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn drain_one_with_poll(server: &mut CtlServer) -> Vec<CtlRequest> {
        let mut reqs = Vec::new();
        for _ in 0..20 {
            reqs.extend(server.drain_requests());
            if !reqs.is_empty() {
                return reqs;
            }
            // SAFETY: server.as_raw_fd() remains open for the duration of this call.
            let borrowed = unsafe { std::os::unix::io::BorrowedFd::borrow_raw(server.as_raw_fd()) };
            let mut fds = [PollFd::new(borrowed, PollFlags::POLLIN)];
            let _ = poll(&mut fds, PollTimeout::from(100u16));
        }
        reqs
    }

    #[test]
    fn ctl_server_and_client_round_trip_commands_and_reject_invalid_json() {
        let dir = unique_temp_dir("ctl");
        let sock_path = dir.join("tema-shell.sock");

        let mut server = CtlServer::bind(sock_path.clone()).expect("bind ctl server");
        let mode = std::fs::metadata(&sock_path)
            .expect("socket metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);

        let commands = [
            CtlRequest::Reload,
            CtlRequest::ToggleAudio,
            CtlRequest::ToggleControlCenter,
            CtlRequest::ToggleDnd,
            CtlRequest::ToggleStats,
            CtlRequest::ToggleDebugHud,
            CtlRequest::Quit,
        ];

        for expected in commands {
            let client_path = sock_path.clone();
            let req_to_send = expected.clone();
            let handle = std::thread::spawn(move || send_ctl_request(&client_path, &req_to_send));

            let received = drain_one_with_poll(&mut server);
            assert_eq!(received, vec![expected]);

            let reply = handle.join().expect("client thread").expect("client reply");
            assert_eq!(reply, CtlReply::Ok);
        }

        // Invalid JSON should return CtlReply::Error and yield no CtlRequest.
        let client_path = sock_path.clone();
        let invalid_handle = std::thread::spawn(move || {
            let mut stream = UnixStream::connect(&client_path).expect("connect raw");
            stream
                .write_all(b"{\"command\":\"not-a-command\"}\n")
                .expect("write invalid json");
            stream.flush().expect("flush");
            let mut line = String::new();
            BufReader::new(&stream)
                .read_line(&mut line)
                .expect("read error reply");
            serde_json::from_str::<CtlReply>(line.trim()).expect("parse reply")
        });

        // Wait until listener becomes readable, then drain.
        {
            let borrowed = unsafe { std::os::unix::io::BorrowedFd::borrow_raw(server.as_raw_fd()) };
            let mut fds = [PollFd::new(borrowed, PollFlags::POLLIN)];
            let _ = poll(&mut fds, PollTimeout::from(500u16));
        }
        let received = server.drain_requests();
        assert!(received.is_empty());

        let reply = invalid_handle.join().expect("invalid client thread");
        assert!(matches!(reply, CtlReply::Error { .. }));

        drop(server);
        assert!(!sock_path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ctl_cli_parser_maps_all_subcommands_and_rejects_unknown() {
        assert_eq!(parse_ctl_cli_arg("reload"), Ok(CtlRequest::Reload));
        assert_eq!(parse_ctl_cli_arg("toggle-audio"), Ok(CtlRequest::ToggleAudio));
        assert_eq!(parse_ctl_cli_arg("toggle-control-center"), Ok(CtlRequest::ToggleControlCenter));
        assert_eq!(parse_ctl_cli_arg("toggle-dnd"), Ok(CtlRequest::ToggleDnd));
        assert_eq!(parse_ctl_cli_arg("toggle-stats"), Ok(CtlRequest::ToggleStats));
        assert_eq!(parse_ctl_cli_arg("toggle-debug-hud"), Ok(CtlRequest::ToggleDebugHud));
        assert_eq!(parse_ctl_cli_arg("inspect"), Ok(CtlRequest::Inspect));
        assert_eq!(parse_ctl_cli_arg("quit"), Ok(CtlRequest::Quit));
        assert!(parse_ctl_cli_arg("unknown").is_err());
        assert!(parse_ctl_cli_arg("").is_err());
    }

    #[test]
    fn ctl_parses_screenshot_modes_and_optional_delay() {
        let to_args =
            |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_string()).collect() };

        assert_eq!(
            parse_ctl_cli_args(&to_args(&["screenshot"])),
            Ok(CtlRequest::Screenshot { mode: ScreenshotMode::Full, delay_secs: 0, edit: false })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["screenshot", "full"])),
            Ok(CtlRequest::Screenshot { mode: ScreenshotMode::Full, delay_secs: 0, edit: false })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["screenshot", "zone"])),
            Ok(CtlRequest::Screenshot { mode: ScreenshotMode::Zone, delay_secs: 0, edit: false })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["screenshot", "window"])),
            Ok(CtlRequest::Screenshot { mode: ScreenshotMode::Window, delay_secs: 0, edit: false })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["screenshot", "--delay", "0"])),
            Ok(CtlRequest::Screenshot { mode: ScreenshotMode::Full, delay_secs: 0, edit: false })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["screenshot", "--delay", "3"])),
            Ok(CtlRequest::Screenshot { mode: ScreenshotMode::Full, delay_secs: 3, edit: false })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["screenshot", "zone", "--delay", "5"])),
            Ok(CtlRequest::Screenshot { mode: ScreenshotMode::Zone, delay_secs: 5, edit: false })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["screenshot", "window", "--delay", "60"])),
            Ok(CtlRequest::Screenshot {
                mode: ScreenshotMode::Window,
                delay_secs: 60,
                edit: false,
            })
        );
        assert_eq!(parse_ctl_cli_args(&to_args(&["reload"])), Ok(CtlRequest::Reload));

        assert!(parse_ctl_cli_args(&[]).is_err());
        assert!(parse_ctl_cli_args(&to_args(&["reload", "extra"])).is_err());
        assert!(parse_ctl_cli_args(&to_args(&["screenshot", "bogus"])).is_err());
        assert!(parse_ctl_cli_args(&to_args(&["screenshot", "--delay"])).is_err());
        assert!(parse_ctl_cli_args(&to_args(&["screenshot", "--delay", "61"])).is_err());
        assert!(parse_ctl_cli_args(&to_args(&["screenshot", "--delay", "-1"])).is_err());
        assert!(parse_ctl_cli_args(&to_args(&["screenshot", "--delay", "abc"])).is_err());
        assert!(parse_ctl_cli_args(&to_args(&["screenshot", "full", "zone"])).is_err());
        assert!(
            parse_ctl_cli_args(&to_args(&["screenshot", "--delay", "1", "--delay", "2"])).is_err()
        );

        // Serde deserialization defaults delay_secs to 0 and edit to false when omitted.
        let req: CtlRequest = serde_json::from_str(r#"{"command":"screenshot","mode":"zone"}"#)
            .expect("deserialize screenshot without delay_secs");
        assert_eq!(
            req,
            CtlRequest::Screenshot { mode: ScreenshotMode::Zone, delay_secs: 0, edit: false }
        );
    }

    #[test]
    fn screenshot_ctl_parses_edit_flag() {
        let to_args =
            |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_string()).collect() };

        assert_eq!(
            parse_ctl_cli_args(&to_args(&["screenshot", "--edit"])),
            Ok(CtlRequest::Screenshot { mode: ScreenshotMode::Full, delay_secs: 0, edit: true })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["screenshot", "zone", "--edit"])),
            Ok(CtlRequest::Screenshot { mode: ScreenshotMode::Zone, delay_secs: 0, edit: true })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["screenshot", "--edit", "window", "--delay", "3"])),
            Ok(CtlRequest::Screenshot { mode: ScreenshotMode::Window, delay_secs: 3, edit: true })
        );
        assert!(parse_ctl_cli_args(&to_args(&["screenshot", "--edit", "--edit"])).is_err());

        let req = CtlRequest::Screenshot { mode: ScreenshotMode::Zone, delay_secs: 2, edit: true };
        let json = serde_json::to_string(&req).expect("serialize screenshot with edit");
        let decoded: CtlRequest =
            serde_json::from_str(&json).expect("deserialize screenshot with edit");
        assert_eq!(decoded, req);
    }

    #[test]
    fn toggle_launcher_cli_and_json_roundtrip() {
        let to_args =
            |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_string()).collect() };

        assert_eq!(
            parse_ctl_cli_arg("toggle-launcher"),
            Ok(CtlRequest::ToggleLauncher { mode: LauncherMode::All })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["toggle-launcher"])),
            Ok(CtlRequest::ToggleLauncher { mode: LauncherMode::All })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["toggle-launcher", "all"])),
            Ok(CtlRequest::ToggleLauncher { mode: LauncherMode::All })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["toggle-launcher", "apps"])),
            Ok(CtlRequest::ToggleLauncher { mode: LauncherMode::Apps })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["toggle-launcher", "windows"])),
            Ok(CtlRequest::ToggleLauncher { mode: LauncherMode::Windows })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["toggle-launcher", "calc"])),
            Ok(CtlRequest::ToggleLauncher { mode: LauncherMode::Calc })
        );

        assert!(parse_ctl_cli_args(&to_args(&["toggle-launcher", "bogus"])).is_err());
        assert!(parse_ctl_cli_args(&to_args(&["toggle-launcher", "apps", "extra"])).is_err());

        let omitted: CtlRequest = serde_json::from_str(r#"{"command":"toggle-launcher"}"#)
            .expect("deserialize toggle-launcher without mode");
        assert_eq!(omitted, CtlRequest::ToggleLauncher { mode: LauncherMode::All });

        for mode in
            [LauncherMode::All, LauncherMode::Apps, LauncherMode::Windows, LauncherMode::Calc]
        {
            let req = CtlRequest::ToggleLauncher { mode };
            let json = serde_json::to_string(&req).expect("serialize toggle-launcher");
            let decoded: CtlRequest =
                serde_json::from_str(&json).expect("deserialize toggle-launcher");
            assert_eq!(decoded, req);
        }
    }

    #[test]
    fn get_and_set_dnd_ctl_json_roundtrip() {
        for req in [
            CtlRequest::GetDnd,
            CtlRequest::SetDnd { enabled: true },
            CtlRequest::SetDnd { enabled: false },
        ] {
            let json = serde_json::to_string(&req).expect("serialize dnd request");
            let decoded: CtlRequest = serde_json::from_str(&json).expect("deserialize dnd request");
            assert_eq!(decoded, req);
        }

        for reply in [CtlReply::Dnd { enabled: true }, CtlReply::Dnd { enabled: false }] {
            let json = serde_json::to_string(&reply).expect("serialize dnd reply");
            let decoded: CtlReply = serde_json::from_str(&json).expect("deserialize dnd reply");
            assert_eq!(decoded, reply);
        }

        let dir = unique_temp_dir("ctl-dnd");
        let sock_path = dir.join("tema-shell.sock");
        let mut server = CtlServer::bind(sock_path.clone()).expect("bind ctl server");

        let client_path = sock_path.clone();
        let get_handle =
            std::thread::spawn(move || send_ctl_request(&client_path, &CtlRequest::GetDnd));

        let mut pending_reqs = Vec::new();
        for _ in 0..20 {
            pending_reqs.extend(server.drain_pending_requests());
            if !pending_reqs.is_empty() {
                break;
            }
            let borrowed = unsafe { std::os::unix::io::BorrowedFd::borrow_raw(server.as_raw_fd()) };
            let mut fds = [PollFd::new(borrowed, PollFlags::POLLIN)];
            let _ = poll(&mut fds, PollTimeout::from(100u16));
        }
        assert_eq!(pending_reqs.len(), 1);
        let pending = pending_reqs.pop().expect("pending request");
        assert_eq!(pending.request, CtlRequest::GetDnd);
        pending.reply(CtlReply::Dnd { enabled: true });

        let reply = get_handle
            .join()
            .expect("get-dnd client thread")
            .expect("get-dnd reply");
        assert_eq!(reply, CtlReply::Dnd { enabled: true });

        let client_path = sock_path.clone();
        let set_handle = std::thread::spawn(move || {
            send_ctl_request(&client_path, &CtlRequest::SetDnd { enabled: false })
        });

        let mut pending_reqs = Vec::new();
        for _ in 0..20 {
            pending_reqs.extend(server.drain_pending_requests());
            if !pending_reqs.is_empty() {
                break;
            }
            let borrowed = unsafe { std::os::unix::io::BorrowedFd::borrow_raw(server.as_raw_fd()) };
            let mut fds = [PollFd::new(borrowed, PollFlags::POLLIN)];
            let _ = poll(&mut fds, PollTimeout::from(100u16));
        }
        assert_eq!(pending_reqs.len(), 1);
        let pending = pending_reqs.pop().expect("pending request");
        assert_eq!(pending.request, CtlRequest::SetDnd { enabled: false });
        pending.reply(CtlReply::Dnd { enabled: false });

        let reply = set_handle
            .join()
            .expect("set-dnd client thread")
            .expect("set-dnd reply");
        assert_eq!(reply, CtlReply::Dnd { enabled: false });

        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inspect_ctl_cli_and_json_roundtrip() {
        let to_args =
            |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_string()).collect() };

        assert_eq!(parse_ctl_cli_arg("inspect"), Ok(CtlRequest::Inspect));
        assert_eq!(parse_ctl_cli_args(&to_args(&["inspect"])), Ok(CtlRequest::Inspect));
        assert!(parse_ctl_cli_args(&to_args(&["inspect", "extra"])).is_err());

        let json = serde_json::to_string(&CtlRequest::Inspect).expect("serialize inspect");
        assert_eq!(json, r#"{"command":"inspect"}"#);
        let decoded: CtlRequest =
            serde_json::from_str(r#"{"command":"inspect"}"#).expect("deserialize inspect");
        assert_eq!(decoded, CtlRequest::Inspect);
    }

    #[test]
    fn toggle_audio_ctl_cli_and_json_roundtrip() {
        let to_args =
            |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_string()).collect() };

        assert_eq!(parse_ctl_cli_arg("toggle-audio"), Ok(CtlRequest::ToggleAudio));
        assert_eq!(parse_ctl_cli_args(&to_args(&["toggle-audio"])), Ok(CtlRequest::ToggleAudio));
        assert!(parse_ctl_cli_args(&to_args(&["toggle-audio", "extra"])).is_err());

        let json = serde_json::to_string(&CtlRequest::ToggleAudio).expect("serialize toggle-audio");
        assert_eq!(json, r#"{"command":"toggle-audio"}"#);
        let decoded: CtlRequest = serde_json::from_str(r#"{"command":"toggle-audio"}"#)
            .expect("deserialize toggle-audio");
        assert_eq!(decoded, CtlRequest::ToggleAudio);
    }

    #[test]
    fn send_test_notification_ctl_json_roundtrip() {
        let json = serde_json::to_string(&CtlRequest::SendTestNotification)
            .expect("serialize send-test-notification");
        assert_eq!(json, r#"{"command":"send-test-notification"}"#);
        let decoded: CtlRequest =
            serde_json::from_str(&json).expect("deserialize send-test-notification");
        assert_eq!(decoded, CtlRequest::SendTestNotification);
    }

    #[test]
    fn list_notification_apps_ctl_json_roundtrip() {
        let json = serde_json::to_string(&CtlRequest::ListNotificationApps)
            .expect("serialize list-notification-apps");
        assert_eq!(json, r#"{"command":"list-notification-apps"}"#);
        let decoded: CtlRequest =
            serde_json::from_str(&json).expect("deserialize list-notification-apps");
        assert_eq!(decoded, CtlRequest::ListNotificationApps);

        let reply = CtlReply::NotificationApps { apps: vec!["Calendar".into(), "Firefox".into()] };
        let reply_json = serde_json::to_string(&reply).expect("serialize notification-apps reply");
        assert_eq!(reply_json, r#"{"status":"notification_apps","apps":["Calendar","Firefox"]}"#);
        let decoded_reply: CtlReply =
            serde_json::from_str(&reply_json).expect("deserialize notification-apps reply");
        assert_eq!(decoded_reply, reply);
    }

    #[test]
    fn preview_notification_sound_ctl_json_roundtrip() {
        let json = serde_json::to_string(&CtlRequest::PreviewNotificationSound)
            .expect("serialize preview-notification-sound");
        assert_eq!(json, r#"{"command":"preview-notification-sound"}"#);
        let decoded: CtlRequest =
            serde_json::from_str(&json).expect("deserialize preview-notification-sound");
        assert_eq!(decoded, CtlRequest::PreviewNotificationSound);
    }

    #[test]
    fn get_lock_notifications_ctl_json_roundtrip() {
        let json = serde_json::to_string(&CtlRequest::GetLockNotifications)
            .expect("serialize get-lock-notifications");
        assert_eq!(json, r#"{"command":"get-lock-notifications"}"#);
        let decoded: CtlRequest =
            serde_json::from_str(&json).expect("deserialize get-lock-notifications");
        assert_eq!(decoded, CtlRequest::GetLockNotifications);

        let reply = CtlReply::LockNotifications {
            mode: "private".to_string(),
            total_count: 5,
            items: vec![
                LockNotificationItem {
                    app_name: "Signal".to_string(),
                    summary: "New message".to_string(),
                    body: None,
                    urgency: 1,
                    age_secs: 12,
                },
                LockNotificationItem {
                    app_name: "Battery".to_string(),
                    summary: "Low battery".to_string(),
                    body: Some("10% remaining".to_string()),
                    urgency: 2,
                    age_secs: 45,
                },
            ],
        };
        let reply_json = serde_json::to_string(&reply).expect("serialize lock-notifications reply");
        let decoded_reply: CtlReply =
            serde_json::from_str(&reply_json).expect("deserialize lock-notifications reply");
        assert_eq!(decoded_reply, reply);

        let dir = unique_temp_dir("ctl-lock-notifs");
        let sock_path = dir.join("tema-shell.sock");
        let mut server = CtlServer::bind(sock_path.clone()).expect("bind ctl server");

        let client_path = sock_path.clone();
        let handle = std::thread::spawn(move || {
            send_ctl_request_with_timeout(
                &client_path,
                &CtlRequest::GetLockNotifications,
                Duration::from_millis(500),
            )
        });

        let mut pending_reqs = Vec::new();
        for _ in 0..20 {
            pending_reqs.extend(server.drain_pending_requests());
            if !pending_reqs.is_empty() {
                break;
            }
            let borrowed = unsafe { std::os::unix::io::BorrowedFd::borrow_raw(server.as_raw_fd()) };
            let mut fds = [PollFd::new(borrowed, PollFlags::POLLIN)];
            let _ = poll(&mut fds, PollTimeout::from(100u16));
        }
        assert_eq!(pending_reqs.len(), 1);
        let pending = pending_reqs.pop().expect("pending request");
        assert_eq!(pending.request, CtlRequest::GetLockNotifications);
        pending.reply(reply.clone());

        let got = handle.join().expect("client thread").expect("client reply");
        assert_eq!(got, reply);

        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn osd_ctl_cli_and_json_roundtrip() {
        let to_args =
            |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_string()).collect() };

        assert_eq!(
            parse_ctl_cli_args(&to_args(&["osd", "volume", "75"])),
            Ok(CtlRequest::Osd { kind: OsdTriggerKind::Volume { percent: 75, muted: false } })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["osd", "volume", "150", "--muted"])),
            Ok(CtlRequest::Osd { kind: OsdTriggerKind::Volume { percent: 150, muted: true } })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["osd", "volume", "--muted", "0"])),
            Ok(CtlRequest::Osd { kind: OsdTriggerKind::Volume { percent: 0, muted: true } })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["osd", "mic", "muted"])),
            Ok(CtlRequest::Osd { kind: OsdTriggerKind::MicMute { muted: true } })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["osd", "mic", "unmuted"])),
            Ok(CtlRequest::Osd { kind: OsdTriggerKind::MicMute { muted: false } })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["osd", "brightness", "0"])),
            Ok(CtlRequest::Osd { kind: OsdTriggerKind::Brightness { percent: 0 } })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["osd", "brightness", "100"])),
            Ok(CtlRequest::Osd { kind: OsdTriggerKind::Brightness { percent: 100 } })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["osd", "custom", "Night Light"])),
            Ok(CtlRequest::Osd {
                kind: OsdTriggerKind::Custom { label: "Night Light".to_string(), progress: None }
            })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["osd", "custom", "Charging", "--progress", "80"])),
            Ok(CtlRequest::Osd {
                kind: OsdTriggerKind::Custom { label: "Charging".to_string(), progress: Some(80) }
            })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["osd", "custom", "--progress", "0", "Muted"])),
            Ok(CtlRequest::Osd {
                kind: OsdTriggerKind::Custom { label: "Muted".to_string(), progress: Some(0) }
            })
        );

        for invalid in [
            &["osd"][..],
            &["osd", "bogus"],
            &["osd", "volume"],
            &["osd", "volume", "151"],
            &["osd", "volume", "-1"],
            &["osd", "volume", "abc"],
            &["osd", "volume", "50", "--muted", "--muted"],
            &["osd", "volume", "50", "--unknown"],
            &["osd", "volume", "50", "extra"],
            &["osd", "mic"],
            &["osd", "mic", "toggle"],
            &["osd", "mic", "muted", "extra"],
            &["osd", "brightness"],
            &["osd", "brightness", "101"],
            &["osd", "brightness", "50", "extra"],
            &["osd", "custom"],
            &["osd", "custom", "   "],
            &["osd", "custom", "Label", "--progress"],
            &["osd", "custom", "Label", "--progress", "101"],
            &["osd", "custom", "Label", "--progress", "10", "--progress", "20"],
            &["osd", "custom", "Label", "--unknown"],
            &["osd", "custom", "Label", "Extra"],
        ] {
            assert!(
                parse_ctl_cli_args(&to_args(invalid)).is_err(),
                "expected error for {invalid:?}"
            );
        }

        for kind in [
            OsdTriggerKind::Volume { percent: 64, muted: false },
            OsdTriggerKind::Volume { percent: 120, muted: true },
            OsdTriggerKind::MicMute { muted: true },
            OsdTriggerKind::Brightness { percent: 45 },
            OsdTriggerKind::Custom { label: "Caps Lock".to_string(), progress: None },
            OsdTriggerKind::Custom { label: "Power".to_string(), progress: Some(90) },
        ] {
            let req = CtlRequest::Osd { kind };
            let json = serde_json::to_string(&req).expect("serialize osd request");
            let decoded: CtlRequest = serde_json::from_str(&json).expect("deserialize osd request");
            assert_eq!(decoded, req);
        }
    }

    #[test]
    fn clipboard_ctl_cli_and_json_roundtrip() {
        let to_args =
            |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_string()).collect() };

        assert_eq!(parse_ctl_cli_arg("clipboard"), Ok(CtlRequest::ToggleClipboard));
        assert_eq!(parse_ctl_cli_arg("toggle-clipboard"), Ok(CtlRequest::ToggleClipboard));
        assert_eq!(parse_ctl_cli_args(&to_args(&["clipboard"])), Ok(CtlRequest::ToggleClipboard));
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["toggle-clipboard"])),
            Ok(CtlRequest::ToggleClipboard)
        );
        assert!(parse_ctl_cli_args(&to_args(&["clipboard", "extra"])).is_err());
        assert!(parse_ctl_cli_args(&to_args(&["toggle-clipboard", "extra"])).is_err());

        let json = serde_json::to_string(&CtlRequest::ToggleClipboard)
            .expect("serialize toggle-clipboard");
        assert_eq!(json, r#"{"command":"toggle-clipboard"}"#);
        let decoded: CtlRequest =
            serde_json::from_str(&json).expect("deserialize toggle-clipboard");
        assert_eq!(decoded, CtlRequest::ToggleClipboard);
    }

    #[test]
    fn emoji_ctl_cli_and_json_roundtrip() {
        let to_args =
            |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_string()).collect() };

        assert_eq!(parse_ctl_cli_arg("emoji"), Ok(CtlRequest::ToggleEmoji));
        assert_eq!(parse_ctl_cli_arg("toggle-emoji"), Ok(CtlRequest::ToggleEmoji));
        assert_eq!(parse_ctl_cli_args(&to_args(&["emoji"])), Ok(CtlRequest::ToggleEmoji));
        assert_eq!(parse_ctl_cli_args(&to_args(&["toggle-emoji"])), Ok(CtlRequest::ToggleEmoji));
        assert!(parse_ctl_cli_args(&to_args(&["emoji", "extra"])).is_err());
        assert!(parse_ctl_cli_args(&to_args(&["toggle-emoji", "extra"])).is_err());

        let json = serde_json::to_string(&CtlRequest::ToggleEmoji).expect("serialize toggle-emoji");
        assert_eq!(json, r#"{"command":"toggle-emoji"}"#);
        let decoded: CtlRequest = serde_json::from_str(&json).expect("deserialize toggle-emoji");
        assert_eq!(decoded, CtlRequest::ToggleEmoji);
    }

    #[test]
    fn brightness_ctl_cli_and_json_roundtrip() {
        let to_args =
            |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_string()).collect() };

        assert_eq!(
            parse_ctl_cli_args(&to_args(&["brightness"])),
            Ok(CtlRequest::Brightness { action: BrightnessCtlAction::Get, output: None })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["brightness", "get"])),
            Ok(CtlRequest::Brightness { action: BrightnessCtlAction::Get, output: None })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["brightness", "get", "--output", "DP-1"])),
            Ok(CtlRequest::Brightness {
                action: BrightnessCtlAction::Get,
                output: Some("DP-1".to_string()),
            })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["brightness", "set", "75"])),
            Ok(CtlRequest::Brightness {
                action: BrightnessCtlAction::Set { percent: 75 },
                output: None,
            })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["brightness", "set", "0", "--output", "HDMI-A-1"])),
            Ok(CtlRequest::Brightness {
                action: BrightnessCtlAction::Set { percent: 0 },
                output: Some("HDMI-A-1".to_string()),
            })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["brightness", "up"])),
            Ok(CtlRequest::Brightness {
                action: BrightnessCtlAction::Up { step: 5 },
                output: None,
            })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["brightness", "up", "12", "--output", "DP-2"])),
            Ok(CtlRequest::Brightness {
                action: BrightnessCtlAction::Up { step: 12 },
                output: Some("DP-2".to_string()),
            })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["brightness", "down"])),
            Ok(CtlRequest::Brightness {
                action: BrightnessCtlAction::Down { step: 5 },
                output: None,
            })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["brightness", "--output", "eDP-1", "down", "10"])),
            Ok(CtlRequest::Brightness {
                action: BrightnessCtlAction::Down { step: 10 },
                output: Some("eDP-1".to_string()),
            })
        );

        for invalid in [
            &["brightness", "bogus"][..],
            &["brightness", "get", "extra"],
            &["brightness", "set"],
            &["brightness", "set", "101"],
            &["brightness", "set", "-1"],
            &["brightness", "set", "abc"],
            &["brightness", "set", "50", "extra"],
            &["brightness", "up", "101"],
            &["brightness", "up", "10", "extra"],
            &["brightness", "down", "101"],
            &["brightness", "down", "10", "extra"],
            &["brightness", "--output"],
            &["brightness", "--output", "   "],
            &["brightness", "--output", "DP-1", "--output", "DP-2"],
            &["brightness", "--unknown"],
        ] {
            assert!(
                parse_ctl_cli_args(&to_args(invalid)).is_err(),
                "expected error for {invalid:?}"
            );
        }

        for req in [
            CtlRequest::Brightness { action: BrightnessCtlAction::Get, output: None },
            CtlRequest::Brightness {
                action: BrightnessCtlAction::Set { percent: 80 },
                output: Some("DP-1".to_string()),
            },
            CtlRequest::Brightness { action: BrightnessCtlAction::Up { step: 5 }, output: None },
            CtlRequest::Brightness {
                action: BrightnessCtlAction::Down { step: 10 },
                output: Some("eDP-1".to_string()),
            },
        ] {
            let json = serde_json::to_string(&req).expect("serialize brightness request");
            let decoded: CtlRequest =
                serde_json::from_str(&json).expect("deserialize brightness request");
            assert_eq!(decoded, req);
        }

        let omitted_output: CtlRequest =
            serde_json::from_str(r#"{"command":"brightness","action":"get"}"#)
                .expect("deserialize brightness without output");
        assert_eq!(
            omitted_output,
            CtlRequest::Brightness { action: BrightnessCtlAction::Get, output: None }
        );

        let reply = CtlReply::Brightness {
            displays: vec![
                BrightnessDisplayReply {
                    output: "eDP-1".to_string(),
                    percent: 60,
                    kind: "internal".to_string(),
                },
                BrightnessDisplayReply {
                    output: "DP-1".to_string(),
                    percent: 85,
                    kind: "ddc".to_string(),
                },
            ],
        };
        let reply_json = serde_json::to_string(&reply).expect("serialize brightness reply");
        let decoded_reply: CtlReply =
            serde_json::from_str(&reply_json).expect("deserialize brightness reply");
        assert_eq!(decoded_reply, reply);
    }

    #[test]
    fn record_ctl_cli_and_json_roundtrip() {
        let to_args =
            |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_string()).collect() };

        assert_eq!(
            parse_ctl_cli_arg("record"),
            Ok(CtlRequest::Record { action: RecordCtlAction::Toggle })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["record"])),
            Ok(CtlRequest::Record { action: RecordCtlAction::Toggle })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["record", "start"])),
            Ok(CtlRequest::Record { action: RecordCtlAction::Start })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["record", "stop"])),
            Ok(CtlRequest::Record { action: RecordCtlAction::Stop })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["record", "toggle"])),
            Ok(CtlRequest::Record { action: RecordCtlAction::Toggle })
        );
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["record", "status"])),
            Ok(CtlRequest::Record { action: RecordCtlAction::Status })
        );

        assert!(parse_ctl_cli_args(&to_args(&["record", "bogus"])).is_err());
        assert!(parse_ctl_cli_args(&to_args(&["record", "start", "extra"])).is_err());

        for action in [
            RecordCtlAction::Start,
            RecordCtlAction::Stop,
            RecordCtlAction::Toggle,
            RecordCtlAction::Status,
        ] {
            let req = CtlRequest::Record { action };
            let json = serde_json::to_string(&req).expect("serialize record request");
            let decoded: CtlRequest =
                serde_json::from_str(&json).expect("deserialize record request");
            assert_eq!(decoded, req);
        }

        for reply in [
            CtlReply::RecordingStatus { active: false, elapsed_secs: None, output_path: None },
            CtlReply::RecordingStatus {
                active: true,
                elapsed_secs: Some(42),
                output_path: Some("/tmp/tema-recording.mp4".to_string()),
            },
        ] {
            let json = serde_json::to_string(&reply).expect("serialize recording status reply");
            let decoded: CtlReply =
                serde_json::from_str(&json).expect("deserialize recording status reply");
            assert_eq!(decoded, reply);
        }

        let idle_json = serde_json::to_string(&CtlReply::RecordingStatus {
            active: false,
            elapsed_secs: None,
            output_path: None,
        })
        .expect("serialize idle status");
        assert_eq!(idle_json, r#"{"status":"recording_status","active":false}"#);
        let decoded_idle: CtlReply =
            serde_json::from_str(&idle_json).expect("deserialize idle status");
        assert_eq!(
            decoded_idle,
            CtlReply::RecordingStatus { active: false, elapsed_secs: None, output_path: None }
        );
    }

    #[test]
    fn calendar_ctl_cli_and_json_roundtrip() {
        let to_args =
            |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_string()).collect() };

        assert_eq!(parse_ctl_cli_arg("calendar"), Ok(CtlRequest::ToggleCalendar));
        assert_eq!(parse_ctl_cli_arg("toggle-calendar"), Ok(CtlRequest::ToggleCalendar));
        assert_eq!(parse_ctl_cli_args(&to_args(&["calendar"])), Ok(CtlRequest::ToggleCalendar));
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["toggle-calendar"])),
            Ok(CtlRequest::ToggleCalendar)
        );
        assert!(parse_ctl_cli_args(&to_args(&["calendar", "extra"])).is_err());
        assert!(parse_ctl_cli_args(&to_args(&["toggle-calendar", "extra"])).is_err());

        let json =
            serde_json::to_string(&CtlRequest::ToggleCalendar).expect("serialize toggle-calendar");
        assert_eq!(json, r#"{"command":"toggle-calendar"}"#);
        let decoded: CtlRequest = serde_json::from_str(&json).expect("deserialize toggle-calendar");
        assert_eq!(decoded, CtlRequest::ToggleCalendar);
    }

    #[test]
    fn subscribe_lock_notifications_streams_initial_updates_and_prunes_closed_client() {
        let json = serde_json::to_string(&CtlRequest::SubscribeLockNotifications)
            .expect("serialize subscribe-lock-notifications");
        assert_eq!(json, r#"{"command":"subscribe-lock-notifications"}"#);
        let decoded: CtlRequest =
            serde_json::from_str(&json).expect("deserialize subscribe-lock-notifications");
        assert_eq!(decoded, CtlRequest::SubscribeLockNotifications);

        let dir = unique_temp_dir("ctl-subscribe-lock-notifs");
        let sock_path = dir.join("tema-shell.sock");
        let mut server = CtlServer::bind(sock_path.clone()).expect("bind ctl server");

        let mut client = LockNotificationsStream::connect(&sock_path, Duration::from_millis(500))
            .expect("connect stream");

        let mut pending_reqs = Vec::new();
        for _ in 0..20 {
            pending_reqs.extend(server.drain_pending_requests());
            if !pending_reqs.is_empty() {
                break;
            }
            let borrowed = unsafe { BorrowedFd::borrow_raw(server.as_raw_fd()) };
            let mut fds = [PollFd::new(borrowed, PollFlags::POLLIN)];
            let _ = poll(&mut fds, PollTimeout::from(100u16));
        }
        assert_eq!(pending_reqs.len(), 1);
        let pending = pending_reqs.pop().expect("pending request");
        assert_eq!(pending.request, CtlRequest::SubscribeLockNotifications);
        let stream = pending.take_stream().expect("take stream");

        let initial = CtlReply::LockNotifications {
            mode: "private".to_string(),
            total_count: 1,
            items: vec![LockNotificationItem {
                app_name: "Signal".to_string(),
                summary: "New message".to_string(),
                body: None,
                urgency: 1,
                age_secs: 0,
            }],
        };
        server.add_lock_notification_subscriber(stream, &initial);
        assert!(server.has_lock_notification_subscribers());
        assert_eq!(server.lock_notification_subscriber_fds().len(), 1);

        let mut got_initial = Vec::new();
        for _ in 0..20 {
            got_initial.extend(client.drain_replies().expect("drain initial"));
            if !got_initial.is_empty() {
                break;
            }
            let borrowed = unsafe { BorrowedFd::borrow_raw(client.as_raw_fd()) };
            let mut fds = [PollFd::new(borrowed, PollFlags::POLLIN)];
            let _ = poll(&mut fds, PollTimeout::from(100u16));
        }
        assert_eq!(got_initial, vec![initial]);

        let update = CtlReply::LockNotifications {
            mode: "full".to_string(),
            total_count: 2,
            items: vec![LockNotificationItem {
                app_name: "Battery".to_string(),
                summary: "Low battery".to_string(),
                body: Some("10% remaining".to_string()),
                urgency: 2,
                age_secs: 3,
            }],
        };
        server.broadcast_lock_notifications(&update);

        let mut got_update = Vec::new();
        for _ in 0..20 {
            got_update.extend(client.drain_replies().expect("drain update"));
            if !got_update.is_empty() {
                break;
            }
            let borrowed = unsafe { BorrowedFd::borrow_raw(client.as_raw_fd()) };
            let mut fds = [PollFd::new(borrowed, PollFlags::POLLIN)];
            let _ = poll(&mut fds, PollTimeout::from(100u16));
        }
        assert_eq!(got_update, vec![update]);

        // Write a stray trailing byte and drop the client so POLLHUP triggers pruning even with unread data.
        client.stream.write_all(b"!").expect("write stray byte");
        client.stream.flush().expect("flush stray byte");
        let sub_fd = server.lock_notification_subscriber_fds()[0];
        drop(client);

        let borrowed = unsafe { BorrowedFd::borrow_raw(sub_fd) };
        let mut fds = [PollFd::new(borrowed, PollFlags::empty())];
        let _ = poll(&mut fds, PollTimeout::from(500u16));

        server.prune_closed_lock_notification_subscribers();
        assert!(!server.has_lock_notification_subscribers());
        assert!(server.lock_notification_subscriber_fds().is_empty());

        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn toggle_debug_hud_ctl_cli_and_json_roundtrip() {
        let to_args =
            |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_string()).collect() };

        assert_eq!(parse_ctl_cli_arg("toggle-debug-hud"), Ok(CtlRequest::ToggleDebugHud));
        assert_eq!(
            parse_ctl_cli_args(&to_args(&["toggle-debug-hud"])),
            Ok(CtlRequest::ToggleDebugHud)
        );
        assert!(parse_ctl_cli_args(&to_args(&["toggle-debug-hud", "extra"])).is_err());

        let json =
            serde_json::to_string(&CtlRequest::ToggleDebugHud).expect("serialize toggle-debug-hud");
        assert_eq!(json, r#"{"command":"toggle-debug-hud"}"#);
        let decoded: CtlRequest =
            serde_json::from_str(&json).expect("deserialize toggle-debug-hud");
        assert_eq!(decoded, CtlRequest::ToggleDebugHud);
    }
}
