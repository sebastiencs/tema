//! One IPC client.
//!
//! Reads are `ReadSome` into a 4 KiB buffer, the same stream read X11 uses.
//! Wayland clients use `Recvmsg` because those sockets carry file descriptors;
//! this one does not. `Write` is the matching stream write: the ring retries a
//! short write before the completion, and [`IpcConnection::note_written`] still
//! drops only the prefix a completion reports.
//!
//! A line that is not UTF-8 closes the connection. Those bytes are not a
//! request, so there is no error reply to send.

use std::{
    collections::{BTreeSet, VecDeque},
    io::ErrorKind,
    os::fd::{AsRawFd, OwnedFd},
    rc::Rc,
};

use crate::{
    io_uring::{
        model::IoUringAction,
        ring::{ReadWriteCompleted, RingId},
    },
    runner::{Dispatcher, Model, ModelAction, Redispatcher},
    state::State,
};

use super::{
    proto::{self, Reply, Request, Response, Version, PROTOCOL_VERSION},
    server::IpcServerAction,
    snapshot, TopicMask,
};

/// Bytes requested by each `ReadSome`.
const READ_LEN: usize = 4 * 1024;

/// Pending outgoing bytes, including the write that is in flight.
const MAX_QUEUED: usize = 1024 * 1024;

/// Retain at most this many bytes of spare capacity in `out_queue` once drained empty.
const OUT_QUEUE_SHRINK_THRESHOLD: usize = 4 * 1024;

model_instance_id!(pub(crate) IpcConnectionId => IpcConnection);

pub(crate) struct IpcConnection {
    id: IpcConnectionId,
    fd: OwnedFd,
    lines: proto::LineBuffer,
    out_queue: VecDeque<u8>,
    write_in_flight: bool,
    /// Prefix of `out_queue` submitted to the current `Write`.
    inflight_len: usize,
    read_op_id: Option<RingId>,
    write_op_id: Option<RingId>,
    closing: bool,
    /// `None` until subscribe. `Some` empty set means every topic.
    subscribed: Option<BTreeSet<proto::Topic>>,
}

pub(crate) enum IpcConnectionAction {
    Start,
    Read {
        buffer: Box<[u8]>,
    },
    ReadFailed {
        error: std::io::Error,
    },
    Written {
        written: usize,
    },
    WriteFailed {
        error: std::io::Error,
    },
    /// One encoded event line, shared by every subscriber of that topic.
    Send(Rc<[u8]>),
    Stop,
}

impl ModelAction for IpcConnectionAction {}

impl IpcConnection {
    pub(crate) fn new(id: IpcConnectionId, fd: OwnedFd) -> Self {
        Self {
            id,
            fd,
            lines: proto::LineBuffer::default(),
            out_queue: VecDeque::new(),
            write_in_flight: false,
            inflight_len: 0,
            read_op_id: None,
            write_op_id: None,
            closing: false,
            subscribed: None,
        }
    }

    fn arm_read(&mut self, dispatcher: &mut Dispatcher) {
        if self.closing || self.read_op_id.is_some() {
            return;
        }
        let read_op_id = RingId::fresh();
        self.read_op_id = Some(read_op_id);
        let id = self.id;
        dispatcher.dispatch(IoUringAction::ReadSome {
            id: Some(read_op_id),
            fd: self.fd.as_raw_fd(),
            offset: 0,
            length: READ_LEN,
            dispatch_to: Redispatcher::to_instance(id, |result| match result {
                Ok(ReadWriteCompleted { buffer, .. }) => IpcConnectionAction::Read { buffer },
                Err(error) => IpcConnectionAction::ReadFailed { error },
            }),
        });
    }

    fn pump_write(&mut self, dispatcher: &mut Dispatcher) {
        let Some(buffer) = self.take_write() else {
            return;
        };
        let write_op_id = RingId::fresh();
        self.write_op_id = Some(write_op_id);
        let id = self.id;
        dispatcher.dispatch(IoUringAction::Write {
            id: Some(write_op_id),
            fd: self.fd.as_raw_fd(),
            offset: 0,
            buffer,
            dispatch_to: Redispatcher::to_instance(id, |result| match result {
                Ok(ReadWriteCompleted { buffer, .. }) => {
                    IpcConnectionAction::Written { written: buffer.len() }
                }
                Err(error) => IpcConnectionAction::WriteFailed { error },
            }),
        });
    }

    /// Copies the queued bytes into the one in-flight write. Bytes appended
    /// while that write is outstanding stay behind the copied prefix.
    fn take_write(&mut self) -> Option<Box<[u8]>> {
        if self.closing || self.write_in_flight || self.out_queue.is_empty() {
            return None;
        }
        self.write_in_flight = true;
        self.inflight_len = self.out_queue.len();
        Some(self.out_queue.make_contiguous().to_vec().into_boxed_slice())
    }

    /// Drops the first `written` bytes of the in-flight prefix. A short write
    /// leaves the rest at the front of the queue.
    fn note_written(&mut self, written: usize) {
        if !self.write_in_flight {
            return;
        }
        let written = written.min(self.inflight_len);
        self.out_queue.drain(..written);
        if self.out_queue.is_empty() && self.out_queue.capacity() > OUT_QUEUE_SHRINK_THRESHOLD {
            self.out_queue.shrink_to(OUT_QUEUE_SHRINK_THRESHOLD);
        }
        self.inflight_len = 0;
        self.write_in_flight = false;
    }

    /// Appends `bytes` when they fit in [`MAX_QUEUED`]. `false` means the
    /// caller closes the connection.
    fn enqueue(&mut self, bytes: &[u8]) -> bool {
        if bytes.len() > MAX_QUEUED || self.out_queue.len() > MAX_QUEUED - bytes.len() {
            return false;
        }
        self.out_queue.extend(bytes);
        true
    }

    /// Pushes stream bytes, answers each finished line, and reports whether
    /// the connection should stay open.
    fn ingest(&mut self, state: &mut State, bytes: &[u8], dispatcher: &mut Dispatcher) -> bool {
        self.lines.push(bytes);
        loop {
            match self.lines.next_line() {
                Ok(None) => return true,
                Ok(Some(line)) => {
                    if !self.answer(state, &line, dispatcher) {
                        return false;
                    }
                }
                Err(error) => {
                    log::warn!("ipc connection {:?} closed: {error}", self.id);
                    return false;
                }
            }
        }
    }

    fn answer(&mut self, state: &mut State, line: &str, dispatcher: &mut Dispatcher) -> bool {
        if self.subscribed.is_some() {
            return self.enqueue_or_close(&proto::encode_line(&Reply::Error(
                "connection is subscribed".to_string(),
            )));
        }
        match serde_json::from_str::<Request>(line) {
            Ok(Request::Subscribe { events }) => self.subscribe(state, &events, dispatcher),
            Ok(Request::SetOutputPower { output, on }) => {
                let reply = match crate::output_power::outputs_by_name(state, output.as_deref()) {
                    Ok(_) => {
                        dispatcher.dispatch(IpcServerAction::SetOutputPower { output, on });
                        Reply::Ok(Response::Done)
                    }
                    Err(error) => Reply::Error(error),
                };
                self.enqueue_or_close(&proto::encode_line(&reply))
            }
            Ok(Request::MoveDevice { device, seat }) => {
                let reply = match crate::seats::check_move_device(state, &device, &seat) {
                    Ok(()) => {
                        dispatcher.dispatch(IpcServerAction::MoveDevice { device, seat });
                        Reply::Ok(Response::Done)
                    }
                    Err(error) => Reply::Error(error),
                };
                self.enqueue_or_close(&proto::encode_line(&reply))
            }
            Ok(Request::SetNightLight { enabled, temperature, brightness }) => {
                let validated_temp = match temperature {
                    Some(temp) => crate::night_light::validate_temperature(temp).map(Some),
                    None => Ok(None),
                };
                let validated_brightness = match brightness {
                    Some(b) => crate::night_light::NightBrightness::from_f32(b).map(Some),
                    None => Ok(None),
                };
                let reply = match (validated_temp, validated_brightness) {
                    (Ok(temperature), Ok(brightness)) => {
                        dispatcher.dispatch(IpcServerAction::SetNightLight {
                            enabled,
                            temperature,
                            brightness,
                        });
                        Reply::Ok(Response::Done)
                    }
                    (Err(error), _) | (_, Err(error)) => Reply::Error(error),
                };
                self.enqueue_or_close(&proto::encode_line(&reply))
            }
            Ok(Request::ToggleNightLight) => {
                dispatcher.dispatch(IpcServerAction::ToggleNightLight);
                self.enqueue_or_close(&proto::encode_line(&Reply::Ok(Response::Done)))
            }
            Ok(Request::SwitchWorkspace { index }) => {
                let reply = if index == 0 {
                    Reply::Error("workspace index must be >= 1".to_string())
                } else {
                    dispatcher.dispatch(IpcServerAction::SwitchWorkspace { index });
                    Reply::Ok(Response::Done)
                };
                self.enqueue_or_close(&proto::encode_line(&reply))
            }
            Ok(Request::FocusWindow { id }) => {
                let reply = match state
                    .window_from_ipc_id(id)
                    .and_then(|window| crate::capture::toplevel_key_for_window(state, window))
                {
                    Some(_) => {
                        dispatcher.dispatch(IpcServerAction::FocusWindow { id });
                        Reply::Ok(Response::Done)
                    }
                    None => Reply::Error("no such window".to_string()),
                };
                self.enqueue_or_close(&proto::encode_line(&reply))
            }
            Ok(Request::WaitWindow { id }) => self.dispatch_window_action(
                state,
                id,
                IpcServerAction::WaitWindow { id },
                dispatcher,
            ),
            Ok(Request::KillWindow { id }) => self.dispatch_window_action(
                state,
                id,
                IpcServerAction::KillWindow { id },
                dispatcher,
            ),
            Ok(Request::CreateVirtualOutput { name, width, height, refresh_mhz, scale }) => {
                let reply = match crate::virtual_output::create_virtual_output(
                    state,
                    dispatcher,
                    name,
                    width,
                    height,
                    refresh_mhz.unwrap_or(60_000),
                    scale,
                    None,
                ) {
                    Ok((_, created_name)) => {
                        super::mark_dirty_topics(
                            state,
                            dispatcher,
                            TopicMask::OUTPUTS | TopicMask::WORKSPACES,
                        );
                        Reply::Ok(Response::VirtualOutputCreated { name: created_name })
                    }
                    Err(msg) => Reply::Error(msg),
                };
                self.enqueue_or_close(&proto::encode_line(&reply))
            }
            Ok(Request::RemoveVirtualOutput { name }) => {
                let reply =
                    match crate::virtual_output::remove_virtual_output(state, dispatcher, &name) {
                        Ok(()) => {
                            super::mark_dirty_topics(
                                state,
                                dispatcher,
                                TopicMask::OUTPUTS
                                    | TopicMask::WORKSPACES
                                    | TopicMask::WINDOWS
                                    | TopicMask::FOCUSED_WINDOW,
                            );
                            Reply::Ok(Response::Done)
                        }
                        Err(msg) => Reply::Error(msg),
                    };
                self.enqueue_or_close(&proto::encode_line(&reply))
            }
            Ok(Request::SetOutputMirror { output, source }) => {
                let reply = match state.set_output_mirror(&output, source.as_deref(), dispatcher) {
                    Ok(()) => {
                        super::mark_dirty_topics(
                            state,
                            dispatcher,
                            TopicMask::OUTPUTS
                                | TopicMask::WORKSPACES
                                | TopicMask::WINDOWS
                                | TopicMask::FOCUSED_WINDOW,
                        );
                        Reply::Ok(Response::Done)
                    }
                    Err(msg) => Reply::Error(msg),
                };
                self.enqueue_or_close(&proto::encode_line(&reply))
            }
            Ok(Request::SetOutputEnabled { output, enabled }) => {
                let reply = match crate::output_management::set_output_enabled_transient(
                    state, dispatcher, &output, enabled,
                ) {
                    Ok(()) => Reply::Ok(Response::Done),
                    Err(msg) => Reply::Error(msg),
                };
                self.enqueue_or_close(&proto::encode_line(&reply))
            }
            Ok(Request::RegisterGlobalShortcuts { session_id, shortcuts }) => {
                state
                    .global_shortcuts
                    .register_session(session_id, shortcuts);
                self.enqueue_or_close(&proto::encode_line(&Reply::Ok(Response::Done)))
            }
            Ok(Request::UnregisterGlobalShortcuts { session_id }) => {
                state.global_shortcuts.unregister_session(&session_id);
                self.enqueue_or_close(&proto::encode_line(&Reply::Ok(Response::Done)))
            }
            Ok(Request::ToggleMonocle { output }) => {
                let reply = match crate::output_power::outputs_by_name(state, output.as_deref()) {
                    Ok(_) => {
                        dispatcher.dispatch(IpcServerAction::ToggleMonocle { output });
                        Reply::Ok(Response::Done)
                    }
                    Err(error) => Reply::Error(error),
                };
                self.enqueue_or_close(&proto::encode_line(&reply))
            }
            Ok(Request::CycleMonocle { output, reverse }) => {
                let reply = match crate::output_power::outputs_by_name(state, output.as_deref()) {
                    Ok(_) => {
                        dispatcher.dispatch(IpcServerAction::CycleMonocle { output, reverse });
                        Reply::Ok(Response::Done)
                    }
                    Err(error) => Reply::Error(error),
                };
                self.enqueue_or_close(&proto::encode_line(&reply))
            }
            Ok(Request::ForceFullRedraw { output }) => {
                let reply = match crate::output_power::outputs_by_name(state, output.as_deref()) {
                    Ok(_) => {
                        dispatcher.dispatch(IpcServerAction::ForceFullRedraw { output });
                        Reply::Ok(Response::Done)
                    }
                    Err(error) => Reply::Error(error),
                };
                self.enqueue_or_close(&proto::encode_line(&reply))
            }
            Ok(Request::FocusOutput { output }) => {
                let reply = match crate::output_power::outputs_by_name(state, Some(&output)) {
                    Ok(ids) => match ids.into_iter().next() {
                        Some(output_id) if state.output_bounds(output_id).is_some() => {
                            dispatcher.dispatch(IpcServerAction::FocusOutput { output });
                            Reply::Ok(Response::Done)
                        }
                        _ => Reply::Error(format!(
                            "output `{output}` is mirrored and cannot be focused"
                        )),
                    },
                    Err(error) => Reply::Error(error),
                };
                self.enqueue_or_close(&proto::encode_line(&reply))
            }
            Ok(Request::SetConfigOverride { kdl }) => {
                let reply = match kdl {
                    Some(kdl) => match crate::config::RuntimeConfig::parse_from_str(
                        state.config.path().to_path_buf(),
                        state.config.included_paths().to_vec(),
                        &kdl,
                        &state.xkb,
                    ) {
                        Ok(cfg) => {
                            dispatcher.dispatch(IpcServerAction::SetConfigOverride {
                                id: self.id,
                                config: Some(Box::new(cfg)),
                            });
                            Reply::Ok(Response::Done)
                        }
                        Err(error) => Reply::Error(error.to_string()),
                    },
                    None => {
                        dispatcher.dispatch(IpcServerAction::SetConfigOverride {
                            id: self.id,
                            config: None,
                        });
                        Reply::Ok(Response::Done)
                    }
                };
                self.enqueue_or_close(&proto::encode_line(&reply))
            }
            Ok(request) => {
                self.enqueue_or_close(&proto::encode_line(&handle_request(state, request)))
            }
            Err(_) => {
                self.enqueue_or_close(&proto::encode_line(&Reply::Error(request_error(line))))
            }
        }
    }

    fn dispatch_window_action(
        &mut self,
        state: &State,
        id: u64,
        action: IpcServerAction,
        dispatcher: &mut Dispatcher,
    ) -> bool {
        let reply = if state.window_from_ipc_id(id).is_some() {
            dispatcher.dispatch(action);
            Reply::Ok(Response::Done)
        } else {
            Reply::Error("no such window".to_string())
        };
        self.enqueue_or_close(&proto::encode_line(&reply))
    }

    /// Empty `events` subscribes to every topic. The reply is `subscribed`,
    /// then one event per topic in request order. The all-topic order is
    /// focused window, workspaces, outputs, night light.
    fn subscribe(
        &mut self,
        state: &State,
        events: &[proto::Topic],
        dispatcher: &mut Dispatcher,
    ) -> bool {
        let topics: BTreeSet<_> = events.iter().copied().collect();
        let mask = super::TopicMask::for_subscriber(&topics);
        let mut initial = snapshot::IpcSnapshot::default();
        snapshot::update_topics(state, &mut initial, mask);
        let mut bytes = proto::encode_line(&Reply::Ok(Response::Subscribed));
        for topic in initial_topics(events) {
            let event = match topic {
                proto::Topic::PresentationStats => {
                    proto::Event::PresentationStats(snapshot::presentation_stats(state))
                }
                _ => match snapshot::topic(&initial, topic) {
                    Some(event) => event,
                    None => continue,
                },
            };
            bytes.extend(proto::encode_line(&event));
        }
        if !self.enqueue_or_close(&bytes) {
            return false;
        }
        self.subscribed = Some(topics.clone());
        dispatcher.dispatch(IpcServerAction::Subscribed { id: self.id, topics });
        true
    }

    fn enqueue_or_close(&mut self, bytes: &[u8]) -> bool {
        if self.enqueue(bytes) {
            return true;
        }
        log::warn!(
            "ipc connection {:?} outgoing queue exceeded {MAX_QUEUED} bytes, closing",
            self.id
        );
        false
    }

    /// Bytes waiting to be written. Drops an in-flight write marker so a test
    /// can read the queue without a ring completion.
    #[cfg(test)]
    pub(crate) fn take_queued(&mut self) -> Vec<u8> {
        self.write_in_flight = false;
        self.inflight_len = 0;
        self.out_queue.drain(..).collect()
    }

    fn close(&mut self, dispatcher: &mut Dispatcher) {
        let notify = !self.closing;
        self.halt(dispatcher);
        if notify {
            dispatcher.dispatch(IpcServerAction::ConnectionClosed { id: self.id });
        }
    }

    fn halt(&mut self, dispatcher: &mut Dispatcher) {
        self.closing = true;
        self.out_queue.clear();
        self.out_queue.shrink_to(0);
        self.write_in_flight = false;
        self.inflight_len = 0;
        if let Some(read_op_id) = self.read_op_id.take() {
            dispatcher.dispatch(IoUringAction::Cancel { target: read_op_id });
        }
        if let Some(write_op_id) = self.write_op_id.take() {
            dispatcher.dispatch(IoUringAction::Cancel { target: write_op_id });
        }
    }
}

/// Handle a parsed read-only request (preserving `handle_line`'s exact
/// behavior for all `Request` variants, including `Subscribe` returning
/// `Reply::Ok(Response::Subscribed)` and other connection-requiring variants
/// returning `Reply::Error`).
fn handle_request(state: &State, request: Request) -> Reply {
    match request {
        Request::Version => Reply::Ok(Response::Version(Version {
            compositor: env!("CARGO_PKG_VERSION").to_string(),
            protocol: PROTOCOL_VERSION,
        })),
        Request::Info => Reply::Ok(Response::Info(snapshot::system_info(state))),
        Request::Outputs => Reply::Ok(Response::Outputs(snapshot::outputs(state))),
        Request::Workspaces => Reply::Ok(Response::Workspaces(snapshot::workspaces(state))),
        Request::Windows => Reply::Ok(Response::Windows(snapshot::windows(state))),
        Request::FocusedWindow { seat: None } => {
            Reply::Ok(Response::FocusedWindow(snapshot::focused_window(state)))
        }
        Request::FocusedWindow { seat: Some(seat) } => {
            match snapshot::focused_window_on(state, &seat) {
                Ok(window) => Reply::Ok(Response::FocusedWindow(window)),
                Err(error) => Reply::Error(error),
            }
        }
        Request::Seats => Reply::Ok(Response::Seats(snapshot::seats(state))),
        Request::MoveDevice { .. } => Reply::Error("move_device needs a connection".to_string()),
        Request::Subscribe { .. } => Reply::Ok(Response::Subscribed),
        Request::SetOutputPower { .. } => {
            Reply::Error("set_output_power needs a connection".to_string())
        }
        Request::WindowIcon { id, size, scale } => {
            match snapshot::window_icon(state, id, size, scale) {
                Ok(icon) => Reply::Ok(Response::WindowIcon(icon)),
                Err(error) => Reply::Error(error),
            }
        }
        Request::GetNightLight => Reply::Ok(Response::NightLight(snapshot::night_light(state))),
        Request::SetNightLight { .. } => {
            Reply::Error("set_night_light needs a connection".to_string())
        }
        Request::ToggleNightLight => {
            Reply::Error("toggle_night_light needs a connection".to_string())
        }
        Request::SwitchWorkspace { .. } => {
            Reply::Error("switch_workspace needs a connection".to_string())
        }
        Request::FocusWindow { .. } => Reply::Error("focus_window needs a connection".to_string()),
        Request::WaitWindow { .. } => Reply::Error("wait_window needs a connection".to_string()),
        Request::KillWindow { .. } => Reply::Error("kill_window needs a connection".to_string()),
        Request::ConfigErrors => Reply::Ok(Response::ConfigErrors(snapshot::config_errors(state))),
        Request::CreateVirtualOutput { .. } => {
            Reply::Error("create_virtual_output needs a connection".to_string())
        }
        Request::RemoveVirtualOutput { .. } => {
            Reply::Error("remove_virtual_output needs a connection".to_string())
        }
        Request::SetOutputMirror { .. } => {
            Reply::Error("set_output_mirror needs a connection".to_string())
        }
        Request::SetOutputEnabled { .. } => {
            Reply::Error("set_output_enabled needs a connection".to_string())
        }
        Request::RegisterGlobalShortcuts { .. } => {
            Reply::Error("register_global_shortcuts needs a connection".to_string())
        }
        Request::UnregisterGlobalShortcuts { .. } => {
            Reply::Error("unregister_global_shortcuts needs a connection".to_string())
        }
        Request::ToggleMonocle { .. } => {
            Reply::Error("toggle_monocle needs a connection".to_string())
        }
        Request::CycleMonocle { .. } => {
            Reply::Error("cycle_monocle needs a connection".to_string())
        }
        Request::PresentationStats => {
            Reply::Ok(Response::PresentationStats(snapshot::presentation_stats(state)))
        }
        Request::ForceFullRedraw { .. } => {
            Reply::Error("force_full_redraw needs a connection".to_string())
        }
        Request::FocusOutput { .. } => Reply::Error("focus_output needs a connection".to_string()),
        Request::SetConfigOverride { .. } => {
            Reply::Error("set_config_override needs a connection".to_string())
        }
    }
}

/// One request line, encoded as the reply line. A parse failure stays on the
/// connection; [`proto::LineError::TooLong`] and [`proto::LineError::InvalidUtf8`]
/// never reach this function.
pub(crate) fn handle_line(state: &State, line: &str) -> Vec<u8> {
    let reply = match serde_json::from_str::<Request>(line) {
        Ok(request) => handle_request(state, request),
        Err(_) => Reply::Error(request_error(line)),
    };
    proto::encode_line(&reply)
}

/// Topics named in the request, in that order, without duplicates.
/// An empty request is every topic.
fn initial_topics(events: &[proto::Topic]) -> Vec<proto::Topic> {
    if events.is_empty() {
        return vec![
            proto::Topic::FocusedWindow,
            proto::Topic::Workspaces,
            proto::Topic::Outputs,
            proto::Topic::NightLight,
        ];
    }
    let mut seen = BTreeSet::new();
    events
        .iter()
        .copied()
        .filter(|topic| seen.insert(*topic))
        .collect()
}

fn request_error(line: &str) -> String {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return "malformed request".to_string();
    };
    let Some(name) = value.get("request").and_then(|request| request.as_str()) else {
        return "malformed request".to_string();
    };
    match name {
        "version"
        | "info"
        | "outputs"
        | "workspaces"
        | "windows"
        | "focused_window"
        | "subscribe"
        | "window_icon"
        | "set_output_power"
        | "seats"
        | "move_device"
        | "get_night_light"
        | "set_night_light"
        | "toggle_night_light"
        | "switch_workspace"
        | "focus_window"
        | "wait_window"
        | "kill_window"
        | "config_errors"
        | "create_virtual_output"
        | "remove_virtual_output"
        | "set_output_mirror"
        | "set_output_enabled"
        | "register_global_shortcuts"
        | "unregister_global_shortcuts"
        | "toggle_monocle"
        | "cycle_monocle"
        | "presentation_stats"
        | "force_full_redraw"
        | "focus_output"
        | "set_config_override" => "malformed request".to_string(),
        other => format!("unknown request `{other}`"),
    }
}

impl Model for IpcConnection {
    type State = State;
    type Action = IpcConnectionAction;

    const START: Option<Self::Action> = Some(IpcConnectionAction::Start);
    const STOP: Option<Self::Action> = Some(IpcConnectionAction::Stop);

    fn process(
        &mut self,
        state: &mut State,
        action: Self::Action,
        dispatcher: &mut Dispatcher,
    ) -> std::result::Result<(), crate::runner::ModelFailure> {
        match action {
            IpcConnectionAction::Start => self.arm_read(dispatcher),
            IpcConnectionAction::Read { buffer } => {
                self.read_op_id = None;
                if self.closing {
                    return Ok(());
                }
                if buffer.is_empty() {
                    log::debug!("ipc connection {:?} closed", self.id);
                    self.close(dispatcher);
                    return Ok(());
                }
                if !self.ingest(state, &buffer, dispatcher) {
                    self.close(dispatcher);
                    return Ok(());
                }
                self.arm_read(dispatcher);
                self.pump_write(dispatcher);
            }
            IpcConnectionAction::ReadFailed { error } => {
                self.read_op_id = None;
                if self.closing {
                    return Ok(());
                }
                if error.kind() == ErrorKind::UnexpectedEof {
                    log::debug!("ipc connection {:?} closed", self.id);
                } else {
                    log::warn!("ipc connection {:?} read failed: {error}", self.id);
                }
                self.close(dispatcher);
            }
            IpcConnectionAction::Written { written } => {
                self.write_op_id = None;
                if self.closing {
                    return Ok(());
                }
                self.note_written(written);
                self.pump_write(dispatcher);
            }
            IpcConnectionAction::Send(bytes) => {
                if self.closing {
                    return Ok(());
                }
                if !self.enqueue_or_close(&bytes) {
                    self.close(dispatcher);
                    return Ok(());
                }
                self.pump_write(dispatcher);
            }
            IpcConnectionAction::WriteFailed { error } => {
                self.write_op_id = None;
                if self.closing {
                    return Ok(());
                }
                log::warn!("ipc connection {:?} write failed: {error}", self.id);
                self.close(dispatcher);
            }
            IpcConnectionAction::Stop => self.halt(dispatcher),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::OwnedFd;

    use super::{
        handle_line,
        proto::{self, Reply, Response},
        snapshot, IpcConnection, IpcConnectionAction, IpcConnectionId, TopicMask, MAX_QUEUED,
    };

    use crate::{
        io_uring::model::IoUringAction,
        ipc::IpcServerAction,
        runner::{Dispatcher, Model},
        test_support::{state_for_tests, test_output_drm1},
    };

    fn open_connection() -> IpcConnection {
        let fd: OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        IpcConnection::new(IpcConnectionId::from(1), fd)
    }

    fn text(bytes: &[u8]) -> &str {
        std::str::from_utf8(bytes).unwrap()
    }

    #[test]
    fn queries_match_the_snapshot_and_bad_lines_stay_open() {
        let state = state_for_tests();
        let version = env!("CARGO_PKG_VERSION");
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"version"}"#)),
            format!("{{\"ok\":{{\"version\":{{\"compositor\":\"{version}\",\"protocol\":1}}}}}}\n"),
        );
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"outputs"}"#)),
            "{\"ok\":{\"outputs\":[]}}\n",
        );
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"workspaces"}"#)),
            "{\"ok\":{\"workspaces\":[]}}\n",
        );
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"windows"}"#)),
            "{\"ok\":{\"windows\":[]}}\n",
        );
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"focused_window"}"#)),
            "{\"ok\":{\"focused_window\":null}}\n",
        );
        assert_eq!(
            handle_line(&state, r#"{"request":"version","extra":true}"#),
            handle_line(&state, r#"{"request":"version"}"#),
        );
        assert_eq!(text(&handle_line(&state, "nope")), "{\"error\":\"malformed request\"}\n");
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"subscribe"}"#)),
            "{\"error\":\"malformed request\"}\n",
        );
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"foo"}"#)),
            "{\"error\":\"unknown request `foo`\"}\n",
        );
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"window_icon"}"#)),
            "{\"error\":\"malformed request\"}\n",
        );
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"subscribe","events":["outputs"]}"#)),
            "{\"ok\":\"subscribed\"}\n",
        );

        let mut state = state_for_tests();
        state.insert_output(test_output_drm1(0, 0, 800, 600));
        let snapshot = snapshot::build(&state);
        assert_eq!(
            handle_line(&state, r#"{"request":"outputs"}"#),
            proto::encode_line(&Reply::Ok(Response::Outputs(snapshot.outputs))),
        );
        assert_eq!(
            handle_line(&state, r#"{"request":"workspaces"}"#),
            proto::encode_line(&Reply::Ok(Response::Workspaces(snapshot.workspaces))),
        );
        assert_eq!(
            handle_line(&state, r#"{"request":"windows"}"#),
            proto::encode_line(&Reply::Ok(Response::Windows(snapshot.windows))),
        );
        assert_eq!(
            handle_line(&state, r#"{"request":"focused_window"}"#),
            proto::encode_line(&Reply::Ok(Response::FocusedWindow(snapshot.focused_window))),
        );
    }

    #[test]
    fn focused_window_for_an_unknown_seat_is_an_error() {
        let state = state_for_tests();
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"focused_window","seat":"nope"}"#)),
            "{\"error\":\"unknown seat `nope`\"}\n"
        );
    }

    #[test]
    fn seats_lists_seat0() {
        let state = state_for_tests();
        let bytes = handle_line(&state, r#"{"request":"seats"}"#);
        assert!(text(&bytes).contains("\"name\":\"seat0\""));
        assert!(bytes.ends_with(b"\n"));
    }

    #[test]
    fn seats_report_a_transient_seat_and_its_origin() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        crate::seats::create_transient_seat(
            &mut state,
            &mut dispatcher,
            crate::clients::ClientId::from_raw(1),
        )
        .unwrap();
        let reply = handle_line(&state, r#"{"request":"seats"}"#);
        let reply = text(&reply);
        assert!(reply.contains(r#""name":"seat0","origin":"default""#), "{reply}");
        assert!(reply.contains(r#""name":"transient-1","origin":"transient""#), "{reply}");
    }

    #[test]
    fn short_write_keeps_the_unwritten_prefix_and_bytes_queued_behind_it() {
        let mut connection = open_connection();
        let mut dispatcher = Dispatcher::default();
        let mut state = state_for_tests();
        assert!(connection.ingest(&mut state, br#"{"request":"version"}"#, &mut dispatcher));
        assert!(connection.take_write().is_none());
        assert!(connection.ingest(&mut state, b"\n{\"request\":\"outputs\"}\n", &mut dispatcher));

        let mut expected = handle_line(&state, r#"{"request":"version"}"#);
        expected.extend(handle_line(&state, r#"{"request":"outputs"}"#));
        let first = connection.take_write().unwrap();
        assert_eq!(&*first, expected);
        assert!(connection.take_write().is_none());

        assert!(connection.enqueue(b"later"));
        connection.note_written(4);
        let mut rest = expected[4..].to_vec();
        rest.extend_from_slice(b"later");
        assert_eq!(connection.out_queue.make_contiguous(), rest.as_slice());
        let second = connection.take_write().unwrap();
        assert_eq!(&*second, rest.as_slice());
        connection.note_written(second.len());
        assert!(connection.out_queue.is_empty());
        assert!(connection.take_write().is_none());
    }

    #[test]
    fn over_limit_refuses_more_bytes_and_closes_from_a_read() {
        let mut connection = open_connection();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        assert!(connection.enqueue(&vec![b'a'; MAX_QUEUED]));
        assert!(!connection.enqueue(b"b"));
        assert_eq!(connection.out_queue.len(), MAX_QUEUED);

        connection
            .process(&mut state, IpcConnectionAction::Start, &mut dispatcher)
            .unwrap();
        connection
            .process(
                &mut state,
                IpcConnectionAction::Read { buffer: br#"{"request":"version"}"#.to_vec().into() },
                &mut dispatcher,
            )
            .unwrap();
        // The version line has no newline yet, so the full queue is still fine.
        assert!(!connection.closing);

        connection
            .process(
                &mut state,
                IpcConnectionAction::Read { buffer: b"\n".to_vec().into() },
                &mut dispatcher,
            )
            .unwrap();
        assert!(connection.closing);
        assert!(connection.out_queue.is_empty());

        let mut cancels = 0;
        let mut closed = 0;
        dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
            if matches!(action, IoUringAction::Cancel { .. }) {
                cancels += 1;
            }
        });
        dispatcher.test_for_each_queued_action::<IpcServerAction>(|action| {
            if matches!(action, IpcServerAction::ConnectionClosed { .. }) {
                closed += 1;
            }
        });
        assert_eq!(cancels, 1);
        assert_eq!(closed, 1);
    }

    #[test]
    fn too_long_and_invalid_utf8_close_without_a_reply() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let mut connection = open_connection();
        connection
            .process(&mut state, IpcConnectionAction::Start, &mut dispatcher)
            .unwrap();
        let mut line = vec![b'x'; proto::MAX_LINE + 1];
        line.push(b'\n');
        connection
            .process(&mut state, IpcConnectionAction::Read { buffer: line.into() }, &mut dispatcher)
            .unwrap();
        assert!(connection.closing);
        assert!(connection.out_queue.is_empty());

        let mut connection = open_connection();
        let mut dispatcher = Dispatcher::default();
        connection
            .process(&mut state, IpcConnectionAction::Start, &mut dispatcher)
            .unwrap();
        connection
            .process(
                &mut state,
                IpcConnectionAction::Read { buffer: b"\xff\n".to_vec().into() },
                &mut dispatcher,
            )
            .unwrap();
        assert!(connection.closing);
        assert!(connection.out_queue.is_empty());
    }

    #[test]
    fn set_output_power_replies_done_and_asks_the_server() {
        let mut connection = open_connection();
        let mut dispatcher = Dispatcher::default();
        let mut state = state_for_tests();
        let output = state.insert_output(crate::test_support::test_output_drm1(0, 0, 800, 600));
        let name = state.outputs.get(output).name.clone();
        let line =
            format!("{{\"request\":\"set_output_power\",\"output\":\"{name}\",\"on\":false}}\n");
        assert!(connection.ingest(&mut state, line.as_bytes(), &mut dispatcher));
        assert_eq!(text(&connection.take_queued()), "{\"ok\":\"done\"}\n");
        assert!(matches!(
            dispatcher
                .test_take_queued_actions::<IpcServerAction>()
                .as_slice(),
            [IpcServerAction::SetOutputPower { on: false, .. }]
        ));

        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"set_output_power\",\"output\":\"DP-9\",\"on\":false}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"error\":\"no output named `DP-9`\"}\n");
        assert!(dispatcher
            .test_take_queued_actions::<IpcServerAction>()
            .is_empty());
    }

    #[test]
    fn subscribe_sends_initial_events_and_rejects_later_requests() {
        let mut connection = open_connection();
        let mut dispatcher = Dispatcher::default();
        let mut state = state_for_tests();
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"subscribe\",\"events\":[]}\n",
            &mut dispatcher,
        ));
        let queued = connection.take_queued();
        assert_eq!(
            text(&queued),
            "{\"ok\":\"subscribed\"}\n\
             {\"event\":\"focused_window\",\"window\":null}\n\
             {\"event\":\"workspaces\",\"workspaces\":[]}\n\
             {\"event\":\"outputs\",\"outputs\":[]}\n\
             {\"event\":\"night_light\",\"enabled\":false,\"temperature\":3500,\"brightness\":1.0}\n",
        );
        let subscribed = dispatcher.test_take_queued_actions::<IpcServerAction>();
        assert!(matches!(
            subscribed.as_slice(),
            [IpcServerAction::Subscribed { topics, .. }] if topics.is_empty()
        ));

        assert!(connection.ingest(&mut state, b"{\"request\":\"version\"}\n", &mut dispatcher,));
        assert_eq!(text(&connection.take_queued()), "{\"error\":\"connection is subscribed\"}\n",);

        let mut connection = open_connection();
        let mut dispatcher = Dispatcher::default();
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"subscribe\",\"events\":[\"outputs\",\"outputs\"]}\n",
            &mut dispatcher,
        ));
        assert_eq!(
            text(&connection.take_queued()),
            "{\"ok\":\"subscribed\"}\n{\"event\":\"outputs\",\"outputs\":[]}\n",
        );

        let mut connection = open_connection();
        let mut dispatcher = Dispatcher::default();
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"subscribe\",\"events\":[\"bell\"]}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"ok\":\"subscribed\"}\n");
    }

    #[test]
    fn config_errors_request_and_subscribe_report_state_errors() {
        let mut state = state_for_tests();
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"config_errors"}"#)),
            "{\"ok\":{\"config_errors\":[]}}\n",
        );

        state.config_errors = vec!["bad key".to_string(), "missing include".to_string()];
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"config_errors"}"#)),
            "{\"ok\":{\"config_errors\":[\"bad key\",\"missing include\"]}}\n",
        );

        let mut connection = open_connection();
        let mut dispatcher = Dispatcher::default();
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"subscribe\",\"events\":[\"config_errors\"]}\n",
            &mut dispatcher,
        ));
        assert_eq!(
            text(&connection.take_queued()),
            "{\"ok\":\"subscribed\"}\n{\"event\":\"config_errors\",\"errors\":[\"bad key\",\"missing include\"]}\n",
        );
    }

    #[test]
    fn night_light_requests_validate_and_dispatch() {
        let mut connection = open_connection();
        let mut dispatcher = Dispatcher::default();
        let mut state = state_for_tests();

        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"get_night_light\"}\n",
            &mut dispatcher
        ));
        assert_eq!(
            text(&connection.take_queued()),
            "{\"ok\":{\"night_light\":{\"enabled\":false,\"temperature\":3500,\"brightness\":1.0}}}\n",
        );

        state.night_light.enabled = true;
        state.night_light.temperature = 3_200;
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"get_night_light\"}\n",
            &mut dispatcher
        ));
        assert_eq!(
            text(&connection.take_queued()),
            "{\"ok\":{\"night_light\":{\"enabled\":true,\"temperature\":3200,\"brightness\":1.0}}}\n",
        );

        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"set_night_light\",\"temperature\":999}\n",
            &mut dispatcher,
        ));
        assert!(text(&connection.take_queued()).starts_with("{\"error\":"));
        assert!(dispatcher
            .test_take_queued_actions::<IpcServerAction>()
            .is_empty());

        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"set_night_light\",\"brightness\":1.5}\n",
            &mut dispatcher,
        ));
        assert!(text(&connection.take_queued()).starts_with("{\"error\":"));
        assert!(dispatcher
            .test_take_queued_actions::<IpcServerAction>()
            .is_empty());

        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"set_night_light\",\"enabled\":true,\"temperature\":3200,\"brightness\":0.8}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"ok\":\"done\"}\n");
        let actions = dispatcher.test_take_queued_actions::<IpcServerAction>();
        assert_eq!(actions.len(), 1);
        assert!(matches!(
            actions[0],
            IpcServerAction::SetNightLight {
                enabled: Some(true),
                temperature: Some(3_200),
                brightness: Some(b),
            } if b.as_per_mille() == 800
        ));

        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"toggle_night_light\"}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"ok\":\"done\"}\n");
        assert!(matches!(
            dispatcher
                .test_take_queued_actions::<IpcServerAction>()
                .as_slice(),
            [IpcServerAction::ToggleNightLight]
        ));
    }

    #[test]
    fn windows_switch_workspace_and_focus_window_requests() {
        use crate::{
            clients::Resolved,
            protocol_generated::{WlSurfaceId, XdgSurfaceId, XdgToplevelId, XdgWmBaseId},
            state::ObjectId,
            test_support::{get_toplevel_request, test_client_and_dispatcher},
            wayland_objects::{
                wl_surface::{Role, WlSurface},
                xdg_surface::{xdg_toplevel::XdgToplevel, XdgSurface},
            },
        };

        let mut connection = open_connection();
        let mut dispatcher = Dispatcher::default();
        let mut state = state_for_tests();
        state.insert_output(test_output_drm1(0, 0, 800, 600));

        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"switch_workspace\",\"index\":0}\n",
            &mut dispatcher,
        ));
        assert_eq!(
            text(&connection.take_queued()),
            "{\"error\":\"workspace index must be >= 1\"}\n",
        );
        assert!(dispatcher
            .test_take_queued_actions::<IpcServerAction>()
            .is_empty());

        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"switch_workspace\",\"index\":2}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"ok\":\"done\"}\n");
        assert!(matches!(
            dispatcher
                .test_take_queued_actions::<IpcServerAction>()
                .as_slice(),
            [IpcServerAction::SwitchWorkspace { index: 2 }]
        ));

        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"focus_window\",\"id\":999}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"error\":\"no such window\"}\n");
        assert!(dispatcher
            .test_take_queued_actions::<IpcServerAction>()
            .is_empty());

        let (mut client, mut wl_dispatcher) = test_client_and_dispatcher(1);
        let window = {
            let mut client_dispatcher = client.test_dispatcher(&mut wl_dispatcher);
            let (root, _) = client.insert_object(
                &mut state,
                WlSurface::new(WlSurfaceId::from(20), client.client_id(), 6),
            );
            root.ref_mut(&mut state)
                .set_role(Role::XdgSurface, &mut client_dispatcher)
                .unwrap();
            state.register_root_surface(root);
            let xdg_surface_id = XdgSurfaceId::from(21);
            let (xdg_surface, _) = client.insert_object(
                &mut state,
                XdgSurface::new(
                    xdg_surface_id,
                    Resolved::new(
                        client.client_id(),
                        XdgWmBaseId::from(1),
                        ObjectId::from(1_000_000usize),
                    ),
                    root,
                    7,
                ),
            );
            root.ref_mut(&mut state).set_xdg_surface_impl(xdg_surface);
            client
                .dispatch_request_for_tests(
                    xdg_surface_id,
                    &mut state,
                    get_toplevel_request(xdg_surface_id, XdgToplevelId::from(22)),
                    &mut client_dispatcher,
                )
                .unwrap();
            let window = state.window_for_root(root).unwrap();
            let role = state.window_role_object(window).unwrap();
            state
                .objects
                .try_ref_object_mut::<XdgToplevel>(role)
                .unwrap()
                .test_set_identity("nvim", "Alacritty");
            window
        };
        crate::capture::map_window(&mut state, &mut wl_dispatcher, window);

        let reply = handle_line(&state, r#"{"request":"windows"}"#);
        let expected_id = window.as_u64();
        let expected_ft_id = crate::capture::toplevel_key_for_window(&state, window)
            .unwrap()
            .identifier();
        assert!(text(&reply).contains(&format!("\"id\":{expected_id}")));
        assert!(text(&reply).contains(&format!("\"foreign_toplevel_id\":\"{expected_ft_id}\"")));
        assert!(text(&reply).contains("\"workspace_index\":1"));

        let focus_req = format!("{{\"request\":\"focus_window\",\"id\":{expected_id}}}\n");
        assert!(connection.ingest(&mut state, focus_req.as_bytes(), &mut dispatcher));
        assert_eq!(text(&connection.take_queued()), "{\"ok\":\"done\"}\n");
        assert!(matches!(
            dispatcher
                .test_take_queued_actions::<IpcServerAction>()
                .as_slice(),
            [IpcServerAction::FocusWindow { id }] if *id == expected_id
        ));

        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"wait_window\",\"id\":999}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"error\":\"no such window\"}\n");
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"kill_window\",\"id\":999}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"error\":\"no such window\"}\n");
        assert!(dispatcher
            .test_take_queued_actions::<IpcServerAction>()
            .is_empty());

        let wait_req = format!("{{\"request\":\"wait_window\",\"id\":{expected_id}}}\n");
        assert!(connection.ingest(&mut state, wait_req.as_bytes(), &mut dispatcher));
        assert_eq!(text(&connection.take_queued()), "{\"ok\":\"done\"}\n");
        assert!(matches!(
            dispatcher
                .test_take_queued_actions::<IpcServerAction>()
                .as_slice(),
            [IpcServerAction::WaitWindow { id }] if *id == expected_id
        ));

        let kill_req = format!("{{\"request\":\"kill_window\",\"id\":{expected_id}}}\n");
        assert!(connection.ingest(&mut state, kill_req.as_bytes(), &mut dispatcher));
        assert_eq!(text(&connection.take_queued()), "{\"ok\":\"done\"}\n");
        assert!(matches!(
            dispatcher
                .test_take_queued_actions::<IpcServerAction>()
                .as_slice(),
            [IpcServerAction::KillWindow { id }] if *id == expected_id
        ));

        assert_eq!(
            text(&handle_line(&state, r#"{"request":"wait_window"}"#)),
            "{\"error\":\"malformed request\"}\n",
        );
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"kill_window"}"#)),
            "{\"error\":\"malformed request\"}\n",
        );
    }

    #[test]
    fn virtual_output_requests_create_and_remove_outputs() {
        let mut state = state_for_tests();
        assert_eq!(
            text(&handle_line(
                &state,
                r#"{"request":"create_virtual_output","width":1920,"height":1080}"#,
            )),
            "{\"error\":\"create_virtual_output needs a connection\"}\n",
        );
        assert_eq!(
            text(&handle_line(
                &state,
                r#"{"request":"remove_virtual_output","name":"HEADLESS-1"}"#,
            )),
            "{\"error\":\"remove_virtual_output needs a connection\"}\n",
        );
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"create_virtual_output"}"#)),
            "{\"error\":\"malformed request\"}\n",
        );
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"remove_virtual_output"}"#)),
            "{\"error\":\"malformed request\"}\n",
        );

        state.ipc_enabled = true;
        let mut connection = open_connection();
        let mut dispatcher = Dispatcher::default();
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"create_virtual_output\",\"width\":1920,\"height\":1080}\n",
            &mut dispatcher,
        ));
        assert_eq!(
            text(&connection.take_queued()),
            "{\"ok\":{\"virtual_output_created\":{\"name\":\"HEADLESS-1\"}}}\n",
        );
        assert!(matches!(
            dispatcher
                .test_take_queued_actions::<IpcServerAction>()
                .as_slice(),
            [IpcServerAction::Refresh]
        ));
        state.ipc_dirty_topics = TopicMask::empty();
        assert_eq!(state.outputs.iter().count(), 1);

        // Removing a nonexistent output returns an error without refreshing.
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"remove_virtual_output\",\"name\":\"NOPE\"}\n",
            &mut dispatcher,
        ));
        assert!(text(&connection.take_queued()).starts_with("{\"error\":"));
        assert!(dispatcher
            .test_take_queued_actions::<IpcServerAction>()
            .is_empty());

        // Removing a physical DRM output is rejected.
        let drm_output_id = state.insert_output(test_output_drm1(1920, 0, 800, 600));
        let drm_name = state.outputs[drm_output_id].name.clone();
        let remove_drm_req =
            format!("{{\"request\":\"remove_virtual_output\",\"name\":\"{drm_name}\"}}\n");
        assert!(connection.ingest(&mut state, remove_drm_req.as_bytes(), &mut dispatcher));
        assert!(text(&connection.take_queued()).starts_with("{\"error\":"));
        assert!(state.outputs.try_get(drm_output_id).is_some());
        assert!(dispatcher
            .test_take_queued_actions::<IpcServerAction>()
            .is_empty());

        // Removing the virtual output succeeds and dispatches Refresh.
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"remove_virtual_output\",\"name\":\"HEADLESS-1\"}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"ok\":\"done\"}\n");
        assert!(matches!(
            dispatcher
                .test_take_queued_actions::<IpcServerAction>()
                .as_slice(),
            [IpcServerAction::Refresh]
        ));
        assert!(state
            .outputs
            .iter()
            .all(|(_, output)| output.name != "HEADLESS-1"));
        assert!(state.outputs.try_get(drm_output_id).is_some());
    }

    #[test]
    fn set_output_mirror_ipc_request_enables_disables_and_reports_errors() {
        let mut state = state_for_tests();
        assert_eq!(
            text(&handle_line(
                &state,
                r#"{"request":"set_output_mirror","output":"HDMI-A-1","source":"DP-1"}"#,
            )),
            "{\"error\":\"set_output_mirror needs a connection\"}\n",
        );
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"set_output_mirror"}"#)),
            "{\"error\":\"malformed request\"}\n",
        );

        let backend = crate::state::BackendOutputRef::new(crate::state::DrmId::from(0usize));
        let dp1 = state
            .insert_output(crate::test_support::test_output(backend, 1, 0, 0, 1920, 1080, "DP-1"));
        let hdmi = state.insert_output(crate::test_support::test_output(
            backend, 2, 1920, 0, 1280, 720, "HDMI-A-1",
        ));

        state.ipc_enabled = true;
        let mut connection = open_connection();
        let mut dispatcher = Dispatcher::default();

        // Unknown output returns an error without refreshing.
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"set_output_mirror\",\"output\":\"NOPE\",\"source\":\"DP-1\"}\n",
            &mut dispatcher,
        ));
        assert!(text(&connection.take_queued()).starts_with("{\"error\":"));
        assert!(dispatcher
            .test_take_queued_actions::<IpcServerAction>()
            .is_empty());

        // Self-mirror returns an error without refreshing.
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"set_output_mirror\",\"output\":\"HDMI-A-1\",\"source\":\"HDMI-A-1\"}\n",
            &mut dispatcher,
        ));
        assert!(text(&connection.take_queued()).starts_with("{\"error\":"));
        assert!(dispatcher
            .test_take_queued_actions::<IpcServerAction>()
            .is_empty());

        // Valid mirror request enables mirroring and dispatches Refresh.
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"set_output_mirror\",\"output\":\"HDMI-A-1\",\"source\":\"DP-1\"}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"ok\":\"done\"}\n");
        assert!(matches!(
            dispatcher
                .test_take_queued_actions::<IpcServerAction>()
                .as_slice(),
            [IpcServerAction::Refresh]
        ));
        state.ipc_dirty_topics = TopicMask::empty();
        assert_eq!(state.outputs[hdmi].mirror_of.as_deref(), Some("DP-1"));
        assert_eq!(state.output_mirror_source(hdmi), Some(dp1));

        // Outputs query includes `mirror_of`.
        assert!(connection.ingest(&mut state, b"{\"request\":\"outputs\"}\n", &mut dispatcher));
        let queued = connection.take_queued();
        let outputs_reply = text(&queued);
        assert!(outputs_reply.contains("\"mirror_of\":\"DP-1\""), "{outputs_reply}");

        // Unmirroring clears `mirror_of` and dispatches Refresh.
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"set_output_mirror\",\"output\":\"HDMI-A-1\"}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"ok\":\"done\"}\n");
        assert!(matches!(
            dispatcher
                .test_take_queued_actions::<IpcServerAction>()
                .as_slice(),
            [IpcServerAction::Refresh]
        ));
        assert_eq!(state.outputs[hdmi].mirror_of, None);
    }

    #[test]
    fn set_output_enabled_ipc_request_disables_enables_and_rejects_last_output() {
        let mut state = state_for_tests();
        assert_eq!(
            text(&handle_line(
                &state,
                r#"{"request":"set_output_enabled","output":"HEADLESS-1","enabled":false}"#,
            )),
            "{\"error\":\"set_output_enabled needs a connection\"}\n",
        );
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"set_output_enabled"}"#)),
            "{\"error\":\"malformed request\"}\n",
        );

        let mut dispatcher = Dispatcher::default();
        let (out1, _) = crate::virtual_output::create_virtual_output(
            &mut state,
            &mut dispatcher,
            Some("HEADLESS-1".to_string()),
            1920,
            1080,
            60_000,
            None,
            None,
        )
        .unwrap();
        let (out2, _) = crate::virtual_output::create_virtual_output(
            &mut state,
            &mut dispatcher,
            Some("HEADLESS-2".to_string()),
            1280,
            720,
            60_000,
            None,
            None,
        )
        .unwrap();
        let _ = dispatcher.test_take_queued_actions::<IpcServerAction>();
        let _ = dispatcher.test_take_queued_actions::<crate::clients::ClientManagerAction>();
        state.ipc_enabled = true;
        state.ipc_dirty_topics = TopicMask::empty();

        let mut connection = open_connection();

        // Unknown output returns an error without refreshing.
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"set_output_enabled\",\"output\":\"NOPE\",\"enabled\":false}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"error\":\"unknown output `NOPE`\"}\n");
        assert!(dispatcher
            .test_take_queued_actions::<IpcServerAction>()
            .is_empty());

        // Disable HEADLESS-1 transiently.
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"set_output_enabled\",\"output\":\"HEADLESS-1\",\"enabled\":false}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"ok\":\"done\"}\n");
        assert!(!state.outputs[out1].enabled);
        assert!(state.outputs[out1].management.disabled);
        assert!(matches!(
            dispatcher
                .test_take_queued_actions::<IpcServerAction>()
                .as_slice(),
            [IpcServerAction::Refresh]
        ));
        state.ipc_dirty_topics = TopicMask::empty();
        assert!(dispatcher
            .test_take_queued_actions::<crate::clients::ClientManagerAction>()
            .iter()
            .any(|action| matches!(
                action,
                crate::clients::ClientManagerAction::OutputHeadsChanged
            )));

        // Disabling an already-disabled output is an idempotent no-op.
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"set_output_enabled\",\"output\":\"HEADLESS-1\",\"enabled\":false}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"ok\":\"done\"}\n");
        assert!(dispatcher
            .test_take_queued_actions::<IpcServerAction>()
            .is_empty());

        // Disabling the last enabled output is rejected.
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"set_output_enabled\",\"output\":\"HEADLESS-2\",\"enabled\":false}\n",
            &mut dispatcher,
        ));
        assert_eq!(
            text(&connection.take_queued()),
            "{\"error\":\"cannot disable the last enabled output\"}\n",
        );
        assert!(state.outputs[out2].enabled);
        assert!(dispatcher
            .test_take_queued_actions::<IpcServerAction>()
            .is_empty());

        // Re-enabling HEADLESS-1 succeeds and dispatches Refresh + OutputHeadsChanged.
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"set_output_enabled\",\"output\":\"HEADLESS-1\",\"enabled\":true}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"ok\":\"done\"}\n");
        assert!(state.outputs[out1].enabled);
        assert!(!state.outputs[out1].management.disabled);
        assert!(matches!(
            dispatcher
                .test_take_queued_actions::<IpcServerAction>()
                .as_slice(),
            [IpcServerAction::Refresh]
        ));
        assert!(dispatcher
            .test_take_queued_actions::<crate::clients::ClientManagerAction>()
            .iter()
            .any(|action| matches!(
                action,
                crate::clients::ClientManagerAction::OutputHeadsChanged
            )));
    }

    #[test]
    fn global_shortcuts_register_and_unregister_over_connection() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let mut connection = open_connection();

        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"register_global_shortcuts\",\"session_id\":\"s1\",\"shortcuts\":[{\"id\":\"mute\",\"trigger\":\"F9\"}]}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"ok\":\"done\"}\n");
        assert_eq!(
            state
                .global_shortcuts
                .match_press(67, 0, xkbcommon::xkb::keysyms::KEY_F9),
            Some(("s1".to_string(), "mute".to_string()))
        );

        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"unregister_global_shortcuts\",\"session_id\":\"s1\"}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"ok\":\"done\"}\n");
        assert_eq!(state.global_shortcuts.match_release(67), None);
        assert_eq!(
            state
                .global_shortcuts
                .match_press(67, 0, xkbcommon::xkb::keysyms::KEY_F9),
            None
        );

        assert_eq!(
            text(&handle_line(
                &state,
                r#"{"request":"register_global_shortcuts","session_id":"s1","shortcuts":[]}"#,
            )),
            "{\"error\":\"register_global_shortcuts needs a connection\"}\n"
        );
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"register_global_shortcuts"}"#)),
            "{\"error\":\"malformed request\"}\n"
        );
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"unregister_global_shortcuts"}"#)),
            "{\"error\":\"malformed request\"}\n"
        );
    }

    #[test]
    fn monocle_requests_validate_output_and_dispatch_server_actions() {
        let mut state = state_for_tests();
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"toggle_monocle"}"#)),
            "{\"error\":\"toggle_monocle needs a connection\"}\n"
        );
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"cycle_monocle"}"#)),
            "{\"error\":\"cycle_monocle needs a connection\"}\n"
        );
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"cycle_monocle","reverse":"yes"}"#)),
            "{\"error\":\"malformed request\"}\n"
        );

        let output = state.insert_output(crate::test_support::test_output_drm1(0, 0, 800, 600));
        let name = state.outputs.get(output).name.clone();
        let mut connection = open_connection();
        let mut dispatcher = Dispatcher::default();

        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"toggle_monocle\"}\n",
            &mut dispatcher
        ));
        assert_eq!(text(&connection.take_queued()), "{\"ok\":\"done\"}\n");
        assert!(matches!(
            dispatcher
                .test_take_queued_actions::<IpcServerAction>()
                .as_slice(),
            [IpcServerAction::ToggleMonocle { output: None }]
        ));

        let named_toggle = format!("{{\"request\":\"toggle_monocle\",\"output\":\"{name}\"}}\n");
        assert!(connection.ingest(&mut state, named_toggle.as_bytes(), &mut dispatcher));
        assert_eq!(text(&connection.take_queued()), "{\"ok\":\"done\"}\n");
        assert!(matches!(
            dispatcher
                .test_take_queued_actions::<IpcServerAction>()
                .as_slice(),
            [IpcServerAction::ToggleMonocle { output: Some(o) }] if o == &name
        ));

        let named_cycle =
            format!("{{\"request\":\"cycle_monocle\",\"output\":\"{name}\",\"reverse\":true}}\n");
        assert!(connection.ingest(&mut state, named_cycle.as_bytes(), &mut dispatcher));
        assert_eq!(text(&connection.take_queued()), "{\"ok\":\"done\"}\n");
        assert!(matches!(
            dispatcher
                .test_take_queued_actions::<IpcServerAction>()
                .as_slice(),
            [IpcServerAction::CycleMonocle { output: Some(o), reverse: true }] if o == &name
        ));

        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"toggle_monocle\",\"output\":\"NOPE\"}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"error\":\"no output named `NOPE`\"}\n");
        assert!(dispatcher
            .test_take_queued_actions::<IpcServerAction>()
            .is_empty());

        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"cycle_monocle\",\"output\":\"NOPE\"}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"error\":\"no output named `NOPE`\"}\n");
        assert!(dispatcher
            .test_take_queued_actions::<IpcServerAction>()
            .is_empty());
    }

    #[test]
    fn info_request_returns_system_info() {
        let mut state = state_for_tests();
        state.skipped_drm_devices.push(proto::SkippedDrmDevice {
            devnode: "/dev/dri/card0".to_string(),
            driver: "drm_aurora".to_string(),
            reason: "render-only, no KMS".to_string(),
        });
        state.insert_output(test_output_drm1(0, 0, 800, 600));

        let expected =
            proto::encode_line(&Reply::Ok(Response::Info(snapshot::system_info(&state))));
        assert_eq!(handle_line(&state, r#"{"request":"info"}"#), expected);

        let mut connection = open_connection();
        let mut dispatcher = Dispatcher::default();
        assert!(connection.ingest(&mut state, b"{\"request\":\"info\"}\n", &mut dispatcher));
        assert_eq!(connection.take_queued(), expected);
    }

    #[test]
    fn out_queue_shrinks_after_large_burst_drains() {
        let mut connection = open_connection();
        let burst = vec![b'x'; 70 * 1024];
        assert!(connection.enqueue(&burst));
        assert!(connection.out_queue.capacity() >= burst.len());

        let write = connection.take_write().unwrap();
        assert_eq!(write.len(), burst.len());
        connection.note_written(write.len());
        assert!(connection.out_queue.is_empty());
        assert!(connection.out_queue.capacity() <= 8192);

        let mut connection = open_connection();
        assert!(connection.enqueue(&burst));
        assert!(connection.out_queue.capacity() >= burst.len());
        let mut dispatcher = Dispatcher::default();
        connection.halt(&mut dispatcher);
        assert!(connection.out_queue.is_empty());
        assert_eq!(connection.out_queue.capacity(), 0);
    }

    #[test]
    fn presentation_stats_pull_and_subscribe_preserve_request_order() {
        let mut state = state_for_tests();
        let expected_snap = snapshot::presentation_stats(&state);
        assert_eq!(
            handle_line(&state, r#"{"request":"presentation_stats"}"#),
            proto::encode_line(&Reply::Ok(Response::PresentationStats(expected_snap.clone()))),
        );

        let mut connection = open_connection();
        let mut dispatcher = Dispatcher::default();
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"subscribe\",\"events\":[\"outputs\",\"presentation_stats\",\"workspaces\"]}\n",
            &mut dispatcher,
        ));
        let queued = connection.take_queued();
        let mut expected = proto::encode_line(&Reply::Ok(Response::Subscribed));
        expected.extend(proto::encode_line(&proto::Event::Outputs { outputs: vec![] }));
        expected.extend(proto::encode_line(&proto::Event::PresentationStats(expected_snap)));
        expected.extend(proto::encode_line(&proto::Event::Workspaces { workspaces: vec![] }));
        assert_eq!(queued, expected);
    }

    #[test]
    fn force_full_redraw_focus_output_and_set_config_override_validate_and_dispatch() {
        let mut state = state_for_tests();
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"force_full_redraw"}"#)),
            "{\"error\":\"force_full_redraw needs a connection\"}\n"
        );
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"focus_output","output":"DP-1"}"#)),
            "{\"error\":\"focus_output needs a connection\"}\n"
        );
        assert_eq!(
            text(&handle_line(&state, r#"{"request":"set_config_override"}"#)),
            "{\"error\":\"set_config_override needs a connection\"}\n"
        );

        let backend = crate::state::BackendOutputRef::new(crate::state::DrmId::from(0usize));
        state.insert_output(crate::test_support::test_output(backend, 1, 0, 0, 1920, 1080, "DP-1"));
        let mut mirrored =
            crate::test_support::test_output(backend, 2, 1920, 0, 1280, 720, "HDMI-A-1");
        mirrored.mirror_of = Some("DP-1".to_string());
        state.insert_output(mirrored);

        let mut connection = open_connection();
        let mut dispatcher = Dispatcher::default();

        // Unknown output fails for ForceFullRedraw and FocusOutput.
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"force_full_redraw\",\"output\":\"NOPE\"}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"error\":\"no output named `NOPE`\"}\n");
        assert!(dispatcher
            .test_take_queued_actions::<IpcServerAction>()
            .is_empty());

        // Valid ForceFullRedraw dispatches.
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"force_full_redraw\",\"output\":\"DP-1\"}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"ok\":\"done\"}\n");
        assert!(matches!(
            dispatcher
                .test_take_queued_actions::<IpcServerAction>()
                .as_slice(),
            [IpcServerAction::ForceFullRedraw { output: Some(o) }] if o == "DP-1"
        ));

        // Mirrored output is rejected by FocusOutput.
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"focus_output\",\"output\":\"HDMI-A-1\"}\n",
            &mut dispatcher,
        ));
        assert_eq!(
            text(&connection.take_queued()),
            "{\"error\":\"output `HDMI-A-1` is mirrored and cannot be focused\"}\n"
        );
        assert!(dispatcher
            .test_take_queued_actions::<IpcServerAction>()
            .is_empty());

        // Non-mirrored output dispatches FocusOutput.
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"focus_output\",\"output\":\"DP-1\"}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"ok\":\"done\"}\n");
        assert!(matches!(
            dispatcher
                .test_take_queued_actions::<IpcServerAction>()
                .as_slice(),
            [IpcServerAction::FocusOutput { output }] if output == "DP-1"
        ));

        // Invalid KDL returns an error and dispatches nothing.
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"set_config_override\",\"kdl\":\"not { valid\"}\n",
            &mut dispatcher,
        ));
        assert!(text(&connection.take_queued()).starts_with("{\"error\":"));
        assert!(dispatcher
            .test_take_queued_actions::<IpcServerAction>()
            .is_empty());

        // Valid KDL and null clear both dispatch SetConfigOverride.
        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"set_config_override\",\"kdl\":\"decorations { rounding 20 }\"}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"ok\":\"done\"}\n");
        assert!(matches!(
            dispatcher
                .test_take_queued_actions::<IpcServerAction>()
                .as_slice(),
            [IpcServerAction::SetConfigOverride { id, config: Some(cfg) }]
                if *id == connection.id && cfg.decorations.rounding == 20
        ));

        assert!(connection.ingest(
            &mut state,
            b"{\"request\":\"set_config_override\"}\n",
            &mut dispatcher,
        ));
        assert_eq!(text(&connection.take_queued()), "{\"ok\":\"done\"}\n");
        assert!(matches!(
            dispatcher
                .test_take_queued_actions::<IpcServerAction>()
                .as_slice(),
            [IpcServerAction::SetConfigOverride { id, config: None }] if *id == connection.id
        ));
    }
}
