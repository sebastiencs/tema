//! IPC listen socket.
//!
//! The accept loop follows [`crate::clients::ClientManager`]: one `Accept`,
//! re-armed after each completion, cancelled on stop, and the path unlinked
//! on stop and on drop. A bind failure is not fatal; the compositor logs it
//! and keeps running. Hyprland's command socket does the same. Sway aborts.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    os::{
        fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{fs::PermissionsExt, net::UnixListener},
    },
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};

use nix::sys::timerfd::{ClockId, Expiration, TimerFd, TimerFlags, TimerSetTimeFlags};

use crate::{
    io_uring::{
        model::IoUringAction,
        ring::{AcceptCompleted, RingId},
    },
    runner::{Dispatcher, Model, ModelAction, Redispatcher},
    state::State,
};

use super::{
    connection::{IpcConnection, IpcConnectionAction, IpcConnectionId},
    proto,
    snapshot::{self, IpcSnapshot},
    TopicMask,
};

/// Live connections. The next accepted fd is closed once this many are open.
const MAX_CONNECTIONS: usize = 64;

const SNAPSHOT_TOPICS: [proto::Topic; 10] = [
    proto::Topic::FocusedWindow,
    proto::Topic::Workspaces,
    proto::Topic::Outputs,
    proto::Topic::NightLight,
    proto::Topic::Windows,
    proto::Topic::WindowSwitcher,
    proto::Topic::ConfigErrors,
    proto::Topic::Anr,
    proto::Topic::SessionLock,
    proto::Topic::KeyboardState,
];

pub(crate) struct IpcServer {
    listener: UnixListener,
    path: PathBuf,
    accept_op_id: Option<RingId>,
    accepting: bool,
    unlinked: bool,
    connections: BTreeSet<IpcConnectionId>,
    /// Empty set means every topic. Absent means the connection is not subscribed.
    subscribers: BTreeMap<IpcConnectionId, BTreeSet<proto::Topic>>,
    last: IpcSnapshot,
    next_id: u64,
    /// Set while a run of accepts is being refused for [`MAX_CONNECTIONS`].
    limit_warned: bool,
    stats_timer: Option<TimerFd>,
    stats_timer_ring_id: Option<RingId>,
    config_override_owner: Option<IpcConnectionId>,
    config_override_base: Option<crate::config::RuntimeConfig>,
}

#[derive(Debug)]
pub(crate) struct IpcBindError {
    path: PathBuf,
    source: io::Error,
}

impl std::fmt::Display for IpcBindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "bind IPC socket {}: {}", self.path.display(), self.source)
    }
}

impl std::error::Error for IpcBindError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub(crate) enum IpcServerAction {
    Start,
    NewConnection {
        fd: RawFd,
    },
    RearmAccept,
    ConnectionClosed {
        id: IpcConnectionId,
    },
    Subscribed {
        id: IpcConnectionId,
        topics: BTreeSet<proto::Topic>,
    },
    Refresh,
    Bell {
        window: Option<u64>,
    },
    PushEvent(proto::Topic, proto::Event),
    SetOutputPower {
        output: Option<String>,
        on: bool,
    },
    MoveDevice {
        device: String,
        seat: String,
    },
    SetNightLight {
        enabled: Option<bool>,
        temperature: Option<u32>,
        brightness: Option<crate::night_light::NightBrightness>,
    },
    ToggleNightLight,
    SwitchWorkspace {
        index: u32,
    },
    FocusWindow {
        id: u64,
    },
    WaitWindow {
        id: u64,
    },
    KillWindow {
        id: u64,
    },
    ToggleMonocle {
        output: Option<String>,
    },
    CycleMonocle {
        output: Option<String>,
        reverse: bool,
    },
    PresentationStatsTick {
        id: RingId,
    },
    ForceFullRedraw {
        output: Option<String>,
    },
    FocusOutput {
        output: String,
    },
    SetConfigOverride {
        id: IpcConnectionId,
        config: Option<Box<crate::config::RuntimeConfig>>,
    },
    ClearConfigOverride,
    Stop,
}

impl ModelAction for IpcServerAction {}

impl IpcServer {
    pub(crate) fn new() -> Result<Box<Self>, IpcBindError> {
        Self::bind(proto::default_socket_path()).map(Box::new)
    }

    pub(crate) fn bind(path: impl Into<PathBuf>) -> Result<Self, IpcBindError> {
        let path = path.into();
        if path.exists() {
            if let Err(error) = std::fs::remove_file(&path) {
                log::warn!("could not remove stale IPC socket {}: {error}", path.display());
            }
        }
        let listener = UnixListener::bind(&path)
            .map_err(|source| IpcBindError { path: path.clone(), source })?;
        if let Err(source) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        {
            let _ = std::fs::remove_file(&path);
            return Err(IpcBindError { path, source });
        }
        log::info!("Listening on IPC socket {}", path.display());
        Ok(Self {
            listener,
            path,
            accept_op_id: None,
            accepting: true,
            unlinked: false,
            connections: BTreeSet::new(),
            subscribers: BTreeMap::new(),
            last: IpcSnapshot::default(),
            next_id: 1,
            limit_warned: false,
            stats_timer: None,
            stats_timer_ring_id: None,
            config_override_owner: None,
            config_override_base: None,
        })
    }

    fn dispatch_accept(&mut self, dispatcher: &mut Dispatcher) {
        if !self.accepting || self.accept_op_id.is_some() {
            return;
        }
        let accept_op_id = RingId::fresh();
        self.accept_op_id = Some(accept_op_id);
        dispatcher.dispatch(IoUringAction::Accept {
            id: Some(accept_op_id),
            fd: self.listener.as_raw_fd(),
            dispatch_to: Redispatcher::to::<Self>(|result| match result {
                Ok(AcceptCompleted { new_client, fd: _ }) => {
                    IpcServerAction::NewConnection { fd: new_client }
                }
                Err(error) => {
                    log::error!("ipc accept failed: {error}");
                    IpcServerAction::RearmAccept
                }
            }),
        });
    }

    /// `true` when another connection must be refused. Warns once until the
    /// count drops below [`MAX_CONNECTIONS`].
    fn connection_limit_reached(&mut self) -> bool {
        if self.connections.len() < MAX_CONNECTIONS {
            self.limit_warned = false;
            return false;
        }
        if !self.limit_warned {
            log::warn!(
                "ipc connection limit of {MAX_CONNECTIONS} reached, closing new connections"
            );
            self.limit_warned = true;
        }
        true
    }

    fn stop(&mut self, dispatcher: &mut Dispatcher) {
        self.accepting = false;
        if let Some(accept_op_id) = self.accept_op_id.take() {
            dispatcher.dispatch(IoUringAction::Cancel { target: accept_op_id });
        }
        for id in self.connections.iter().copied().collect::<Vec<_>>() {
            self.connections.remove(&id);
            self.subscribers.remove(&id);
            dispatcher.stop_model(id);
        }
        self.subscribers.clear();
        self.sync_presentation_stats_timer(dispatcher);
        self.unlink_socket();
    }

    fn unlink_socket(&mut self) {
        if self.unlinked {
            return;
        }
        self.unlinked = true;
        if let Err(error) = std::fs::remove_file(&self.path) {
            if error.kind() != io::ErrorKind::NotFound {
                log::warn!("could not unlink IPC socket {}: {error}", self.path.display());
            }
        }
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.unlink_socket();
    }
}

impl Model for IpcServer {
    type State = State;
    type Action = IpcServerAction;

    const START: Option<Self::Action> = Some(IpcServerAction::Start);
    const STOP: Option<Self::Action> = Some(IpcServerAction::Stop);

    fn process(
        &mut self,
        state: &mut State,
        action: IpcServerAction,
        dispatcher: &mut Dispatcher,
    ) -> std::result::Result<(), crate::runner::ModelFailure> {
        match action {
            IpcServerAction::Start => self.dispatch_accept(dispatcher),
            IpcServerAction::RearmAccept => {
                self.accept_op_id = None;
                self.dispatch_accept(dispatcher);
            }
            IpcServerAction::NewConnection { fd } => {
                self.accept_op_id = None;
                if !self.accepting {
                    drop(adopt_fd(fd));
                    return Ok(());
                }
                self.dispatch_accept(dispatcher);
                if self.connection_limit_reached() {
                    drop(adopt_fd(fd));
                    return Ok(());
                }
                let id = IpcConnectionId::from(self.next_id);
                self.next_id += 1;
                self.connections.insert(id);
                dispatcher.start_model(id, IpcConnection::new(id, adopt_fd(fd)));
            }
            IpcServerAction::ConnectionClosed { id } => {
                self.subscribers.remove(&id);
                if self.connections.remove(&id) {
                    dispatcher.stop_model(id);
                }
                if self.connections.len() < MAX_CONNECTIONS {
                    self.limit_warned = false;
                }
                self.sync_presentation_stats_timer(dispatcher);
                if self.config_override_owner == Some(id) {
                    self.config_override_owner = None;
                    if let Some(base) = self.config_override_base.take() {
                        crate::config::apply_runtime_config(
                            state,
                            dispatcher,
                            base,
                            crate::config::ReloadTrigger::IpcOverride,
                        );
                    }
                }
            }
            IpcServerAction::Subscribed { id, topics } => {
                if self.connections.contains(&id) {
                    let prev_mask = self.subscribed_snapshot_mask();
                    let new_mask = TopicMask::for_subscriber(&topics);
                    self.subscribers.insert(id, topics);
                    let newly_subscribed = new_mask & !prev_mask;
                    // The connection just sent this snapshot. Initialize only newly
                    // subscribed topics so existing subscribers' pending diffs stay intact.
                    snapshot::update_topics(state, &mut self.last, newly_subscribed);
                    self.sync_presentation_stats_timer(dispatcher);
                }
            }
            IpcServerAction::Refresh => self.refresh(state, dispatcher),
            IpcServerAction::Bell { window } => self.bell(window, dispatcher),
            IpcServerAction::PushEvent(topic, event) => {
                self.push_event(topic, event, dispatcher);
            }
            IpcServerAction::SetOutputPower { output, on } => {
                if let Ok(output_ids) =
                    crate::output_power::outputs_by_name(state, output.as_deref())
                {
                    for output_id in output_ids {
                        crate::output_power::set_output_power(state, dispatcher, output_id, on);
                    }
                }
            }
            IpcServerAction::MoveDevice { device, seat } => {
                if let Err(error) =
                    crate::seats::move_device_by_name(state, dispatcher, &device, &seat)
                {
                    log::warn!("ipc move_device: {error}");
                }
            }
            IpcServerAction::SetNightLight { enabled, temperature, brightness } => {
                state.set_night_light(enabled, temperature, brightness, dispatcher);
            }
            IpcServerAction::ToggleNightLight => {
                state.toggle_night_light(dispatcher);
            }
            IpcServerAction::SwitchWorkspace { index } => {
                crate::config::select_workspace_index(
                    state,
                    dispatcher,
                    crate::seats::SeatId::SEAT0,
                    index,
                );
            }
            IpcServerAction::FocusWindow { id } => {
                let target_seat = crate::window_switcher::cancel(state, dispatcher)
                    .unwrap_or(crate::seats::SeatId::SEAT0);
                if let Some(key) = state
                    .window_from_ipc_id(id)
                    .and_then(|window| crate::capture::toplevel_key_for_window(state, window))
                {
                    crate::wayland_objects::zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1::activate(
                        key,
                        state,
                        dispatcher,
                        target_seat,
                    );
                }
            }
            IpcServerAction::WaitWindow { id } => {
                if let Some(window) = state.window_from_ipc_id(id) {
                    crate::anr::wait_window(state, window, Instant::now(), dispatcher);
                }
            }
            IpcServerAction::KillWindow { id } => {
                if let Some(window) = state.window_from_ipc_id(id) {
                    crate::anr::kill_window(state, window, dispatcher);
                }
            }
            IpcServerAction::ToggleMonocle { output } => {
                if let Some(workspace_id) = monocle_target_workspace(state, output.as_deref()) {
                    crate::config::toggle_monocle_workspace(
                        state,
                        dispatcher,
                        crate::seats::SeatId::SEAT0,
                        workspace_id,
                    );
                }
            }
            IpcServerAction::CycleMonocle { output, reverse } => {
                if let Some(workspace_id) = monocle_target_workspace(state, output.as_deref()) {
                    crate::config::cycle_monocle_workspace(
                        state,
                        dispatcher,
                        crate::seats::SeatId::SEAT0,
                        workspace_id,
                        reverse,
                    );
                }
            }
            IpcServerAction::PresentationStatsTick { id } => {
                if self.stats_timer_ring_id != Some(id) {
                    return Ok(());
                }
                self.stats_timer_ring_id = None;
                if self.has_presentation_stats_subscriber() {
                    self.push_event(
                        proto::Topic::PresentationStats,
                        proto::Event::PresentationStats(snapshot::presentation_stats(state)),
                        dispatcher,
                    );
                    self.sync_presentation_stats_timer(dispatcher);
                }
            }
            IpcServerAction::ForceFullRedraw { output } => {
                if let Ok(output_ids) =
                    crate::output_power::outputs_by_name(state, output.as_deref())
                {
                    for &output_id in &output_ids {
                        state.force_output_redraw(output_id);
                    }
                    crate::drm::request_outputs(state, output_ids, dispatcher);
                }
            }
            IpcServerAction::FocusOutput { output } => {
                let Some(output_id) = crate::output_power::outputs_by_name(state, Some(&output))
                    .ok()
                    .and_then(|v| v.into_iter().next())
                else {
                    return Ok(());
                };
                let Some(bounds) = state.output_bounds(output_id) else {
                    return Ok(());
                };
                let prev_output = state.active_output_id_for_seat(crate::seats::SeatId::SEAT0);
                let center = (
                    bounds.x as f64 + bounds.width as f64 / 2.0,
                    bounds.y as f64 + bounds.height as f64 / 2.0,
                );
                state.seats[crate::seats::SeatId::SEAT0].set_pointer_position(center);
                crate::input::focus::refresh_pointer_focus(
                    state,
                    dispatcher,
                    crate::seats::SeatId::SEAT0,
                    crate::utils::monotonic_time_msec(),
                    true,
                );
                let mut redraw_outputs = vec![output_id];
                if let Some(prev) = prev_output.filter(|&prev| prev != output_id) {
                    redraw_outputs.push(prev);
                }
                crate::drm::request_outputs(state, redraw_outputs, dispatcher);
                super::mark_dirty_topics(
                    state,
                    dispatcher,
                    TopicMask::OUTPUTS | TopicMask::WORKSPACES | TopicMask::FOCUSED_WINDOW,
                );
            }
            IpcServerAction::SetConfigOverride { id, config: Some(next) } => {
                if self.config_override_base.is_none() {
                    self.config_override_base = Some(state.config.clone());
                }
                self.config_override_owner = Some(id);
                crate::config::apply_runtime_config(
                    state,
                    dispatcher,
                    *next,
                    crate::config::ReloadTrigger::IpcOverride,
                );
            }
            IpcServerAction::SetConfigOverride { id: _, config: None } => {
                self.config_override_owner = None;
                if let Some(base) = self.config_override_base.take() {
                    crate::config::apply_runtime_config(
                        state,
                        dispatcher,
                        base,
                        crate::config::ReloadTrigger::IpcOverride,
                    );
                }
            }
            IpcServerAction::ClearConfigOverride => {
                self.config_override_owner = None;
                self.config_override_base = None;
            }
            IpcServerAction::Stop => {
                state.ipc_enabled = false;
                self.stop(dispatcher);
            }
        }
        Ok(())
    }
}

fn monocle_target_workspace(
    state: &State,
    output: Option<&str>,
) -> Option<crate::state::WorkspaceId> {
    match output {
        Some(name) => {
            let output_id = crate::output_power::outputs_by_name(state, Some(name))
                .ok()?
                .into_iter()
                .next()?;
            state.active_workspace_for_output(output_id)
        }
        None => crate::config::active_workspace_for_seat(state, crate::seats::SeatId::SEAT0),
    }
}

impl IpcServer {
    fn subscribed_snapshot_mask(&self) -> TopicMask {
        self.subscribers
            .values()
            .fold(TopicMask::empty(), |acc, topics| acc | TopicMask::for_subscriber(topics))
    }

    fn refresh(&mut self, state: &mut State, dispatcher: &mut Dispatcher) {
        let dirty = std::mem::take(&mut state.ipc_dirty_topics);
        let subscribed = self.subscribed_snapshot_mask();
        let to_check = dirty & subscribed;
        if to_check.is_empty() {
            return;
        }
        for topic in SNAPSHOT_TOPICS {
            if !to_check.contains(TopicMask::from_topic(topic)) {
                continue;
            }
            let Some(event) = snapshot::diff_and_update_topic(state, &mut self.last, topic) else {
                continue;
            };
            let bytes: Rc<[u8]> = Rc::from(proto::encode_line(&event));
            for (id, subscribed) in &self.subscribers {
                if (subscribed.is_empty() && !is_opt_in_topic(topic)) || subscribed.contains(&topic)
                {
                    dispatcher.dispatch_to(*id, IpcConnectionAction::Send(Rc::clone(&bytes)));
                }
            }
        }
    }

    fn bell(&self, window: Option<u64>, dispatcher: &mut Dispatcher) {
        if self.subscribers.is_empty() {
            return;
        }
        let bytes: Rc<[u8]> = Rc::from(proto::encode_line(&proto::Event::Bell { window }));
        for (id, topics) in &self.subscribers {
            if topics.is_empty() || topics.contains(&proto::Topic::Bell) {
                dispatcher.dispatch_to(*id, IpcConnectionAction::Send(Rc::clone(&bytes)));
            }
        }
    }

    fn has_presentation_stats_subscriber(&self) -> bool {
        self.subscribers
            .values()
            .any(|topics| topics.contains(&proto::Topic::PresentationStats))
    }

    fn sync_presentation_stats_timer(&mut self, dispatcher: &mut Dispatcher) {
        if self.has_presentation_stats_subscriber() {
            if self.stats_timer_ring_id.is_some() {
                return;
            }
            if self.stats_timer.is_none() {
                match TimerFd::new(
                    ClockId::CLOCK_MONOTONIC,
                    TimerFlags::TFD_CLOEXEC | TimerFlags::TFD_NONBLOCK,
                ) {
                    Ok(timer) => self.stats_timer = Some(timer),
                    Err(error) => {
                        log::warn!("failed to create presentation stats timerfd: {error}");
                        return;
                    }
                }
            }
            let Some(timer) = self.stats_timer.as_ref() else {
                return;
            };
            if let Err(error) = timer.set(
                Expiration::OneShot(Duration::from_millis(500).into()),
                TimerSetTimeFlags::empty(),
            ) {
                log::warn!("failed to arm presentation stats timerfd: {error}");
                return;
            }
            let ring_id = RingId::fresh();
            self.stats_timer_ring_id = Some(ring_id);
            dispatcher.dispatch(IoUringAction::Read {
                id: Some(ring_id),
                fd: timer.as_fd().as_raw_fd(),
                offset: 0,
                length: std::mem::size_of::<u64>(),
                dispatch_to: Redispatcher::to::<Self>(move |_| {
                    IpcServerAction::PresentationStatsTick { id: ring_id }
                }),
            });
        } else {
            if let Some(timer) = self.stats_timer.as_ref() {
                let _ = timer.unset();
            }
            if let Some(id) = self.stats_timer_ring_id.take() {
                dispatcher.dispatch(IoUringAction::Cancel { target: id });
            }
        }
    }

    fn push_event(&self, topic: proto::Topic, event: proto::Event, dispatcher: &mut Dispatcher) {
        if self.subscribers.is_empty() {
            return;
        }
        let bytes: Rc<[u8]> = Rc::from(proto::encode_line(&event));
        for (id, subscribed) in &self.subscribers {
            if (subscribed.is_empty() && !is_opt_in_topic(topic)) || subscribed.contains(&topic) {
                dispatcher.dispatch_to(*id, IpcConnectionAction::Send(Rc::clone(&bytes)));
            }
        }
    }
}

fn is_opt_in_topic(topic: proto::Topic) -> bool {
    matches!(
        topic,
        proto::Topic::Windows
            | proto::Topic::WindowSwitcher
            | proto::Topic::ConfigErrors
            | proto::Topic::Anr
            | proto::Topic::SessionLock
            | proto::Topic::GlobalShortcuts
            | proto::Topic::KeyboardState
            | proto::Topic::PresentationStats
    )
}

/// Focused window, workspaces, outputs, then night light. Same order as an empty subscribe.
#[cfg(test)]
fn changed_topics(previous: &IpcSnapshot, next: &IpcSnapshot) -> Vec<proto::Topic> {
    let mut topics = Vec::new();
    if previous.focused_window != next.focused_window {
        topics.push(proto::Topic::FocusedWindow);
    }
    if previous.workspaces != next.workspaces {
        topics.push(proto::Topic::Workspaces);
    }
    if previous.outputs != next.outputs {
        topics.push(proto::Topic::Outputs);
    }
    if previous.night_light != next.night_light {
        topics.push(proto::Topic::NightLight);
    }
    if previous.windows != next.windows {
        topics.push(proto::Topic::Windows);
    }
    if previous.window_switcher != next.window_switcher {
        topics.push(proto::Topic::WindowSwitcher);
    }
    if previous.config_errors != next.config_errors {
        topics.push(proto::Topic::ConfigErrors);
    }
    if previous.anr != next.anr {
        topics.push(proto::Topic::Anr);
    }
    if previous.session_locked != next.session_locked {
        topics.push(proto::Topic::SessionLock);
    }
    if previous.keyboard_state != next.keyboard_state {
        topics.push(proto::Topic::KeyboardState);
    }
    topics
}

fn adopt_fd(fd: RawFd) -> OwnedFd {
    // SAFETY: the accept completion transferred ownership of this descriptor.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        os::unix::fs::{FileTypeExt, PermissionsExt},
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering::Relaxed},
        time::{SystemTime, UNIX_EPOCH},
    };

    use {
        super::{IpcConnectionId, IpcServer, IpcServerAction, IpcSnapshot, MAX_CONNECTIONS},
        crate::{
            capture,
            clients::{Client, ClientManager, ClientManagerAction, Resolved},
            input::SurfaceFocus,
            io_uring::model::IoUringAction,
            ipc::{
                connection::{IpcConnection, IpcConnectionAction},
                proto, snapshot,
            },
            protocol_generated::{WlSurfaceId, XdgSurfaceId, XdgToplevelId, XdgWmBaseId},
            runner::{Dispatcher, Model},
            state::{BackendOutputRef, DrmId, ObjectId, State},
            test_support::{
                get_toplevel_request, state_for_tests, test_client_and_dispatcher, test_output,
            },
            wayland_objects::{
                wl_surface::{Role, WlSurface},
                xdg_surface::{xdg_toplevel::XdgToplevel, XdgSurface},
            },
            window::WindowId,
        },
    };

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "tema-ipc-{}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Relaxed),
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn bind_is_mode_0600_replaces_a_stale_file_and_unlink_removes_it() {
        let dir = TempDir::new();
        let path = dir.path.join("sock");
        std::fs::write(&path, b"stale").unwrap();

        let server = IpcServer::bind(&path).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        assert!(meta.file_type().is_socket());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        drop(server);
        assert!(!path.exists());

        let mut server = IpcServer::bind(&path).unwrap();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        server
            .process(&mut state, IpcServerAction::Start, &mut dispatcher)
            .unwrap();
        server
            .process(&mut state, IpcServerAction::Stop, &mut dispatcher)
            .unwrap();
        assert!(!path.exists());
        let mut cancel_count = 0;
        dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
            if matches!(action, IoUringAction::Cancel { .. }) {
                cancel_count += 1;
            }
        });
        assert_eq!(cancel_count, 1);
    }

    #[test]
    fn connection_limit_warns_once_until_the_count_drops() {
        let dir = TempDir::new();
        let mut server = IpcServer::bind(dir.path.join("sock")).unwrap();
        for id in 0..MAX_CONNECTIONS {
            server.connections.insert(IpcConnectionId::from(id as u64));
        }
        assert!(server.connection_limit_reached());
        assert!(server.limit_warned);
        assert!(server.connection_limit_reached());
        assert!(server.limit_warned);

        server.connections.pop_first();
        assert!(!server.connection_limit_reached());
        assert!(!server.limit_warned);

        server.connections.insert(IpcConnectionId::from(1_000));
        assert!(server.connection_limit_reached());
        assert!(server.limit_warned);
    }

    #[test]
    fn refresh_after_a_title_change_sends_only_focused_window() {
        let dir = TempDir::new();
        let mut server = IpcServer::bind(dir.path.join("sock")).unwrap();
        let mut fixture = open_toplevel();
        capture::map_window(&mut fixture.state, &mut fixture.dispatcher, fixture.window);
        fixture.state.seats.seat0.keyboard_focus = Some(SurfaceFocus::new(fixture.root));
        let id = IpcConnectionId::from(1);
        server.connections.insert(id);
        server.subscribers.insert(id, BTreeSet::new());
        server.last = snapshot::build(&fixture.state);
        let before = server.last.clone();

        fixture.state.ipc_enabled = true;
        capture::retitle_window(
            &mut fixture.state,
            &mut fixture.dispatcher,
            fixture.window,
            "renamed".to_string(),
        );
        let queued = fixture
            .dispatcher
            .test_take_queued_actions::<IpcServerAction>();
        assert!(matches!(queued.as_slice(), [IpcServerAction::Refresh]));
        for action in queued {
            server
                .process(&mut fixture.state, action, &mut fixture.dispatcher)
                .unwrap();
        }
        let after = snapshot::build(&fixture.state);
        assert_eq!(
            super::changed_topics(&before, &after),
            vec![proto::Topic::FocusedWindow, proto::Topic::Windows]
        );
        assert_eq!(
            sent_lines(&mut fixture.dispatcher, id),
            vec![encoded_event(&after, proto::Topic::FocusedWindow)]
        );
        assert!(after.focused_window.unwrap().title.contains("renamed"));

        server
            .process(&mut fixture.state, IpcServerAction::Refresh, &mut fixture.dispatcher)
            .unwrap();
        assert!(sent_lines(&mut fixture.dispatcher, id).is_empty());
        assert!(fixture.state.ipc_dirty_topics.is_empty());
    }

    #[test]
    fn hooks_emit_the_diff_for_map_focus_title_workspace_and_close() {
        let dir = TempDir::new();
        let mut server = IpcServer::bind(dir.path.join("ipc")).unwrap();
        let mut manager = ClientManager::bind(dir.path.join("wl")).unwrap();
        let mut fixture = open_toplevel();
        // Creation queues workspace publication. Drain it before IPC is enabled
        // so the subscription baseline is the state the client is about to see.
        drain(&mut fixture.state, &mut fixture.dispatcher, &mut server, &mut manager);
        fixture.state.ipc_enabled = true;
        let id = IpcConnectionId::from(1);
        server.connections.insert(id);
        let mut connection =
            IpcConnection::new(id, std::fs::File::open("/dev/null").unwrap().into());
        let line = b"{\"request\":\"subscribe\",\"events\":[]}\n";
        let mut buffer = vec![0u8; line.len()].into_boxed_slice();
        buffer.copy_from_slice(line);
        connection
            .process(
                &mut fixture.state,
                IpcConnectionAction::Read { buffer },
                &mut fixture.dispatcher,
            )
            .unwrap();
        drain(&mut fixture.state, &mut fixture.dispatcher, &mut server, &mut manager);
        assert_eq!(connection.take_queued(), initial_bytes(&fixture.state));
        assert!(sent_lines(&mut fixture.dispatcher, id).is_empty());

        let before = snapshot::build(&fixture.state);
        capture::map_window(&mut fixture.state, &mut fixture.dispatcher, fixture.window);
        drain(&mut fixture.state, &mut fixture.dispatcher, &mut server, &mut manager);
        expect_diff(&mut fixture.dispatcher, id, &before, &snapshot::build(&fixture.state));

        let before = snapshot::build(&fixture.state);
        crate::input::set_keyboard_focus(
            &mut fixture.state,
            &mut fixture.dispatcher,
            crate::seats::SeatId::SEAT0,
            Some(SurfaceFocus::new(fixture.root)),
        );
        drain(&mut fixture.state, &mut fixture.dispatcher, &mut server, &mut manager);
        expect_diff(&mut fixture.dispatcher, id, &before, &snapshot::build(&fixture.state));

        let before = snapshot::build(&fixture.state);
        capture::retitle_window(
            &mut fixture.state,
            &mut fixture.dispatcher,
            fixture.window,
            "renamed".to_string(),
        );
        drain(&mut fixture.state, &mut fixture.dispatcher, &mut server, &mut manager);
        let after = snapshot::build(&fixture.state);
        assert_eq!(
            super::changed_topics(&before, &after),
            vec![proto::Topic::FocusedWindow, proto::Topic::Windows]
        );
        expect_diff(&mut fixture.dispatcher, id, &before, &after);

        let group_id = fixture
            .state
            .output_workspace_groups
            .get(&fixture.output_id)
            .copied()
            .unwrap();
        let second = fixture
            .state
            .workspace_groups
            .try_get(group_id)
            .unwrap()
            .workspaces[1];
        let before = snapshot::build(&fixture.state);
        assert!(fixture.state.activate_workspace(second));
        fixture
            .state
            .schedule_workspace_reconcile(&mut fixture.dispatcher);
        drain(&mut fixture.state, &mut fixture.dispatcher, &mut server, &mut manager);
        expect_diff(&mut fixture.dispatcher, id, &before, &snapshot::build(&fixture.state));

        let before = snapshot::build(&fixture.state);
        capture::unmap_window(&mut fixture.state, &mut fixture.dispatcher, fixture.window);
        drain(&mut fixture.state, &mut fixture.dispatcher, &mut server, &mut manager);
        expect_diff(&mut fixture.dispatcher, id, &before, &snapshot::build(&fixture.state));
    }

    fn drain(
        state: &mut State,
        dispatcher: &mut Dispatcher,
        server: &mut IpcServer,
        manager: &mut ClientManager,
    ) {
        loop {
            let manager_actions = dispatcher.test_take_queued_actions::<ClientManagerAction>();
            let server_actions = dispatcher.test_take_queued_actions::<IpcServerAction>();
            if manager_actions.is_empty() && server_actions.is_empty() {
                break;
            }
            for action in manager_actions {
                manager.process(state, action, dispatcher).unwrap();
            }
            for action in server_actions {
                server.process(state, action, dispatcher).unwrap();
            }
        }
    }

    fn expect_diff(
        dispatcher: &mut Dispatcher,
        id: IpcConnectionId,
        before: &IpcSnapshot,
        after: &IpcSnapshot,
    ) {
        let expected = super::changed_topics(before, after)
            .into_iter()
            .filter(|topic| !matches!(topic, proto::Topic::Windows | proto::Topic::WindowSwitcher))
            .map(|topic| encoded_event(after, topic))
            .collect::<Vec<_>>();
        assert_eq!(sent_lines(dispatcher, id), expected);
    }

    fn encoded_event(snapshot: &IpcSnapshot, topic: proto::Topic) -> String {
        let event = snapshot::topic(snapshot, topic).expect("bell is not a snapshot topic");
        String::from_utf8(proto::encode_line(&event)).unwrap()
    }

    #[test]
    fn bell_reaches_bell_and_all_topics_subscribers_only() {
        let dir = TempDir::new();
        let mut server = IpcServer::bind(dir.path.join("sock")).unwrap();
        let bell_id = IpcConnectionId::from(1);
        let all_id = IpcConnectionId::from(2);
        let focused_id = IpcConnectionId::from(3);
        server
            .subscribers
            .insert(bell_id, BTreeSet::from([proto::Topic::Bell]));
        server.subscribers.insert(all_id, BTreeSet::new());
        server
            .subscribers
            .insert(focused_id, BTreeSet::from([proto::Topic::FocusedWindow]));
        let before = server.last.clone();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        server
            .process(&mut state, IpcServerAction::Bell { window: Some(12) }, &mut dispatcher)
            .unwrap();
        let line = "{\"event\":\"bell\",\"window\":12}\n";
        assert_eq!(sent_lines(&mut dispatcher, bell_id), vec![line.to_string()]);
        assert_eq!(sent_lines(&mut dispatcher, all_id), vec![line.to_string()]);
        assert!(sent_lines(&mut dispatcher, focused_id).is_empty());
        assert_eq!(server.last, before);
        assert!(state.ipc_dirty_topics.is_empty());
    }

    fn initial_bytes(state: &State) -> Vec<u8> {
        let snapshot = snapshot::build(state);
        let mut bytes = proto::encode_line(&proto::Reply::Ok(proto::Response::Subscribed));
        for topic in [
            proto::Topic::FocusedWindow,
            proto::Topic::Workspaces,
            proto::Topic::Outputs,
            proto::Topic::NightLight,
        ] {
            bytes.extend(encoded_event(&snapshot, topic).into_bytes());
        }
        bytes
    }

    fn sent_lines(dispatcher: &mut Dispatcher, id: IpcConnectionId) -> Vec<String> {
        dispatcher
            .test_take_actions_for::<IpcConnectionAction, IpcConnectionId>(id)
            .into_iter()
            .filter_map(|action| match action {
                IpcConnectionAction::Send(bytes) => {
                    Some(String::from_utf8(bytes.to_vec()).unwrap())
                }
                _ => None,
            })
            .collect()
    }

    struct Fixture {
        state: State,
        dispatcher: Dispatcher,
        window: WindowId,
        root: Resolved<WlSurfaceId>,
        output_id: crate::state::OutputId,
        _client: Client,
    }

    fn open_toplevel() -> Fixture {
        let mut state = state_for_tests();
        let output_id = insert_named_output(&mut state, "DP-1");
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let (window, root) = {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            let (root, _) = client.insert_object(
                &mut state,
                WlSurface::new(WlSurfaceId::from(20), client.client_id(), 6),
            );
            {
                let surface = root.ref_mut(&mut state);
                assert!(surface
                    .set_role(Role::XdgSurface, &mut client_dispatcher)
                    .is_ok());
            }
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
                .test_set_identity("nvim — ~/src", "Alacritty");
            (window, root)
        };
        Fixture { state, dispatcher, window, root, output_id, _client: client }
    }

    #[test]
    fn night_light_actions_update_state_and_publish_event() {
        let dir = TempDir::new();
        let mut server = IpcServer::bind(dir.path.join("sock")).unwrap();
        let mut state = state_for_tests();
        state.ipc_enabled = true;
        let mut dispatcher = Dispatcher::default();

        let id = IpcConnectionId::from(1);
        server.connections.insert(id);
        server
            .subscribers
            .insert(id, BTreeSet::from([proto::Topic::NightLight]));
        server.last = snapshot::build(&state);

        server
            .process(
                &mut state,
                IpcServerAction::SetNightLight {
                    enabled: Some(true),
                    temperature: Some(3_200),
                    brightness: Some(crate::night_light::NightBrightness::from_f32(0.8).unwrap()),
                },
                &mut dispatcher,
            )
            .unwrap();
        assert!(state.night_light.enabled);
        assert_eq!(state.night_light.temperature, 3_200);
        assert_eq!(state.night_light.brightness.as_per_mille(), 800);

        for action in dispatcher.test_take_queued_actions::<IpcServerAction>() {
            server.process(&mut state, action, &mut dispatcher).unwrap();
        }
        assert_eq!(
            sent_lines(&mut dispatcher, id),
            vec!["{\"event\":\"night_light\",\"enabled\":true,\"temperature\":3200,\"brightness\":0.8}\n"]
        );

        server
            .process(&mut state, IpcServerAction::ToggleNightLight, &mut dispatcher)
            .unwrap();
        assert!(!state.night_light.enabled);
        for action in dispatcher.test_take_queued_actions::<IpcServerAction>() {
            server.process(&mut state, action, &mut dispatcher).unwrap();
        }
        assert_eq!(
            sent_lines(&mut dispatcher, id),
            vec!["{\"event\":\"night_light\",\"enabled\":false,\"temperature\":3200,\"brightness\":0.8}\n"]
        );
    }

    #[test]
    fn windows_topic_reaches_explicit_subscribers_only() {
        let dir = TempDir::new();
        let mut server = IpcServer::bind(dir.path.join("ipc")).unwrap();
        let mut manager = ClientManager::bind(dir.path.join("wl")).unwrap();
        let mut fixture = open_toplevel();
        drain(&mut fixture.state, &mut fixture.dispatcher, &mut server, &mut manager);
        fixture.state.ipc_enabled = true;

        let explicit_id = IpcConnectionId::from(1);
        let all_id = IpcConnectionId::from(2);
        server.connections.insert(explicit_id);
        server.connections.insert(all_id);
        server
            .subscribers
            .insert(explicit_id, BTreeSet::from([proto::Topic::Windows]));
        server.subscribers.insert(all_id, BTreeSet::new());
        server.last = snapshot::build(&fixture.state);

        capture::map_window(&mut fixture.state, &mut fixture.dispatcher, fixture.window);
        drain(&mut fixture.state, &mut fixture.dispatcher, &mut server, &mut manager);
        let mapped = snapshot::build(&fixture.state);
        assert_eq!(
            sent_lines(&mut fixture.dispatcher, explicit_id),
            vec![encoded_event(&mapped, proto::Topic::Windows)]
        );
        let all_mapped = sent_lines(&mut fixture.dispatcher, all_id);
        assert!(!all_mapped
            .iter()
            .any(|line| line.contains("\"event\":\"windows\"")));

        capture::retitle_window(
            &mut fixture.state,
            &mut fixture.dispatcher,
            fixture.window,
            "renamed".to_string(),
        );
        drain(&mut fixture.state, &mut fixture.dispatcher, &mut server, &mut manager);
        let retitled = snapshot::build(&fixture.state);
        assert_eq!(
            sent_lines(&mut fixture.dispatcher, explicit_id),
            vec![encoded_event(&retitled, proto::Topic::Windows)]
        );
        assert!(sent_lines(&mut fixture.dispatcher, all_id).is_empty());

        capture::unmap_window(&mut fixture.state, &mut fixture.dispatcher, fixture.window);
        drain(&mut fixture.state, &mut fixture.dispatcher, &mut server, &mut manager);
        let unmapped = snapshot::build(&fixture.state);
        assert_eq!(
            sent_lines(&mut fixture.dispatcher, explicit_id),
            vec![encoded_event(&unmapped, proto::Topic::Windows)]
        );
        let all_unmapped = sent_lines(&mut fixture.dispatcher, all_id);
        assert!(!all_unmapped
            .iter()
            .any(|line| line.contains("\"event\":\"windows\"")));
    }

    #[test]
    fn window_switcher_topic_reaches_explicit_subscribers_only() {
        let dir = TempDir::new();
        let mut server = IpcServer::bind(dir.path.join("ipc")).unwrap();
        let mut manager = ClientManager::bind(dir.path.join("wl")).unwrap();
        let mut fixture = open_toplevel();
        drain(&mut fixture.state, &mut fixture.dispatcher, &mut server, &mut manager);
        fixture.state.ipc_enabled = true;

        let explicit_id = IpcConnectionId::from(1);
        let all_id = IpcConnectionId::from(2);
        server.connections.insert(explicit_id);
        server.connections.insert(all_id);
        server
            .subscribers
            .insert(explicit_id, BTreeSet::from([proto::Topic::WindowSwitcher]));
        server.subscribers.insert(all_id, BTreeSet::new());
        server.last = snapshot::build(&fixture.state);

        fixture.state.window_switcher = Some(crate::window_switcher::WindowSwitcherSession {
            seat: crate::seats::SeatId::SEAT0,
            trigger_mods: 8,
            window_ids: vec![fixture.window],
            center_range: 0..1,
            current_workspace_index: Some(1),
            include_other_workspaces: false,
            selected: 0,
            output: Some("DP-1".to_string()),
        });
        crate::ipc::mark_dirty_topics(
            &mut fixture.state,
            &mut fixture.dispatcher,
            super::TopicMask::WINDOW_SWITCHER,
        );
        drain(&mut fixture.state, &mut fixture.dispatcher, &mut server, &mut manager);
        let active = snapshot::build(&fixture.state);
        assert_eq!(
            sent_lines(&mut fixture.dispatcher, explicit_id),
            vec![encoded_event(&active, proto::Topic::WindowSwitcher)]
        );
        assert!(sent_lines(&mut fixture.dispatcher, all_id).is_empty());

        fixture.state.window_switcher = None;
        crate::ipc::mark_dirty_topics(
            &mut fixture.state,
            &mut fixture.dispatcher,
            super::TopicMask::WINDOW_SWITCHER,
        );
        drain(&mut fixture.state, &mut fixture.dispatcher, &mut server, &mut manager);
        let inactive = snapshot::build(&fixture.state);
        assert_eq!(
            sent_lines(&mut fixture.dispatcher, explicit_id),
            vec![encoded_event(&inactive, proto::Topic::WindowSwitcher)]
        );
        assert!(sent_lines(&mut fixture.dispatcher, all_id).is_empty());
    }

    #[test]
    fn focus_window_cancels_active_window_switcher() {
        let dir = TempDir::new();
        let mut server = IpcServer::bind(dir.path.join("ipc")).unwrap();
        let mut manager = ClientManager::bind(dir.path.join("wl")).unwrap();
        let mut fixture = open_toplevel();
        fixture
            .root
            .ref_mut(&mut fixture.state)
            .test_map(ObjectId::from(999usize), 0, 0, 100, 100);
        capture::map_window(&mut fixture.state, &mut fixture.dispatcher, fixture.window);
        drain(&mut fixture.state, &mut fixture.dispatcher, &mut server, &mut manager);
        fixture.state.ipc_enabled = true;

        fixture.state.window_switcher = Some(crate::window_switcher::WindowSwitcherSession {
            seat: crate::seats::SeatId::SEAT0,
            trigger_mods: 8,
            window_ids: vec![fixture.window],
            center_range: 0..1,
            current_workspace_index: Some(1),
            include_other_workspaces: false,
            selected: 0,
            output: Some("DP-1".to_string()),
        });
        server
            .process(
                &mut fixture.state,
                IpcServerAction::FocusWindow { id: fixture.window.as_u64() },
                &mut fixture.dispatcher,
            )
            .unwrap();
        assert!(fixture.state.window_switcher.is_none());
        assert_eq!(
            fixture
                .state
                .focused_window_for_seat(crate::seats::SeatId::SEAT0),
            Some(fixture.window)
        );
    }

    #[test]
    fn config_errors_topic_reaches_explicit_subscribers_only() {
        let dir = TempDir::new();
        let mut server = IpcServer::bind(dir.path.join("ipc")).unwrap();
        let mut state = state_for_tests();
        state.ipc_enabled = true;

        let explicit_id = IpcConnectionId::from(1);
        let all_id = IpcConnectionId::from(2);
        server.connections.insert(explicit_id);
        server.connections.insert(all_id);
        server
            .subscribers
            .insert(explicit_id, BTreeSet::from([proto::Topic::ConfigErrors]));
        server.subscribers.insert(all_id, BTreeSet::new());
        server.last = snapshot::build(&state);

        let mut dispatcher = Dispatcher::default();
        state.config_errors = vec!["unknown key `foo`".to_string()];
        state.ipc_dirty_topics |= super::TopicMask::CONFIG_ERRORS;
        server
            .process(&mut state, IpcServerAction::Refresh, &mut dispatcher)
            .unwrap();
        assert_eq!(
            sent_lines(&mut dispatcher, explicit_id),
            vec!["{\"event\":\"config_errors\",\"errors\":[\"unknown key `foo`\"]}\n"]
        );
        assert!(sent_lines(&mut dispatcher, all_id).is_empty());

        state.config_errors.clear();
        state.ipc_dirty_topics |= super::TopicMask::CONFIG_ERRORS;
        server
            .process(&mut state, IpcServerAction::Refresh, &mut dispatcher)
            .unwrap();
        assert_eq!(
            sent_lines(&mut dispatcher, explicit_id),
            vec!["{\"event\":\"config_errors\",\"errors\":[]}\n"]
        );
        assert!(sent_lines(&mut dispatcher, all_id).is_empty());
    }

    #[test]
    fn anr_topic_reaches_explicit_subscribers_only_and_wait_window_clears_it() {
        let dir = TempDir::new();
        let mut server = IpcServer::bind(dir.path.join("ipc")).unwrap();
        let mut manager = ClientManager::bind(dir.path.join("wl")).unwrap();
        let mut fixture = open_toplevel();
        drain(&mut fixture.state, &mut fixture.dispatcher, &mut server, &mut manager);
        fixture.state.ipc_enabled = true;

        let explicit_id = IpcConnectionId::from(1);
        let all_id = IpcConnectionId::from(2);
        server.connections.insert(explicit_id);
        server.connections.insert(all_id);
        server
            .subscribers
            .insert(explicit_id, BTreeSet::from([proto::Topic::Anr]));
        server.subscribers.insert(all_id, BTreeSet::new());
        server.last = snapshot::build(&fixture.state);

        let t0 = std::time::Instant::now();
        let timeout_ms = u64::from(fixture.state.config.general.anr_timeout_ms);
        crate::anr::ping_window(&mut fixture.state, fixture.window, t0, &mut fixture.dispatcher);
        crate::anr::on_timer_fired(
            &mut fixture.state,
            t0 + std::time::Duration::from_millis(timeout_ms + 1),
            &mut fixture.dispatcher,
        );
        drain(&mut fixture.state, &mut fixture.dispatcher, &mut server, &mut manager);

        let flagged = snapshot::build(&fixture.state);
        assert_eq!(flagged.anr.len(), 1);
        assert_eq!(flagged.anr[0].window_id, fixture.window.as_u64());
        assert_eq!(
            sent_lines(&mut fixture.dispatcher, explicit_id),
            vec![encoded_event(&flagged, proto::Topic::Anr)]
        );
        assert!(sent_lines(&mut fixture.dispatcher, all_id).is_empty());

        server
            .process(
                &mut fixture.state,
                IpcServerAction::WaitWindow { id: fixture.window.as_u64() },
                &mut fixture.dispatcher,
            )
            .unwrap();
        drain(&mut fixture.state, &mut fixture.dispatcher, &mut server, &mut manager);

        let snoozed = snapshot::build(&fixture.state);
        assert_eq!(snoozed.anr.len(), 1);
        assert!(snoozed.anr[0].snoozed);
        assert_eq!(
            sent_lines(&mut fixture.dispatcher, explicit_id),
            vec![encoded_event(&snoozed, proto::Topic::Anr)]
        );
        assert!(sent_lines(&mut fixture.dispatcher, all_id).is_empty());
    }

    #[test]
    fn session_lock_changed_topics_emits_on_lock_and_unlock() {
        let unlocked = IpcSnapshot { session_locked: false, ..IpcSnapshot::default() };
        let locked = IpcSnapshot { session_locked: true, ..IpcSnapshot::default() };

        assert_eq!(super::changed_topics(&unlocked, &unlocked), Vec::<proto::Topic>::new());
        assert_eq!(super::changed_topics(&locked, &locked), Vec::<proto::Topic>::new());
        assert_eq!(super::changed_topics(&unlocked, &locked), vec![proto::Topic::SessionLock]);
        assert_eq!(super::changed_topics(&locked, &unlocked), vec![proto::Topic::SessionLock]);

        let dir = TempDir::new();
        let mut server = IpcServer::bind(dir.path.join("ipc")).unwrap();
        let mut state = state_for_tests();
        state.ipc_enabled = true;

        let explicit_id = IpcConnectionId::from(1);
        let all_id = IpcConnectionId::from(2);
        server.connections.insert(explicit_id);
        server.connections.insert(all_id);
        server
            .subscribers
            .insert(explicit_id, BTreeSet::from([proto::Topic::SessionLock]));
        server.subscribers.insert(all_id, BTreeSet::new());
        server.last = snapshot::build(&state);
        assert!(!server.last.session_locked);

        // Lock transition reaches explicit subscriber only.
        let mut dispatcher = Dispatcher::default();
        server.last.session_locked = false;
        let next_locked = IpcSnapshot { session_locked: true, ..server.last.clone() };
        let topics = super::changed_topics(&server.last, &next_locked);
        assert_eq!(topics, vec![proto::Topic::SessionLock]);
        server.last = next_locked;
        let event = snapshot::topic(&server.last, proto::Topic::SessionLock).unwrap();
        assert_eq!(event, proto::Event::SessionLock { locked: true });
        let bytes = proto::encode_line(&event);
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            "{\"event\":\"session_lock\",\"locked\":true}\n"
        );
        // Also verify `refresh` skips opt-out `all_id` subscriber when `session_locked` differs.
        server.last.session_locked = true;
        state.ipc_dirty_topics |= super::TopicMask::SESSION_LOCK;
        server
            .process(&mut state, IpcServerAction::Refresh, &mut dispatcher)
            .unwrap();
        assert_eq!(
            sent_lines(&mut dispatcher, explicit_id),
            vec!["{\"event\":\"session_lock\",\"locked\":false}\n"]
        );
        assert!(sent_lines(&mut dispatcher, all_id).is_empty());
    }

    #[test]
    fn push_event_global_shortcuts_reaches_explicit_subscribers_only() {
        let dir = TempDir::new();
        let mut server = IpcServer::bind(dir.path.join("ipc")).unwrap();
        let mut state = state_for_tests();
        state.ipc_enabled = true;

        let explicit_id = IpcConnectionId::from(1);
        let all_id = IpcConnectionId::from(2);
        server.connections.insert(explicit_id);
        server.connections.insert(all_id);
        server
            .subscribers
            .insert(explicit_id, BTreeSet::from([proto::Topic::GlobalShortcuts]));
        server.subscribers.insert(all_id, BTreeSet::new());

        let mut dispatcher = Dispatcher::default();
        server
            .process(
                &mut state,
                IpcServerAction::PushEvent(
                    proto::Topic::GlobalShortcuts,
                    proto::Event::GlobalShortcutActivated {
                        session_id: "s1".to_string(),
                        shortcut_id: "mute".to_string(),
                        timestamp_ms: 42,
                    },
                ),
                &mut dispatcher,
            )
            .unwrap();

        assert_eq!(
            sent_lines(&mut dispatcher, explicit_id),
            vec!["{\"event\":\"global_shortcut_activated\",\"session_id\":\"s1\",\"shortcut_id\":\"mute\",\"timestamp_ms\":42}\n"]
        );
        assert!(sent_lines(&mut dispatcher, all_id).is_empty());
    }

    #[test]
    fn toggle_and_cycle_monocle_actions_update_target_workspace() {
        let dir = TempDir::new();
        let mut server = IpcServer::bind(dir.path.join("ipc")).unwrap();
        let mut state = state_for_tests();
        let out_a = insert_named_output(&mut state, "DP-1");
        let out_b = insert_named_output(&mut state, "HDMI-A-1");
        let ws_a = state.active_workspace_for_output(out_a).unwrap();
        let ws_b = state.active_workspace_for_output(out_b).unwrap();
        let mut dispatcher = Dispatcher::default();

        // Named output targets ws_b even though seat0 is on out_a.
        server
            .process(
                &mut state,
                IpcServerAction::ToggleMonocle { output: Some("HDMI-A-1".to_string()) },
                &mut dispatcher,
            )
            .unwrap();
        assert!(state.workspaces[ws_b].layout.monocle);
        assert!(!state.workspaces[ws_a].layout.monocle);

        // None targets seat0's active workspace (ws_a).
        server
            .process(&mut state, IpcServerAction::ToggleMonocle { output: None }, &mut dispatcher)
            .unwrap();
        assert!(state.workspaces[ws_a].layout.monocle);

        // Cycle on empty workspace is a clean no-op.
        server
            .process(
                &mut state,
                IpcServerAction::CycleMonocle {
                    output: Some("HDMI-A-1".to_string()),
                    reverse: true,
                },
                &mut dispatcher,
            )
            .unwrap();
        assert!(state.workspaces[ws_b].layout.monocle);
    }

    #[test]
    fn refresh_with_no_subscribers_clears_dirty_without_updating_last() {
        let dir = TempDir::new();
        let mut server = IpcServer::bind(dir.path.join("ipc")).unwrap();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();

        let initial_last = server.last.clone();
        assert!(server.subscribers.is_empty());

        insert_named_output(&mut state, "DP-1");
        state.night_light.enabled = true;
        state.ipc_dirty_topics |= super::TopicMask::OUTPUTS | super::TopicMask::NIGHT_LIGHT;

        server
            .process(&mut state, IpcServerAction::Refresh, &mut dispatcher)
            .unwrap();
        assert!(state.ipc_dirty_topics.is_empty());
        assert_eq!(server.last, initial_last);
        assert_ne!(server.last, snapshot::build(&state));

        let id = IpcConnectionId::from(1);
        server.connections.insert(id);
        let mut connection =
            IpcConnection::new(id, std::fs::File::open("/dev/null").unwrap().into());
        assert!(connection
            .process(
                &mut state,
                IpcConnectionAction::Read {
                    buffer: b"{\"request\":\"subscribe\",\"events\":[]}\n"
                        .to_vec()
                        .into_boxed_slice(),
                },
                &mut dispatcher,
            )
            .is_ok());
        for action in dispatcher.test_take_queued_actions::<IpcServerAction>() {
            server.process(&mut state, action, &mut dispatcher).unwrap();
        }
        let full = snapshot::build(&state);
        assert_eq!(server.last.focused_window, full.focused_window);
        assert_eq!(server.last.workspaces, full.workspaces);
        assert_eq!(server.last.outputs, full.outputs);
        assert_eq!(server.last.night_light, full.night_light);
        assert_eq!(server.last.keyboard_state, proto::KeyboardStateInfo::default());

        state.night_light.enabled = false;
        state.ipc_dirty_topics |= super::TopicMask::NIGHT_LIGHT;
        server
            .process(&mut state, IpcServerAction::Refresh, &mut dispatcher)
            .unwrap();
        assert!(state.ipc_dirty_topics.is_empty());
        assert_eq!(
            sent_lines(&mut dispatcher, id),
            vec!["{\"event\":\"night_light\",\"enabled\":false,\"temperature\":3500,\"brightness\":1.0}\n"]
        );
    }

    fn insert_named_output(state: &mut State, name: &str) -> crate::state::OutputId {
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let mut output = test_output(backend, 1, 10, 20, 2560, 1440, name);
        output.make = "Dell".to_string();
        output.model = "U2723QE".to_string();
        output.description = "Dell Inc. U2723QE".to_string();
        state.insert_output(output)
    }

    #[test]
    fn refresh_skips_unsubscribed_and_unchanged_topics() {
        let dir = TempDir::new();
        let mut server = IpcServer::bind(dir.path.join("ipc")).unwrap();
        let mut state = state_for_tests();
        state.ipc_enabled = true;
        let mut dispatcher = Dispatcher::default();

        let id = IpcConnectionId::from(1);
        server.connections.insert(id);
        server
            .process(
                &mut state,
                IpcServerAction::Subscribed { id, topics: BTreeSet::new() },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(server.last.keyboard_state, proto::KeyboardStateInfo::default());

        // Marking an unsubscribed topic dirty skips building and encoding it.
        state.ipc_dirty_topics = super::TopicMask::KEYBOARD_STATE;
        server
            .process(&mut state, IpcServerAction::Refresh, &mut dispatcher)
            .unwrap();
        assert_eq!(server.last.keyboard_state, proto::KeyboardStateInfo::default());
        assert!(sent_lines(&mut dispatcher, id).is_empty());
        assert!(state.ipc_dirty_topics.is_empty());

        // Marking a subscribed but unchanged topic dirty sends nothing.
        state.ipc_dirty_topics = super::TopicMask::NIGHT_LIGHT;
        server
            .process(&mut state, IpcServerAction::Refresh, &mut dispatcher)
            .unwrap();
        assert!(sent_lines(&mut dispatcher, id).is_empty());
        assert!(state.ipc_dirty_topics.is_empty());
    }

    #[test]
    fn new_subscriber_does_not_clobber_existing_subscriber_pending_diffs() {
        let dir = TempDir::new();
        let mut server = IpcServer::bind(dir.path.join("ipc")).unwrap();
        let mut state = state_for_tests();
        state.ipc_enabled = true;
        let mut dispatcher = Dispatcher::default();

        let sub_a = IpcConnectionId::from(1);
        server.connections.insert(sub_a);
        server
            .process(
                &mut state,
                IpcServerAction::Subscribed {
                    id: sub_a,
                    topics: BTreeSet::from([proto::Topic::Outputs]),
                },
                &mut dispatcher,
            )
            .unwrap();
        assert!(server.last.outputs.is_empty());

        // An output changes before Refresh runs, and another subscriber joins with
        // an overlapping topic (`Outputs`) plus a new topic (`SessionLock`).
        insert_named_output(&mut state, "DP-1");
        state.ipc_dirty_topics |= super::TopicMask::OUTPUTS;
        server.last.session_locked = true;

        let sub_b = IpcConnectionId::from(2);
        server.connections.insert(sub_b);
        server
            .process(
                &mut state,
                IpcServerAction::Subscribed {
                    id: sub_b,
                    topics: BTreeSet::from([proto::Topic::Outputs, proto::Topic::SessionLock]),
                },
                &mut dispatcher,
            )
            .unwrap();

        // Only `session_locked` (new) was initialized; `outputs` (already subscribed)
        // was not clobbered.
        assert!(!server.last.session_locked);
        assert!(server.last.outputs.is_empty());

        server
            .process(&mut state, IpcServerAction::Refresh, &mut dispatcher)
            .unwrap();
        let expected_outputs = snapshot::outputs(&state);
        assert_eq!(server.last.outputs, expected_outputs);
        let expected_line = String::from_utf8(proto::encode_line(&proto::Event::Outputs {
            outputs: expected_outputs,
        }))
        .unwrap();
        assert_eq!(sent_lines(&mut dispatcher, sub_a), vec![expected_line.clone()]);
        assert_eq!(sent_lines(&mut dispatcher, sub_b), vec![expected_line]);
    }

    #[test]
    fn presentation_stats_topic_is_opt_in_and_timer_disarms_when_unsubscribed() {
        let dir = TempDir::new();
        let mut server = IpcServer::bind(dir.path.join("ipc")).unwrap();
        let mut state = state_for_tests();
        state.ipc_enabled = true;
        let mut dispatcher = Dispatcher::default();

        assert!(server.stats_timer.is_none());
        assert!(server.stats_timer_ring_id.is_none());

        // An all-topics (`events: []`) subscriber must NOT arm the timer or receive ticks.
        let all_id = IpcConnectionId::from(1);
        server.connections.insert(all_id);
        server
            .process(
                &mut state,
                IpcServerAction::Subscribed { id: all_id, topics: BTreeSet::new() },
                &mut dispatcher,
            )
            .unwrap();
        assert!(server.stats_timer.is_none());
        assert!(server.stats_timer_ring_id.is_none());
        assert!(dispatcher
            .test_take_queued_actions::<IoUringAction>()
            .is_empty());

        // Subscribing explicitly to `PresentationStats` lazily creates and arms the TimerFd.
        let stats_a = IpcConnectionId::from(2);
        server.connections.insert(stats_a);
        server
            .process(
                &mut state,
                IpcServerAction::Subscribed {
                    id: stats_a,
                    topics: BTreeSet::from([proto::Topic::PresentationStats]),
                },
                &mut dispatcher,
            )
            .unwrap();
        assert!(server.stats_timer.is_some());
        let first_ring_id = server.stats_timer_ring_id.expect("timer armed");
        let actions = dispatcher.test_take_queued_actions::<IoUringAction>();
        assert!(matches!(
            actions.as_slice(),
            [IoUringAction::Read { id: Some(id), .. }] if *id == first_ring_id
        ));

        // A second subscriber reuses the armed timer without submitting another Read.
        let stats_b = IpcConnectionId::from(3);
        server.connections.insert(stats_b);
        server
            .process(
                &mut state,
                IpcServerAction::Subscribed {
                    id: stats_b,
                    topics: BTreeSet::from([proto::Topic::PresentationStats]),
                },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(server.stats_timer_ring_id, Some(first_ring_id));
        assert!(dispatcher
            .test_take_queued_actions::<IoUringAction>()
            .is_empty());

        // Stale/cancelled RingId completion is ignored.
        server
            .process(
                &mut state,
                IpcServerAction::PresentationStatsTick {
                    id: crate::io_uring::ring::RingId::fresh(),
                },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(server.stats_timer_ring_id, Some(first_ring_id));
        assert!(sent_lines(&mut dispatcher, stats_a).is_empty());
        assert!(sent_lines(&mut dispatcher, stats_b).is_empty());
        assert!(dispatcher
            .test_take_queued_actions::<IoUringAction>()
            .is_empty());

        // Matching tick pushes Event::PresentationStats only to explicit subscribers and re-arms.
        server
            .process(
                &mut state,
                IpcServerAction::PresentationStatsTick { id: first_ring_id },
                &mut dispatcher,
            )
            .unwrap();
        let expected_line = String::from_utf8(proto::encode_line(
            &proto::Event::PresentationStats(snapshot::presentation_stats(&state)),
        ))
        .unwrap();
        assert_eq!(sent_lines(&mut dispatcher, stats_a), vec![expected_line.clone()]);
        assert_eq!(sent_lines(&mut dispatcher, stats_b), vec![expected_line]);
        assert!(sent_lines(&mut dispatcher, all_id).is_empty());
        let second_ring_id = server.stats_timer_ring_id.expect("timer re-armed");
        assert_ne!(second_ring_id, first_ring_id);
        let actions = dispatcher.test_take_queued_actions::<IoUringAction>();
        assert!(matches!(
            actions.as_slice(),
            [IoUringAction::Read { id: Some(id), .. }] if *id == second_ring_id
        ));

        // Closing one subscriber while another remains keeps the timer armed.
        server
            .process(&mut state, IpcServerAction::ConnectionClosed { id: stats_a }, &mut dispatcher)
            .unwrap();
        assert_eq!(server.stats_timer_ring_id, Some(second_ring_id));
        assert!(dispatcher
            .test_take_queued_actions::<IoUringAction>()
            .is_empty());

        // Closing the last subscriber disarms and cancels the Read, keeping TimerFd alive.
        server
            .process(&mut state, IpcServerAction::ConnectionClosed { id: stats_b }, &mut dispatcher)
            .unwrap();
        assert!(server.stats_timer.is_some());
        assert!(server.stats_timer_ring_id.is_none());
        let actions = dispatcher.test_take_queued_actions::<IoUringAction>();
        assert!(matches!(
            actions.as_slice(),
            [IoUringAction::Cancel { target }] if *target == second_ring_id
        ));

        // Re-subscribing reuses the kept TimerFd and arms a fresh Read, and Stop cancels it.
        server.connections.insert(stats_a);
        server
            .process(
                &mut state,
                IpcServerAction::Subscribed {
                    id: stats_a,
                    topics: BTreeSet::from([proto::Topic::PresentationStats]),
                },
                &mut dispatcher,
            )
            .unwrap();
        let third_ring_id = server
            .stats_timer_ring_id
            .expect("timer re-armed on resubscribe");
        let _ = dispatcher.test_take_queued_actions::<IoUringAction>();

        server
            .process(&mut state, IpcServerAction::Stop, &mut dispatcher)
            .unwrap();
        assert!(server.subscribers.is_empty());
        assert!(server.stats_timer.is_some());
        assert!(server.stats_timer_ring_id.is_none());
        let actions = dispatcher.test_take_queued_actions::<IoUringAction>();
        assert!(matches!(
            actions.as_slice(),
            [IoUringAction::Cancel { target }] if *target == third_ring_id
        ));
    }

    #[test]
    fn set_config_override_applies_in_ram_and_auto_reverts_on_connection_close() {
        let dir = TempDir::new();
        let mut server = IpcServer::bind(dir.path.join("ipc")).unwrap();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let base_config = state.config.clone();
        let base_rounding = base_config.decorations.rounding;

        let conn1 = IpcConnectionId::from(1);
        let conn2 = IpcConnectionId::from(2);
        server.connections.insert(conn1);
        server.connections.insert(conn2);

        let override_cfg = crate::config::RuntimeConfig::parse_from_str(
            base_config.path().to_path_buf(),
            base_config.included_paths().to_vec(),
            "decorations { rounding 42 }",
            &state.xkb,
        )
        .unwrap();
        assert_ne!(override_cfg.decorations.rounding, base_rounding);

        server
            .process(
                &mut state,
                IpcServerAction::SetConfigOverride {
                    id: conn1,
                    config: Some(Box::new(override_cfg)),
                },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(state.config.decorations.rounding, 42);
        assert_eq!(server.config_override_owner, Some(conn1));
        assert_eq!(server.config_override_base.as_ref(), Some(&base_config));

        // Closing a non-owner connection leaves the override active.
        server
            .process(&mut state, IpcServerAction::ConnectionClosed { id: conn2 }, &mut dispatcher)
            .unwrap();
        assert_eq!(state.config.decorations.rounding, 42);
        assert_eq!(server.config_override_owner, Some(conn1));

        // Closing the owner connection reverts state.config to the exact saved base config.
        server
            .process(&mut state, IpcServerAction::ConnectionClosed { id: conn1 }, &mut dispatcher)
            .unwrap();
        assert_eq!(state.config, base_config);
        assert_eq!(server.config_override_owner, None);
        assert!(server.config_override_base.is_none());
    }

    #[test]
    fn set_config_override_none_and_clear_on_disk_reload() {
        let dir = TempDir::new();
        let mut server = IpcServer::bind(dir.path.join("ipc")).unwrap();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let base_config = state.config.clone();

        let conn1 = IpcConnectionId::from(1);
        server.connections.insert(conn1);

        let override_cfg = crate::config::RuntimeConfig::parse_from_str(
            base_config.path().to_path_buf(),
            base_config.included_paths().to_vec(),
            "effects { blur { enabled #false } }",
            &state.xkb,
        )
        .unwrap();
        let expected_blur = override_cfg.effects.blur;

        server
            .process(
                &mut state,
                IpcServerAction::SetConfigOverride {
                    id: conn1,
                    config: Some(Box::new(override_cfg.clone())),
                },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(state.config.effects.blur, expected_blur);
        assert!(server.config_override_base.is_some());

        // Sending config: None reverts immediately and clears config_override_base.
        server
            .process(
                &mut state,
                IpcServerAction::SetConfigOverride { id: conn1, config: None },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(state.config, base_config);
        assert_eq!(server.config_override_owner, None);
        assert!(server.config_override_base.is_none());

        // Apply override again, then ClearConfigOverride (as dispatched by reload_from_disk)
        // followed by ConnectionClosed { id: conn1 }: ConnectionClosed must NOT revert state.config.
        server
            .process(
                &mut state,
                IpcServerAction::SetConfigOverride {
                    id: conn1,
                    config: Some(Box::new(override_cfg)),
                },
                &mut dispatcher,
            )
            .unwrap();
        let reloaded_cfg = crate::config::RuntimeConfig::parse_from_str(
            base_config.path().to_path_buf(),
            base_config.included_paths().to_vec(),
            "decorations { rounding 17 }",
            &state.xkb,
        )
        .unwrap();
        crate::config::apply_runtime_config(
            &mut state,
            &mut dispatcher,
            reloaded_cfg.clone(),
            crate::config::ReloadTrigger::ManualBinding,
        );
        server
            .process(&mut state, IpcServerAction::ClearConfigOverride, &mut dispatcher)
            .unwrap();
        assert_eq!(server.config_override_owner, None);
        assert!(server.config_override_base.is_none());

        server
            .process(&mut state, IpcServerAction::ConnectionClosed { id: conn1 }, &mut dispatcher)
            .unwrap();
        assert_eq!(state.config, reloaded_cfg);
    }

    #[test]
    fn focus_output_moves_seat0_pointer_to_target_output_center_and_force_full_redraw_marks_dirty()
    {
        let dir = TempDir::new();
        let mut server = IpcServer::bind(dir.path.join("ipc")).unwrap();
        let mut state = state_for_tests();
        state.ipc_enabled = true;
        let mut dispatcher = Dispatcher::default();

        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let out1 = state.insert_output(test_output(backend, 1, 0, 0, 1000, 800, "out-1"));
        let out2 = state.insert_output(test_output(backend, 2, 1000, 0, 1200, 600, "out-2"));
        assert_eq!(state.active_output_id_for_seat(crate::seats::SeatId::SEAT0), Some(out1));

        server
            .process(
                &mut state,
                IpcServerAction::FocusOutput { output: "out-2".to_string() },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(state.active_output_id_for_seat(crate::seats::SeatId::SEAT0), Some(out2));
        assert_eq!(state.seats[crate::seats::SeatId::SEAT0].pointer_position(), (1600.0, 300.0));
        let _ = dispatcher.test_take_queued_actions::<crate::scheduler::OutputSchedulerAction>();

        let dirty_before = state.outputs[out2].scene_dirty_gen();
        server
            .process(
                &mut state,
                IpcServerAction::ForceFullRedraw { output: Some("out-2".to_string()) },
                &mut dispatcher,
            )
            .unwrap();
        assert!(state.outputs[out2].scene_dirty_gen() > dirty_before);
        let sched_actions =
            dispatcher.test_take_queued_actions::<crate::scheduler::OutputSchedulerAction>();
        assert!(sched_actions.iter().any(|action| {
            matches!(action, crate::scheduler::OutputSchedulerAction::RequestFrame { .. })
        }));
    }
}
