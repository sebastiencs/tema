use std::{
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    os::unix::{
        io::{AsRawFd, RawFd},
        net::UnixStream,
    },
    path::PathBuf,
    time::{Duration, Instant},
};

use tema_ipc::{
    encode_line, socket_path, AnrWindow, Event, KeyboardStateInfo, LineBuffer, LineError,
    NightLightInfo, Output, PresentationStatsSnapshot, Reply, Request, Response, Topic, Window,
    WindowSwitcherState, Workspace, MAX_LINE,
};

const INITIAL_BACKOFF_MS: u64 = 250;
const MAX_BACKOFF_MS: u64 = 2_000;
const HANDSHAKE_IO_TIMEOUT: Duration = Duration::from_millis(500);
const REQUEST_IO_TIMEOUT: Duration = Duration::from_secs(1);

const SUBSCRIBED_TOPICS: [Topic; 10] = [
    Topic::Workspaces,
    Topic::FocusedWindow,
    Topic::Windows,
    Topic::Outputs,
    Topic::NightLight,
    Topic::WindowSwitcher,
    Topic::ConfigErrors,
    Topic::Anr,
    Topic::SessionLock,
    Topic::KeyboardState,
];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TemaState {
    pub workspaces: Vec<Workspace>,
    pub windows: Vec<Window>,
    pub focused_window: Option<Window>,
    pub outputs: Vec<Output>,
    pub night_light: NightLightInfo,
    pub window_switcher: WindowSwitcherState,
    pub config_errors: Vec<String>,
    pub anr_windows: Vec<AnrWindow>,
    pub session_locked: bool,
    pub keyboard_state: Option<KeyboardStateInfo>,
    pub presentation_stats: Option<PresentationStatsSnapshot>,
}

pub struct TemaIpcClient {
    socket_path: PathBuf,
    topics: Vec<Topic>,
    event_stream: Option<UnixStream>,
    read_buf: LineBuffer,
    state: TemaState,
    next_reconnect: Option<Instant>,
    backoff_ms: u64,
}

impl TemaIpcClient {
    pub fn new(socket_path: PathBuf) -> Self {
        Self::new_with_topics(socket_path, SUBSCRIBED_TOPICS.to_vec())
    }

    pub fn new_with_topics(socket_path: PathBuf, topics: Vec<Topic>) -> Self {
        Self {
            socket_path,
            topics,
            event_stream: None,
            read_buf: LineBuffer::default(),
            state: TemaState::default(),
            next_reconnect: Some(Instant::now()),
            backoff_ms: INITIAL_BACKOFF_MS,
        }
    }

    pub fn connect_default() -> Self {
        Self::connect_default_topics(SUBSCRIBED_TOPICS.to_vec())
    }

    pub fn connect_default_topics(topics: Vec<Topic>) -> Self {
        let mut client = Self::new_with_topics(socket_path(), topics);
        client.try_connect(Instant::now());
        client
    }

    pub fn as_raw_fd(&self) -> Option<RawFd> {
        self.event_stream.as_ref().map(AsRawFd::as_raw_fd)
    }

    pub fn is_connected(&self) -> bool {
        self.event_stream.is_some()
    }

    pub fn state(&self) -> &TemaState {
        &self.state
    }

    pub fn ms_until_reconnect(&self, now: Instant) -> Option<u64> {
        if self.is_connected() {
            return None;
        }
        match self.next_reconnect {
            Some(deadline) if deadline > now => {
                let remaining = deadline.saturating_duration_since(now).as_millis() as u64;
                Some(remaining.max(1))
            }
            _ => Some(0),
        }
    }

    pub fn try_connect(&mut self, now: Instant) -> bool {
        if self.is_connected() || self.next_reconnect > Some(now) {
            return false;
        }

        match self.connect_and_subscribe() {
            Ok(stream) => {
                self.event_stream = Some(stream);
                self.backoff_ms = INITIAL_BACKOFF_MS;
                self.next_reconnect = None;
                true
            }
            Err(err) => {
                self.read_buf = LineBuffer::default();
                self.next_reconnect = Some(now + Duration::from_millis(self.backoff_ms));
                self.backoff_ms = (self.backoff_ms * 2).min(MAX_BACKOFF_MS);
                log::debug!("tema IPC connect failed ({}): {err}", self.socket_path.display());
                false
            }
        }
    }

    pub fn drain_events(&mut self, now: Instant) -> bool {
        if self.event_stream.is_none() {
            return false;
        }

        let mut changed = false;
        let mut buf = [0u8; 4096];

        loop {
            let read_res = {
                let Some(stream) = self.event_stream.as_mut() else {
                    break;
                };
                stream.read(&mut buf)
            };

            match read_res {
                Ok(0) => {
                    log::debug!("tema IPC event stream closed (EOF)");
                    changed |= self.disconnect_for_reconnect(now);
                    break;
                }
                Ok(n) => {
                    self.read_buf.push(&buf[..n]);
                    match self.drain_buffered_events() {
                        Ok(batch_changed) => {
                            changed |= batch_changed;
                        }
                        Err(err) => {
                            log::warn!("tema IPC event stream line error: {err}");
                            changed |= self.disconnect_for_reconnect(now);
                            break;
                        }
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) => {
                    log::warn!("tema IPC event stream read error: {err}");
                    changed |= self.disconnect_for_reconnect(now);
                    break;
                }
            }
        }

        changed
    }

    pub fn send_request(&self, req: &Request) -> Result<Response, String> {
        let mut stream = UnixStream::connect(&self.socket_path)
            .map_err(|err| format!("failed to connect to {}: {err}", self.socket_path.display()))?;
        stream
            .set_read_timeout(Some(REQUEST_IO_TIMEOUT))
            .map_err(|err| format!("failed to set read timeout: {err}"))?;
        stream
            .set_write_timeout(Some(REQUEST_IO_TIMEOUT))
            .map_err(|err| format!("failed to set write timeout: {err}"))?;

        let encoded = encode_line(req);
        stream
            .write_all(&encoded)
            .map_err(|err| format!("failed to write request: {err}"))?;
        stream
            .flush()
            .map_err(|err| format!("failed to flush request: {err}"))?;

        let mut line = String::new();
        let bytes_read = BufReader::new(stream.take((MAX_LINE + 2) as u64))
            .read_line(&mut line)
            .map_err(|err| format!("failed to read reply: {err}"))?;
        if bytes_read == 0 {
            return Err("empty reply from tema IPC (EOF)".to_string());
        }
        if !line.ends_with('\n') {
            return Err(if line.len() >= MAX_LINE + 2 {
                format!("tema IPC reply exceeded MAX_LINE ({MAX_LINE} bytes)")
            } else {
                "tema IPC reply was not newline-terminated (unexpected EOF)".to_string()
            });
        }

        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.len() > MAX_LINE {
            return Err(format!("tema IPC reply exceeded MAX_LINE ({MAX_LINE} bytes)"));
        }

        match serde_json::from_str::<Reply>(trimmed) {
            Ok(Reply::Ok(resp)) => Ok(resp),
            Ok(Reply::Error(msg)) => Err(msg),
            Err(err) => Err(format!("invalid tema IPC reply: {err}")),
        }
    }

    pub fn switch_workspace(&self, index: u32) -> Result<(), String> {
        self.send_request(&Request::SwitchWorkspace { index })
            .map(|_| ())
    }

    pub fn focus_window(&self, id: u64) -> Result<(), String> {
        self.send_request(&Request::FocusWindow { id }).map(|_| ())
    }

    pub fn toggle_night_light(&self) -> Result<(), String> {
        self.send_request(&Request::ToggleNightLight).map(|_| ())
    }

    pub fn set_night_light(
        &self,
        enabled: Option<bool>,
        temperature: Option<u32>,
        brightness: Option<f32>,
    ) -> Result<(), String> {
        self.send_request(&Request::SetNightLight { enabled, temperature, brightness })
            .map(|_| ())
    }

    pub fn set_output_mirror(&self, output: &str, source: Option<&str>) -> Result<(), String> {
        match self.send_request(&Request::SetOutputMirror {
            output: output.to_string(),
            source: source.map(str::to_string),
        })? {
            Response::Done => Ok(()),
            other => Err(format!("unexpected set_output_mirror reply: {other:?}")),
        }
    }

    pub fn set_output_enabled(&self, output: &str, enabled: bool) -> Result<(), String> {
        match self
            .send_request(&Request::SetOutputEnabled { output: output.to_string(), enabled })?
        {
            Response::Done => Ok(()),
            other => Err(format!("unexpected set_output_enabled reply: {other:?}")),
        }
    }

    pub fn set_output_power(&self, output: Option<&str>, on: bool) -> Result<(), String> {
        match self
            .send_request(&Request::SetOutputPower { output: output.map(str::to_owned), on })?
        {
            Response::Done => Ok(()),
            other => Err(format!("unexpected set_output_power reply: {other:?}")),
        }
    }

    pub fn toggle_monocle(&self, output: Option<&str>) -> Result<(), String> {
        self.send_request(&Request::ToggleMonocle { output: output.map(str::to_string) })
            .map(|_| ())
    }

    pub fn cycle_monocle(&self, output: Option<&str>, reverse: bool) -> Result<(), String> {
        self.send_request(&Request::CycleMonocle { output: output.map(str::to_string), reverse })
            .map(|_| ())
    }

    fn connect_and_subscribe(&mut self) -> Result<UnixStream, String> {
        let mut stream = UnixStream::connect(&self.socket_path)
            .map_err(|err| format!("connect failed: {err}"))?;
        stream
            .set_read_timeout(Some(HANDSHAKE_IO_TIMEOUT))
            .map_err(|err| format!("set read timeout failed: {err}"))?;
        stream
            .set_write_timeout(Some(HANDSHAKE_IO_TIMEOUT))
            .map_err(|err| format!("set write timeout failed: {err}"))?;

        self.read_buf = LineBuffer::default();
        let subscribe_req = Request::Subscribe { events: self.topics.clone() };
        stream
            .write_all(&encode_line(&subscribe_req))
            .map_err(|err| format!("write subscribe failed: {err}"))?;
        stream
            .flush()
            .map_err(|err| format!("flush subscribe failed: {err}"))?;

        let first_line = read_first_line(&mut stream, &mut self.read_buf)?;
        match serde_json::from_str::<Reply>(&first_line) {
            Ok(Reply::Ok(Response::Subscribed)) => {}
            Ok(Reply::Ok(other)) => {
                return Err(format!("unexpected subscribe reply: {other:?}"));
            }
            Ok(Reply::Error(msg)) => {
                return Err(format!("subscribe rejected: {msg}"));
            }
            Err(err) => {
                return Err(format!("invalid subscribe reply: {err}"));
            }
        }

        // Apply any initial Event lines sent in the same write as Subscribed.
        self.drain_buffered_events()
            .map_err(|err| format!("invalid initial event frame: {err}"))?;

        self.fetch_initial_snapshots()?;

        stream
            .set_nonblocking(true)
            .map_err(|err| format!("set nonblocking failed: {err}"))?;

        Ok(stream)
    }

    fn fetch_initial_snapshots(&mut self) -> Result<(), String> {
        if self.topics.contains(&Topic::Workspaces) {
            match self.send_request(&Request::Workspaces)? {
                Response::Workspaces(workspaces) => self.state.workspaces = workspaces,
                other => return Err(format!("unexpected Workspaces reply: {other:?}")),
            }
        }
        if self.topics.contains(&Topic::Windows) {
            match self.send_request(&Request::Windows)? {
                Response::Windows(windows) => self.state.windows = windows,
                other => return Err(format!("unexpected Windows reply: {other:?}")),
            }
        }
        if self.topics.contains(&Topic::FocusedWindow) {
            match self.send_request(&Request::FocusedWindow { seat: None })? {
                Response::FocusedWindow(focused) => self.state.focused_window = focused,
                other => return Err(format!("unexpected FocusedWindow reply: {other:?}")),
            }
        }
        if self.topics.contains(&Topic::Outputs) {
            match self.send_request(&Request::Outputs)? {
                Response::Outputs(outputs) => self.state.outputs = outputs,
                other => return Err(format!("unexpected Outputs reply: {other:?}")),
            }
        }
        if self.topics.contains(&Topic::NightLight) {
            match self.send_request(&Request::GetNightLight)? {
                Response::NightLight(info) => self.state.night_light = info,
                other => return Err(format!("unexpected GetNightLight reply: {other:?}")),
            }
        }
        if self.topics.contains(&Topic::ConfigErrors) {
            match self.send_request(&Request::ConfigErrors)? {
                Response::ConfigErrors(errors) => self.state.config_errors = errors,
                other => return Err(format!("unexpected ConfigErrors reply: {other:?}")),
            }
        }
        Ok(())
    }

    fn drain_buffered_events(&mut self) -> Result<bool, LineError> {
        let mut changed = false;
        while let Some(line) = self.read_buf.next_line()? {
            match serde_json::from_str::<Event>(&line) {
                Ok(event) => {
                    if apply_event(&mut self.state, event) {
                        changed = true;
                    }
                }
                Err(err) => {
                    log::warn!("ignoring unparseable tema IPC event line: {err}");
                }
            }
        }
        Ok(changed)
    }

    fn disconnect_for_reconnect(&mut self, now: Instant) -> bool {
        self.event_stream = None;
        self.read_buf = LineBuffer::default();
        self.backoff_ms = INITIAL_BACKOFF_MS;
        self.next_reconnect = Some(now + Duration::from_millis(INITIAL_BACKOFF_MS));
        let cleared = self.state.window_switcher != WindowSwitcherState::default()
            || !self.state.anr_windows.is_empty()
            || self.state.session_locked
            || self.state.keyboard_state.is_some()
            || self.state.presentation_stats.is_some();
        self.state.window_switcher = WindowSwitcherState::default();
        self.state.anr_windows.clear();
        self.state.session_locked = false;
        self.state.keyboard_state = None;
        self.state.presentation_stats = None;
        cleared
    }
}

fn read_first_line(stream: &mut UnixStream, read_buf: &mut LineBuffer) -> Result<String, String> {
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(line) = read_buf
            .next_line()
            .map_err(|err| format!("subscribe reply line error: {err}"))?
        {
            return Ok(line);
        }

        match stream.read(&mut chunk) {
            Ok(0) => return Err("EOF before subscribe reply".to_string()),
            Ok(n) => read_buf.push(&chunk[..n]),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("read subscribe reply failed: {err}")),
        }
    }
}

fn apply_event(state: &mut TemaState, event: Event) -> bool {
    match event {
        Event::Workspaces { workspaces } => {
            if state.workspaces != workspaces {
                state.workspaces = workspaces;
                true
            } else {
                false
            }
        }
        Event::Windows { windows } => {
            if state.windows != windows {
                state.windows = windows;
                true
            } else {
                false
            }
        }
        Event::FocusedWindow { window } => {
            if state.focused_window != window {
                state.focused_window = window;
                true
            } else {
                false
            }
        }
        Event::Outputs { outputs } => {
            if state.outputs != outputs {
                state.outputs = outputs;
                true
            } else {
                false
            }
        }
        Event::NightLight(info) => {
            if state.night_light != info {
                state.night_light = info;
                true
            } else {
                false
            }
        }
        Event::WindowSwitcher(ws) => {
            if state.window_switcher != ws {
                state.window_switcher = ws;
                true
            } else {
                false
            }
        }
        Event::ConfigErrors { errors } => {
            if state.config_errors != errors {
                state.config_errors = errors;
                true
            } else {
                false
            }
        }
        Event::Anr { windows } => {
            if state.anr_windows != windows {
                state.anr_windows = windows;
                true
            } else {
                false
            }
        }
        Event::SessionLock { locked } => {
            if state.session_locked != locked {
                state.session_locked = locked;
                true
            } else {
                false
            }
        }
        Event::KeyboardState(info) => {
            if state.keyboard_state.as_ref() != Some(&info) {
                state.keyboard_state = Some(info);
                true
            } else {
                false
            }
        }
        Event::PresentationStats(snap) => {
            if state.presentation_stats.as_ref() != Some(&snap) {
                state.presentation_stats = Some(snap);
                true
            } else {
                false
            }
        }
        Event::Bell { .. }
        | Event::GlobalShortcutActivated { .. }
        | Event::GlobalShortcutDeactivated { .. } => false,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        os::unix::net::UnixListener,
        sync::mpsc,
        time::{SystemTime, UNIX_EPOCH},
    };

    use nix::poll::{poll, PollFd, PollFlags, PollTimeout};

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

    fn sample_output(name: &str) -> Output {
        Output {
            name: name.to_string(),
            make: "Dell".to_string(),
            model: "U2723QE".to_string(),
            description: "Dell U2723QE".to_string(),
            enabled: true,
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
            refresh_mhz: 60_000,
            scale: 1.0,
            active_workspace: Some("ws-1".to_string()),
            powered: true,
            modes: Vec::new(),
            mirror_of: None,
            supersample: None,
        }
    }

    fn sample_workspace(index: u32, active: bool, windows: u32) -> Workspace {
        Workspace {
            id: format!("ws-{index}"),
            name: index.to_string(),
            index,
            coordinates: vec![index - 1],
            outputs: vec!["DP-1".to_string()],
            active,
            focused: active,
            windows,
            monocle: false,
            monocle_index: 0,
            monocle_count: 0,
        }
    }

    fn sample_window(id: u64, title: &str) -> Window {
        Window {
            id,
            title: title.to_string(),
            app_id: "Alacritty".to_string(),
            workspace: Some("ws-1".to_string()),
            output: Some("DP-1".to_string()),
            floating: false,
            fullscreen: false,
            maximized: false,
            tag: None,
            description: None,
            icon: None,
            modal: false,
            sandbox: None,
            content_type: "none".to_string(),
            workspace_index: Some(1),
            foreign_toplevel_id: None,
            rect: None,
            xwayland: false,
        }
    }

    fn read_json_line(stream: &mut UnixStream) -> Request {
        let mut line = String::new();
        BufReader::new(stream)
            .read_line(&mut line)
            .expect("read request line");
        serde_json::from_str::<Request>(line.trim()).expect("parse request")
    }

    fn wait_readable(fd: RawFd) {
        // SAFETY: fd stays open for the duration of this test helper call.
        let borrowed = unsafe { std::os::unix::io::BorrowedFd::borrow_raw(fd) };
        let mut fds = [PollFd::new(borrowed, PollFlags::POLLIN)];
        let n = poll(&mut fds, PollTimeout::from(2_000u16)).expect("poll");
        assert!(n > 0, "timed out waiting for fd to become readable");
    }

    #[test]
    fn ipc_subscribes_fetches_snapshot_receives_events_and_sends_switch_workspace() {
        let dir = unique_temp_dir("ipc-main");
        let sock_path = dir.join("tema.ipc.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind mock listener");

        let (push_tx, push_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel::<Request>();

        let server = std::thread::spawn(move || {
            // 1. Event subscription connection.
            let (mut event_stream, _) = listener.accept().expect("accept subscribe");
            let sub_req = read_json_line(&mut event_stream);
            assert_eq!(sub_req, Request::Subscribe { events: SUBSCRIBED_TOPICS.to_vec() });

            // Send Subscribed + an immediate initial Event in the exact same write.
            let mut combined = encode_line(&Reply::Ok(Response::Subscribed));
            combined.extend_from_slice(&encode_line(&Event::Outputs {
                outputs: vec![sample_output("HDMI-A-1")],
            }));
            event_stream
                .write_all(&combined)
                .expect("write combined subscribe + event");
            event_stream.flush().expect("flush combined");

            // 2. Snapshot connections (Workspaces, Windows, FocusedWindow, Outputs, GetNightLight, ConfigErrors).
            for _ in 0..6 {
                let (mut cmd_stream, _) = listener.accept().expect("accept snapshot cmd");
                let req = read_json_line(&mut cmd_stream);
                let reply = match req {
                    Request::Workspaces => Reply::Ok(Response::Workspaces(vec![
                        sample_workspace(1, true, 1),
                        sample_workspace(2, false, 0),
                    ])),
                    Request::Windows => {
                        Reply::Ok(Response::Windows(vec![sample_window(42, "vim")]))
                    }
                    Request::FocusedWindow { seat: None } => {
                        Reply::Ok(Response::FocusedWindow(Some(sample_window(42, "vim"))))
                    }
                    Request::Outputs => Reply::Ok(Response::Outputs(vec![sample_output("DP-1")])),
                    Request::GetNightLight => {
                        Reply::Ok(Response::NightLight(NightLightInfo::default()))
                    }
                    Request::ConfigErrors => Reply::Ok(Response::ConfigErrors(Vec::new())),
                    other => panic!("unexpected snapshot request: {other:?}"),
                };
                cmd_stream
                    .write_all(&encode_line(&reply))
                    .expect("write snapshot reply");
                cmd_stream.flush().expect("flush snapshot reply");
            }

            // Wait until client verifies initial snapshot, then push live events.
            push_rx.recv().expect("wait for push trigger");
            let mut batch = Vec::new();
            batch.extend_from_slice(b"{\"not\":\"an_event\"}\n");
            batch.extend_from_slice(&encode_line(&Event::NightLight(NightLightInfo {
                enabled: true,
                temperature: 4_000,
                brightness: 0.9,
            })));
            batch.extend_from_slice(&encode_line(&Event::Workspaces {
                workspaces: vec![sample_workspace(1, false, 1), sample_workspace(2, true, 1)],
            }));
            batch.extend_from_slice(&encode_line(&Event::FocusedWindow {
                window: Some(sample_window(99, "firefox")),
            }));
            event_stream
                .write_all(&batch)
                .expect("write streamed events");
            event_stream.flush().expect("flush streamed events");

            // 3. SwitchWorkspace, ToggleNightLight, SetNightLight, SetOutputMirror, SetOutputEnabled command connections.
            for _ in 0..5 {
                let (mut cmd_stream, _) = listener.accept().expect("accept cmd");
                let req = read_json_line(&mut cmd_stream);
                let reply = match req {
                    Request::ToggleNightLight | Request::SetNightLight { .. } => {
                        Reply::Ok(Response::NightLight(NightLightInfo::default()))
                    }
                    _ => Reply::Ok(Response::Done),
                };
                cmd_stream
                    .write_all(&encode_line(&reply))
                    .expect("write cmd reply");
                cmd_stream.flush().expect("flush cmd reply");
                done_tx.send(req).expect("send recorded request");
            }
        });

        let mut client = TemaIpcClient::new(sock_path.clone());
        let now = Instant::now();
        assert!(!client.is_connected());
        assert_eq!(client.ms_until_reconnect(now), Some(0));

        assert!(client.try_connect(now));
        assert!(client.is_connected());
        assert!(client.as_raw_fd().is_some());
        assert_eq!(client.ms_until_reconnect(now), None);

        assert_eq!(client.state().workspaces.len(), 2);
        assert!(client.state().workspaces[0].active);
        assert_eq!(client.state().windows.len(), 1);
        assert_eq!(
            client
                .state()
                .focused_window
                .as_ref()
                .map(|w| w.title.as_str()),
            Some("vim")
        );
        assert_eq!(client.state().outputs.len(), 1);
        assert_eq!(client.state().outputs[0].name, "DP-1");

        push_tx.send(()).expect("trigger event push");
        wait_readable(client.as_raw_fd().expect("connected fd"));
        assert!(client.drain_events(Instant::now()));
        assert!(client.is_connected());
        assert!(client.state().workspaces[1].active);
        assert_eq!(
            client
                .state()
                .focused_window
                .as_ref()
                .map(|w| w.title.as_str()),
            Some("firefox")
        );
        assert_eq!(
            client.state().night_light,
            NightLightInfo { enabled: true, temperature: 4_000, brightness: 0.9 }
        );
        // Draining again with no pending bytes changes nothing.
        assert!(!client.drain_events(Instant::now()));

        client.switch_workspace(2).expect("switch_workspace(2)");
        assert_eq!(done_rx.recv().expect("switch request"), Request::SwitchWorkspace { index: 2 });
        client.toggle_night_light().expect("toggle_night_light");
        assert_eq!(done_rx.recv().expect("toggle night light"), Request::ToggleNightLight);
        client
            .set_night_light(Some(false), Some(3_200), Some(0.8))
            .expect("set_night_light");
        assert_eq!(
            done_rx.recv().expect("set night light"),
            Request::SetNightLight {
                enabled: Some(false),
                temperature: Some(3_200),
                brightness: Some(0.8),
            }
        );
        client
            .set_output_mirror("HDMI-A-1", Some("eDP-1"))
            .expect("set_output_mirror");
        assert_eq!(
            done_rx.recv().expect("set output mirror"),
            Request::SetOutputMirror {
                output: "HDMI-A-1".to_string(),
                source: Some("eDP-1".to_string()),
            }
        );
        client
            .set_output_enabled("eDP-1", false)
            .expect("set_output_enabled");
        assert_eq!(
            done_rx.recv().expect("set output enabled"),
            Request::SetOutputEnabled { output: "eDP-1".to_string(), enabled: false }
        );

        server.join().expect("server thread");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ipc_reconnects_after_disconnect_with_backoff() {
        let dir = unique_temp_dir("ipc-reconnect");
        let sock_path = dir.join("tema.ipc.sock");

        let mut client = TemaIpcClient::new(sock_path.clone());
        let t0 = Instant::now();

        // Exponential backoff on repeated failures: 250 -> 500 -> 1000 -> 2000 -> 2000.
        assert!(!client.try_connect(t0));
        assert_eq!(client.ms_until_reconnect(t0), Some(250));

        // Before deadline: skipped without changing deadline.
        let t_early = t0 + Duration::from_millis(100);
        assert!(!client.try_connect(t_early));
        assert_eq!(client.ms_until_reconnect(t_early), Some(150));

        let t1 = t0 + Duration::from_millis(250);
        assert!(!client.try_connect(t1));
        assert_eq!(client.ms_until_reconnect(t1), Some(500));

        let t2 = t1 + Duration::from_millis(500);
        assert!(!client.try_connect(t2));
        assert_eq!(client.ms_until_reconnect(t2), Some(1_000));

        let t3 = t2 + Duration::from_millis(1_000);
        assert!(!client.try_connect(t3));
        assert_eq!(client.ms_until_reconnect(t3), Some(2_000));

        let t4 = t3 + Duration::from_millis(2_000);
        assert!(!client.try_connect(t4));
        assert_eq!(client.ms_until_reconnect(t4), Some(2_000));

        // Now bind a mock server that disconnects after sending one event, then accepts reconnect.
        let listener = UnixListener::bind(&sock_path).expect("bind reconnect listener");
        let server = std::thread::spawn(move || {
            for round in 0..2 {
                let (mut event_stream, _) = listener.accept().expect("accept subscribe");
                let _ = read_json_line(&mut event_stream);
                event_stream
                    .write_all(&encode_line(&Reply::Ok(Response::Subscribed)))
                    .expect("write subscribed");
                event_stream.flush().expect("flush subscribed");

                for _ in 0..6 {
                    let (mut cmd_stream, _) = listener.accept().expect("accept snapshot");
                    let req = read_json_line(&mut cmd_stream);
                    let reply = match req {
                        Request::Workspaces => Reply::Ok(Response::Workspaces(vec![])),
                        Request::Windows => Reply::Ok(Response::Windows(vec![])),
                        Request::FocusedWindow { .. } => Reply::Ok(Response::FocusedWindow(None)),
                        Request::Outputs => Reply::Ok(Response::Outputs(vec![])),
                        Request::GetNightLight => {
                            Reply::Ok(Response::NightLight(NightLightInfo::default()))
                        }
                        Request::ConfigErrors => Reply::Ok(Response::ConfigErrors(Vec::new())),
                        other => panic!("unexpected req: {other:?}"),
                    };
                    cmd_stream
                        .write_all(&encode_line(&reply))
                        .expect("write reply");
                    cmd_stream.flush().expect("flush reply");
                }

                if round == 0 {
                    // Send an event immediately followed by EOF.
                    event_stream
                        .write_all(&encode_line(&Event::FocusedWindow {
                            window: Some(sample_window(7, "before-eof")),
                        }))
                        .expect("write event before eof");
                    event_stream.flush().expect("flush event before eof");
                    drop(event_stream);
                } else {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        });

        let t5 = t4 + Duration::from_millis(2_000);
        assert!(client.try_connect(t5));
        assert!(client.is_connected());
        assert_eq!(client.ms_until_reconnect(t5), None);

        wait_readable(client.as_raw_fd().expect("connected fd"));
        let t_eof = Instant::now();
        // State change from the event before EOF must still return true even though EOF closed it.
        assert!(client.drain_events(t_eof));
        assert!(!client.is_connected());
        assert_eq!(
            client
                .state()
                .focused_window
                .as_ref()
                .map(|w| w.title.as_str()),
            Some("before-eof")
        );
        assert_eq!(client.ms_until_reconnect(t_eof), Some(250));

        // Too early -> false.
        assert!(!client.try_connect(t_eof + Duration::from_millis(100)));
        // At 250ms -> reconnects.
        assert!(client.try_connect(t_eof + Duration::from_millis(250)));
        assert!(client.is_connected());

        server.join().expect("server thread");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_event_updates_window_switcher_and_disconnect_resets_it() {
        let mut state = TemaState::default();
        let active = WindowSwitcherState {
            active: true,
            selected_id: Some(42),
            window_ids: vec![42, 7],
            output: Some("DP-1".to_string()),
            current_workspace_index: None,
            include_other_workspaces: false,
        };
        assert!(apply_event(&mut state, Event::WindowSwitcher(active.clone())));
        assert_eq!(state.window_switcher, active);
        assert!(!apply_event(&mut state, Event::WindowSwitcher(active.clone())));

        let dir = unique_temp_dir("ipc-window-switcher");
        let sock_path = dir.join("tema.ipc.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind mock listener");

        let (eof_tx, eof_rx) = mpsc::channel::<()>();
        let server_active = active.clone();
        let server = std::thread::spawn(move || {
            let (mut event_stream, _) = listener.accept().expect("accept subscribe");
            let sub_req = read_json_line(&mut event_stream);
            assert_eq!(sub_req, Request::Subscribe { events: SUBSCRIBED_TOPICS.to_vec() });

            event_stream
                .write_all(&encode_line(&Reply::Ok(Response::Subscribed)))
                .expect("write subscribed");
            event_stream.flush().expect("flush subscribed");

            for _ in 0..6 {
                let (mut cmd_stream, _) = listener.accept().expect("accept snapshot");
                let req = read_json_line(&mut cmd_stream);
                let reply = match req {
                    Request::Workspaces => Reply::Ok(Response::Workspaces(vec![])),
                    Request::Windows => Reply::Ok(Response::Windows(vec![])),
                    Request::FocusedWindow { .. } => Reply::Ok(Response::FocusedWindow(None)),
                    Request::Outputs => Reply::Ok(Response::Outputs(vec![])),
                    Request::GetNightLight => {
                        Reply::Ok(Response::NightLight(NightLightInfo::default()))
                    }
                    Request::ConfigErrors => Reply::Ok(Response::ConfigErrors(Vec::new())),
                    other => panic!("unexpected req: {other:?}"),
                };
                cmd_stream
                    .write_all(&encode_line(&reply))
                    .expect("write reply");
                cmd_stream.flush().expect("flush reply");
            }

            event_stream
                .write_all(&encode_line(&Event::WindowSwitcher(server_active)))
                .expect("write window switcher event");
            event_stream.flush().expect("flush window switcher event");

            eof_rx.recv().expect("wait for eof signal");
            drop(event_stream);
        });

        let mut client = TemaIpcClient::new(sock_path.clone());
        let now = Instant::now();
        assert!(client.try_connect(now));

        wait_readable(client.as_raw_fd().expect("connected fd"));
        assert!(client.drain_events(Instant::now()));
        assert_eq!(client.state().window_switcher, active);

        // Closing the stream while window_switcher is active must reset it and return true.
        eof_tx.send(()).expect("trigger eof");
        wait_readable(client.as_raw_fd().expect("connected fd"));
        assert!(client.drain_events(Instant::now()));
        assert!(!client.is_connected());
        assert_eq!(client.state().window_switcher, WindowSwitcherState::default());

        server.join().expect("server thread");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ipc_syncs_initial_and_live_config_errors() {
        let dir = unique_temp_dir("ipc-config-errors");
        let sock_path = dir.join("tema.ipc.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind mock listener");
        let (push_tx, push_rx) = mpsc::channel::<()>();

        let server = std::thread::spawn(move || {
            let (mut event_stream, _) = listener.accept().expect("accept subscribe");
            let sub_req = read_json_line(&mut event_stream);
            assert_eq!(sub_req, Request::Subscribe { events: SUBSCRIBED_TOPICS.to_vec() });
            event_stream
                .write_all(&encode_line(&Reply::Ok(Response::Subscribed)))
                .expect("write subscribed");
            event_stream.flush().expect("flush subscribed");

            for _ in 0..6 {
                let (mut cmd_stream, _) = listener.accept().expect("accept snapshot");
                let req = read_json_line(&mut cmd_stream);
                let reply = match req {
                    Request::Workspaces => Reply::Ok(Response::Workspaces(vec![])),
                    Request::Windows => Reply::Ok(Response::Windows(vec![])),
                    Request::FocusedWindow { .. } => Reply::Ok(Response::FocusedWindow(None)),
                    Request::Outputs => Reply::Ok(Response::Outputs(vec![])),
                    Request::GetNightLight => {
                        Reply::Ok(Response::NightLight(NightLightInfo::default()))
                    }
                    Request::ConfigErrors => {
                        Reply::Ok(Response::ConfigErrors(vec!["startup error".to_string()]))
                    }
                    other => panic!("unexpected req: {other:?}"),
                };
                cmd_stream
                    .write_all(&encode_line(&reply))
                    .expect("write reply");
                cmd_stream.flush().expect("flush reply");
            }

            push_rx.recv().expect("wait for push trigger");
            event_stream
                .write_all(&encode_line(&Event::ConfigErrors {
                    errors: vec!["reload error 1".to_string(), "reload error 2".to_string()],
                }))
                .expect("write live config_errors event");
            event_stream
                .flush()
                .expect("flush live config_errors event");

            push_rx.recv().expect("wait for clear trigger");
            event_stream
                .write_all(&encode_line(&Event::ConfigErrors { errors: Vec::new() }))
                .expect("write cleared config_errors event");
            event_stream
                .flush()
                .expect("flush cleared config_errors event");
        });

        let mut client = TemaIpcClient::new(sock_path);
        assert!(client.try_connect(Instant::now()));
        assert_eq!(client.state().config_errors, vec!["startup error".to_string()]);

        push_tx.send(()).expect("trigger live errors");
        wait_readable(client.as_raw_fd().expect("connected fd"));
        assert!(client.drain_events(Instant::now()));
        assert_eq!(
            client.state().config_errors,
            vec!["reload error 1".to_string(), "reload error 2".to_string()]
        );

        push_tx.send(()).expect("trigger clear");
        wait_readable(client.as_raw_fd().expect("connected fd"));
        assert!(client.drain_events(Instant::now()));
        assert!(client.state().config_errors.is_empty());

        server.join().expect("server thread");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_event_updates_anr_windows_and_disconnect_clears_it() {
        let mut state = TemaState::default();
        let anr = vec![AnrWindow {
            window_id: 42,
            app_id: "org.example.App".to_string(),
            title: "Hung".to_string(),
            pid: Some(1234),
            xwayland: false,
            snoozed: false,
        }];
        assert!(apply_event(&mut state, Event::Anr { windows: anr.clone() }));
        assert_eq!(state.anr_windows, anr);
        assert!(!apply_event(&mut state, Event::Anr { windows: anr.clone() }));

        let dir = unique_temp_dir("ipc-anr");
        let sock_path = dir.join("tema.ipc.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind mock listener");

        let (eof_tx, eof_rx) = mpsc::channel::<()>();
        let server_anr = anr.clone();
        let server = std::thread::spawn(move || {
            let (mut event_stream, _) = listener.accept().expect("accept subscribe");
            let sub_req = read_json_line(&mut event_stream);
            assert_eq!(sub_req, Request::Subscribe { events: SUBSCRIBED_TOPICS.to_vec() });

            event_stream
                .write_all(&encode_line(&Reply::Ok(Response::Subscribed)))
                .expect("write subscribed");
            event_stream.flush().expect("flush subscribed");

            for _ in 0..6 {
                let (mut cmd_stream, _) = listener.accept().expect("accept snapshot");
                let req = read_json_line(&mut cmd_stream);
                let reply = match req {
                    Request::Workspaces => Reply::Ok(Response::Workspaces(vec![])),
                    Request::Windows => Reply::Ok(Response::Windows(vec![])),
                    Request::FocusedWindow { .. } => Reply::Ok(Response::FocusedWindow(None)),
                    Request::Outputs => Reply::Ok(Response::Outputs(vec![])),
                    Request::GetNightLight => {
                        Reply::Ok(Response::NightLight(NightLightInfo::default()))
                    }
                    Request::ConfigErrors => Reply::Ok(Response::ConfigErrors(Vec::new())),
                    other => panic!("unexpected req: {other:?}"),
                };
                cmd_stream
                    .write_all(&encode_line(&reply))
                    .expect("write reply");
                cmd_stream.flush().expect("flush reply");
            }

            event_stream
                .write_all(&encode_line(&Event::Anr { windows: server_anr }))
                .expect("write anr event");
            event_stream.flush().expect("flush anr event");

            eof_rx.recv().expect("wait for eof signal");
            drop(event_stream);
        });

        let mut client = TemaIpcClient::new(sock_path);
        assert!(client.try_connect(Instant::now()));

        wait_readable(client.as_raw_fd().expect("connected fd"));
        assert!(client.drain_events(Instant::now()));
        assert_eq!(client.state().anr_windows, anr);

        eof_tx.send(()).expect("trigger eof");
        wait_readable(client.as_raw_fd().expect("connected fd"));
        assert!(client.drain_events(Instant::now()));
        assert!(!client.is_connected());
        assert!(client.state().anr_windows.is_empty());

        server.join().expect("server thread");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_event_session_lock_updates_state_and_reconnect_clears() {
        let mut state = TemaState::default();
        assert!(!state.session_locked);
        assert!(!apply_event(&mut state, Event::SessionLock { locked: false }));
        assert!(apply_event(&mut state, Event::SessionLock { locked: true }));
        assert!(state.session_locked);
        assert!(!apply_event(&mut state, Event::SessionLock { locked: true }));
        assert!(apply_event(&mut state, Event::SessionLock { locked: false }));
        assert!(!state.session_locked);

        let dir = unique_temp_dir("ipc-session-lock");
        let sock_path = dir.join("tema.ipc.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind mock listener");

        let (eof_tx, eof_rx) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut event_stream, _) = listener.accept().expect("accept subscribe");
            let sub_req = read_json_line(&mut event_stream);
            assert_eq!(sub_req, Request::Subscribe { events: SUBSCRIBED_TOPICS.to_vec() });

            event_stream
                .write_all(&encode_line(&Reply::Ok(Response::Subscribed)))
                .expect("write subscribed");
            event_stream.flush().expect("flush subscribed");

            for _ in 0..6 {
                let (mut cmd_stream, _) = listener.accept().expect("accept snapshot");
                let req = read_json_line(&mut cmd_stream);
                let reply = match req {
                    Request::Workspaces => Reply::Ok(Response::Workspaces(vec![])),
                    Request::Windows => Reply::Ok(Response::Windows(vec![])),
                    Request::FocusedWindow { .. } => Reply::Ok(Response::FocusedWindow(None)),
                    Request::Outputs => Reply::Ok(Response::Outputs(vec![])),
                    Request::GetNightLight => {
                        Reply::Ok(Response::NightLight(NightLightInfo::default()))
                    }
                    Request::ConfigErrors => Reply::Ok(Response::ConfigErrors(Vec::new())),
                    other => panic!("unexpected req: {other:?}"),
                };
                cmd_stream
                    .write_all(&encode_line(&reply))
                    .expect("write reply");
                cmd_stream.flush().expect("flush reply");
            }

            event_stream
                .write_all(&encode_line(&Event::SessionLock { locked: true }))
                .expect("write session_lock event");
            event_stream.flush().expect("flush session_lock event");

            eof_rx.recv().expect("wait for eof signal");
            drop(event_stream);
        });

        let mut client = TemaIpcClient::new(sock_path);
        assert!(client.try_connect(Instant::now()));

        wait_readable(client.as_raw_fd().expect("connected fd"));
        assert!(client.drain_events(Instant::now()));
        assert!(client.state().session_locked);

        eof_tx.send(()).expect("trigger eof");
        wait_readable(client.as_raw_fd().expect("connected fd"));
        assert!(client.drain_events(Instant::now()));
        assert!(!client.is_connected());
        assert!(!client.state().session_locked);

        server.join().expect("server thread");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_event_keyboard_state_updates_state_and_reconnect_clears() {
        let mut state = TemaState::default();
        assert_eq!(state.keyboard_state, None);

        let kbd = KeyboardStateInfo {
            seat: "seat0".to_string(),
            layout_index: 1,
            layout_name: "French".to_string(),
            caps_lock: true,
            num_lock: false,
        };
        assert!(apply_event(&mut state, Event::KeyboardState(kbd.clone())));
        assert_eq!(state.keyboard_state.as_ref(), Some(&kbd));
        assert!(!apply_event(&mut state, Event::KeyboardState(kbd.clone())));

        let dir = unique_temp_dir("ipc-keyboard-state");
        let sock_path = dir.join("tema.ipc.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind mock listener");

        let (eof_tx, eof_rx) = mpsc::channel::<()>();
        let server_kbd = kbd.clone();
        let server = std::thread::spawn(move || {
            let (mut event_stream, _) = listener.accept().expect("accept subscribe");
            let sub_req = read_json_line(&mut event_stream);
            assert_eq!(sub_req, Request::Subscribe { events: SUBSCRIBED_TOPICS.to_vec() });

            event_stream
                .write_all(&encode_line(&Reply::Ok(Response::Subscribed)))
                .expect("write subscribed");
            event_stream.flush().expect("flush subscribed");

            for _ in 0..6 {
                let (mut cmd_stream, _) = listener.accept().expect("accept snapshot");
                let req = read_json_line(&mut cmd_stream);
                let reply = match req {
                    Request::Workspaces => Reply::Ok(Response::Workspaces(vec![])),
                    Request::Windows => Reply::Ok(Response::Windows(vec![])),
                    Request::FocusedWindow { .. } => Reply::Ok(Response::FocusedWindow(None)),
                    Request::Outputs => Reply::Ok(Response::Outputs(vec![])),
                    Request::GetNightLight => {
                        Reply::Ok(Response::NightLight(NightLightInfo::default()))
                    }
                    Request::ConfigErrors => Reply::Ok(Response::ConfigErrors(Vec::new())),
                    other => panic!("unexpected req: {other:?}"),
                };
                cmd_stream
                    .write_all(&encode_line(&reply))
                    .expect("write reply");
                cmd_stream.flush().expect("flush reply");
            }

            event_stream
                .write_all(&encode_line(&Event::KeyboardState(server_kbd)))
                .expect("write keyboard_state event");
            event_stream.flush().expect("flush keyboard_state event");

            eof_rx.recv().expect("wait for eof signal");
            drop(event_stream);
        });

        let mut client = TemaIpcClient::new(sock_path);
        assert!(client.try_connect(Instant::now()));

        wait_readable(client.as_raw_fd().expect("connected fd"));
        assert!(client.drain_events(Instant::now()));
        assert_eq!(client.state().keyboard_state.as_ref(), Some(&kbd));

        eof_tx.send(()).expect("trigger eof");
        wait_readable(client.as_raw_fd().expect("connected fd"));
        assert!(client.drain_events(Instant::now()));
        assert!(!client.is_connected());
        assert_eq!(client.state().keyboard_state, None);

        server.join().expect("server thread");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_output_power_sends_expected_request() {
        let dir = unique_temp_dir("ipc-set-output-power");
        let sock_path = dir.join("tema.ipc.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind mock listener");
        let (done_tx, done_rx) = mpsc::channel::<Request>();

        let server = std::thread::spawn(move || {
            for idx in 0..3 {
                let (mut cmd_stream, _) = listener.accept().expect("accept cmd");
                let req = read_json_line(&mut cmd_stream);
                let reply = if idx < 2 {
                    Reply::Ok(Response::Done)
                } else {
                    Reply::Ok(Response::Outputs(vec![]))
                };
                cmd_stream
                    .write_all(&encode_line(&reply))
                    .expect("write cmd reply");
                cmd_stream.flush().expect("flush cmd reply");
                done_tx.send(req).expect("send recorded request");
            }
        });

        let client = TemaIpcClient::new(sock_path);
        client
            .set_output_power(Some("eDP-1"), false)
            .expect("set_output_power single output off");
        assert_eq!(
            done_rx.recv().expect("recv req 1"),
            Request::SetOutputPower { output: Some("eDP-1".to_string()), on: false }
        );

        client
            .set_output_power(None, true)
            .expect("set_output_power all outputs on");
        assert_eq!(
            done_rx.recv().expect("recv req 2"),
            Request::SetOutputPower { output: None, on: true }
        );

        let err = client
            .set_output_power(None, false)
            .expect_err("unexpected reply must fail");
        assert!(err.contains("unexpected set_output_power reply"), "unexpected error: {err}");
        assert_eq!(
            done_rx.recv().expect("recv req 3"),
            Request::SetOutputPower { output: None, on: false }
        );

        server.join().expect("server thread");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ipc_sends_toggle_and_cycle_monocle_requests() {
        let dir = unique_temp_dir("ipc-monocle");
        let sock_path = dir.join("tema.ipc.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind mock listener");
        let (done_tx, done_rx) = mpsc::channel::<(String, Request)>();

        let server = std::thread::spawn(move || {
            for _ in 0..4 {
                let (mut cmd_stream, _) = listener.accept().expect("accept cmd");
                let mut line = String::new();
                BufReader::new(&mut cmd_stream)
                    .read_line(&mut line)
                    .expect("read request line");
                let trimmed = line.trim().to_string();
                let req = serde_json::from_str::<Request>(&trimmed).expect("parse request");
                cmd_stream
                    .write_all(&encode_line(&Reply::Ok(Response::Done)))
                    .expect("write cmd reply");
                cmd_stream.flush().expect("flush cmd reply");
                done_tx.send((trimmed, req)).expect("send recorded request");
            }
        });

        let client = TemaIpcClient::new(sock_path);

        client
            .toggle_monocle(Some("DP-1"))
            .expect("toggle_monocle(Some)");
        let (raw, req) = done_rx.recv().expect("recv req 1");
        assert_eq!(raw, r#"{"request":"toggle_monocle","output":"DP-1"}"#);
        assert_eq!(req, Request::ToggleMonocle { output: Some("DP-1".to_string()) });

        client.toggle_monocle(None).expect("toggle_monocle(None)");
        let (raw, req) = done_rx.recv().expect("recv req 2");
        assert_eq!(raw, r#"{"request":"toggle_monocle"}"#);
        assert_eq!(req, Request::ToggleMonocle { output: None });

        client
            .cycle_monocle(Some("eDP-1"), false)
            .expect("cycle_monocle(Some, false)");
        let (raw, req) = done_rx.recv().expect("recv req 3");
        assert_eq!(raw, r#"{"request":"cycle_monocle","output":"eDP-1"}"#);
        assert_eq!(
            req,
            Request::CycleMonocle { output: Some("eDP-1".to_string()), reverse: false }
        );

        client
            .cycle_monocle(None, true)
            .expect("cycle_monocle(None, true)");
        let (raw, req) = done_rx.recv().expect("recv req 4");
        assert_eq!(raw, r#"{"request":"cycle_monocle","reverse":true}"#);
        assert_eq!(req, Request::CycleMonocle { output: None, reverse: true });

        server.join().expect("server thread");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn topic_scoped_client_subscribes_and_fetches_only_requested_topics() {
        let dir = unique_temp_dir("ipc-topic-scoped");
        let sock_path = dir.join("tema.ipc.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind mock listener");

        let (done_tx, done_rx) = mpsc::channel::<()>();
        let initial_out = sample_output("eDP-1");
        let mut unpowered_out = sample_output("eDP-1");
        unpowered_out.powered = false;
        let expected_unpowered = unpowered_out.clone();

        let server = std::thread::spawn(move || {
            let (mut event_stream, _) = listener.accept().expect("accept subscribe");
            let sub_req = read_json_line(&mut event_stream);
            assert_eq!(sub_req, Request::Subscribe { events: vec![Topic::Outputs] });

            event_stream
                .write_all(&encode_line(&Reply::Ok(Response::Subscribed)))
                .expect("write subscribed");
            event_stream.flush().expect("flush subscribed");

            // Only Request::Outputs should arrive — no Workspaces/Windows/FocusedWindow/NightLight/ConfigErrors.
            let (mut cmd_stream, _) = listener.accept().expect("accept outputs snapshot");
            let req = read_json_line(&mut cmd_stream);
            assert_eq!(req, Request::Outputs);
            cmd_stream
                .write_all(&encode_line(&Reply::Ok(Response::Outputs(vec![initial_out]))))
                .expect("write outputs reply");
            cmd_stream.flush().expect("flush outputs reply");

            event_stream
                .write_all(&encode_line(&Event::Outputs { outputs: vec![unpowered_out] }))
                .expect("write outputs event");
            event_stream.flush().expect("flush outputs event");

            done_rx.recv().expect("wait for client check");
            drop(event_stream);
        });

        let mut client = TemaIpcClient::new_with_topics(sock_path, vec![Topic::Outputs]);
        assert!(client.try_connect(Instant::now()));
        assert_eq!(client.state().outputs.len(), 1);
        assert!(client.state().outputs[0].powered);

        wait_readable(client.as_raw_fd().expect("connected fd"));
        assert!(client.drain_events(Instant::now()));
        assert_eq!(client.state().outputs, vec![expected_unpowered]);

        done_tx.send(()).expect("signal server finish");
        server.join().expect("server thread");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
