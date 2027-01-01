use std::{
    collections::{BTreeMap, BTreeSet},
    os::{
        fd::{AsFd, AsRawFd, OwnedFd, RawFd},
        unix::prelude::OsStrExt,
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// Minimum interval between user-input-triggered connector probes for DRM devices
/// waiting for a monitor to return.
const INPUT_MONITOR_PROBE_COOLDOWN: Duration = Duration::from_secs(2);

use nix::{
    fcntl::{
        self,
        FcntlArg::{self, F_GETFL},
        OFlag,
    },
    sys::stat::{major, minor},
};

use crate::{
    clients::ClientManagerAction,
    dbus::DbusAction,
    drm::{
        discard_backend_presentation_feedbacks,
        lease::{ConnectorDiff, LeaseableConnector},
        quiesce_backend, resume_drm_backend, sync_output_nodes_for_backend, Drm, DrmReader,
    },
    globals::Global,
    io_uring::{
        model::IoUringAction,
        ring::{PollCompleted, RingId},
    },
    kms::ConnectorId,
    libinput::LibinputAction,
    runner::{
        session_shutdown, Dispatcher, Model, ModelAction, ModelFailure, Redispatcher, SessionFault,
        ShutdownReason,
    },
    seat,
    state::{BackendOutputRef, DrmId, Output, OutputId, State},
    wayland_objects::{
        hyprland_ctm_control_manager_v1::HyprlandCtmControlManagerV1Global,
        wl_output::WlOutputGlobal,
        wp_drm_lease_device_v1::{
            broadcast_lease_connector_diff, withdraw_all_lease_connectors_for_drm,
            WpDrmLeaseDeviceV1Global,
        },
        wp_drm_lease_v1::{finish_all_leases_for_drm, finish_leases_by_ids},
        wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1Global,
        zwlr_gamma_control_manager_v1::ZwlrGammaControlManagerV1Global,
    },
};

#[derive(Debug, PartialEq, Eq)]
enum Bringup {
    Continue,
    WaitForDevice,
    FatalNoOutput,
}

#[derive(Debug)]
pub struct Device {
    pub devnum: libc::dev_t,
    pub path_node: PathBuf,
    pub fd: RawFd,
}

impl Device {
    pub fn major(&self) -> u32 {
        major(self.devnum).try_into().unwrap()
    }

    pub fn minor(&self) -> u32 {
        minor(self.devnum).try_into().unwrap()
    }
}

enum PendingControl {
    Drm(udev::Device),
    Input(udev::Device),
}

pub struct Udev {
    udev_monitor: udev::MonitorSocket,
    pending: BTreeMap<libc::dev_t, PendingControl>,
    /// DRM devices from the initial scan that have not finished TakeDevice.
    initial_drm: BTreeSet<libc::dev_t>,
    /// Devnodes kept so a paused input device can be opened again.
    retained_inputs: BTreeMap<libc::dev_t, String>,
    /// TakeDevice results for a session that was not active yet.
    parked: BTreeMap<libc::dev_t, ParkedSessionDevice>,
    /// Resume fds kept until the session is active and the device can be restored.
    resumed_fds: BTreeMap<libc::dev_t, OwnedFd>,
    /// Live or parked DRM devices waiting for a resume fd before they are modeset.
    awaiting_drm_resume: BTreeSet<libc::dev_t>,
    /// Live DRM devices whose last monitor was unplugged. They keep the session up
    /// until a monitor returns.
    awaiting_monitor: BTreeSet<libc::dev_t>,
    /// Timestamp of the last input-triggered probe of `awaiting_monitor` devices.
    last_input_probe: Option<Instant>,
    poll_op_id: Option<RingId>,
    startup_summary_logged: bool,
}

struct ParkedSessionDevice {
    kind: ParkedKind,
    fd: Option<OwnedFd>,
}

enum ParkedKind {
    Input,
    Drm(udev::Device),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DevicePauseKind {
    /// Stop using the device, then call PauseDeviceComplete.
    Pause,
    /// Stop using the device immediately. Logind does not wait for an ack.
    Force,
    /// The device was removed. Logind does not wait for an ack.
    Gone,
}

pub enum UdevAction {
    Start,
    Event,
    DeviceTaken {
        fd: OwnedFd,
        inactive: bool,
        devnum: libc::dev_t,
    },
    DeviceTakeFailed {
        devnum: libc::dev_t,
    },
    PollFailed {
        message: String,
    },
    /// A DRM backend's GPU renderer reported unrecoverable device loss.
    DrmDeviceLost {
        drm_id: DrmId,
    },
    FinalizeBackendRemoval {
        drm_id: DrmId,
    },
    /// The models of an unplugged output have stopped: release its CRTC and buffers.
    FinalizeOutputRemoval {
        drm_id: DrmId,
        drm_crtc_id: u32,
        retry_plugged: bool,
    },
    /// Logind asked this session to stop using `devnum`.
    PauseDevice {
        devnum: libc::dev_t,
        kind: DevicePauseKind,
    },
    /// Logind handed back a device fd. The fd is owned by this action exactly once.
    ResumeDevice {
        devnum: libc::dev_t,
        fd: OwnedFd,
    },
    /// The session is active, so parked input devices may be opened.
    SessionActive,
    /// path_add_device failed. Drop this input device and keep the session.
    InputLost {
        devnum: libc::dev_t,
    },
    /// User input arrived while at least one DRM device is awaiting a monitor;
    /// reprobe `awaiting_monitor` devices (rate-limited) so runtime-suspended GPUs
    /// wake and detect reconnected monitors.
    ProbeAwaitingMonitors,
    Stop,
}

impl ModelAction for UdevAction {
    fn coalesce(&self) -> bool {
        matches!(self, Self::ProbeAwaitingMonitors)
    }
}

impl Model for Udev {
    type State = State;
    type Action = UdevAction;
    const START: Option<Self::Action> = Some(Self::Action::Start);
    const STOP: Option<Self::Action> = Some(Self::Action::Stop);

    fn process(
        &mut self,
        state: &mut State,
        action: Self::Action,
        dispatcher: &mut Dispatcher,
    ) -> std::result::Result<(), crate::runner::ModelFailure> {
        match action {
            UdevAction::Start => {
                state.on_battery = is_on_battery_at(Path::new("/sys/class/power_supply"));
                self.dispatch_poll(dispatcher);
                if let Err(error) = self.enumerate(dispatcher) {
                    return Err(ModelFailure::Shutdown(ShutdownReason::Fatal {
                        source: "udev",
                        message: format!("device enumeration failed: {error}"),
                    }));
                }
                let configured_virtual_outputs = state.config.virtual_outputs.clone();
                for vo in configured_virtual_outputs {
                    if let Err(error) = crate::virtual_output::create_virtual_output(
                        state,
                        dispatcher,
                        Some(vo.name.clone()),
                        vo.width,
                        vo.height,
                        vo.refresh_millihz,
                        vo.scale,
                        vo.position,
                    ) {
                        log::warn!(
                            "failed to create configured virtual output '{}': {error}",
                            vo.name
                        );
                    }
                }
                self.shutdown_if_no_output(state)?;
            }
            UdevAction::Event => {
                for event in self.udev_monitor.iter().collect::<Vec<_>>() {
                    self.handle_event(event, state, dispatcher)?;
                }
            }
            UdevAction::DeviceTaken { fd, inactive, devnum } => {
                let Some(pending) = self.pending.remove(&devnum) else {
                    log::warn!("TakeDevice reply for an unknown device {devnum}");
                    return Ok(());
                };
                match pending {
                    PendingControl::Drm(device) => {
                        self.on_drm_taken(device, fd, inactive, false, devnum, state, dispatcher)?
                    }
                    PendingControl::Input(device) => {
                        self.on_input_taken(device, fd, inactive, devnum, dispatcher)
                    }
                }
            }
            UdevAction::DeviceTakeFailed { devnum } => {
                self.pending.remove(&devnum);
                self.settle_initial_drm(devnum, state)?;
            }
            UdevAction::PollFailed { message } => {
                return Err(ModelFailure::Shutdown(ShutdownReason::Fatal {
                    source: "udev",
                    message: format!("monitor poll failed: {message}"),
                }));
            }
            UdevAction::DrmDeviceLost { drm_id } => {
                log::error!(
                    "DRM backend {:?} reported unrecoverable device loss; removing backend",
                    drm_id
                );
                self.remove_drm_backend(drm_id, state, dispatcher);
                self.fatal_if_no_output(state)?;
            }
            UdevAction::FinalizeBackendRemoval { drm_id } => {
                let _cancelled = crate::async_shm::cancel_drm_device(state, dispatcher, drm_id);
                state.release_closing_snapshots_for_drm(drm_id);
                let _ = state.drm.remove(drm_id);
                crate::wayland_objects::zwp_linux_dmabuf_feedback_v1::refresh_dmabuf_feedback(
                    state, dispatcher,
                );
            }
            UdevAction::FinalizeOutputRemoval { drm_id, drm_crtc_id, retry_plugged } => {
                let Some(drm) = state.drm.try_get_mut(drm_id) else {
                    return Ok(());
                };
                drm.drop_unplugged_output(drm_crtc_id);
                // A monitor plugged in with the same event had to wait for this CRTC.
                if retry_plugged {
                    if let Some(devnum) = drm.devnum() {
                        if self.drm_change_allowed(devnum, state)
                            && !dispatcher.shutdown_requested()
                        {
                            self.add_plugged_outputs(drm_id, devnum, state, dispatcher);
                        }
                    }
                }
            }
            UdevAction::PauseDevice { devnum, kind } => {
                self.resumed_fds.remove(&devnum);
                match kind {
                    DevicePauseKind::Gone => {
                        self.pending.remove(&devnum);
                        self.retained_inputs.remove(&devnum);
                        self.parked.remove(&devnum);
                        self.awaiting_drm_resume.remove(&devnum);
                        self.remove_awaiting_monitor(devnum, state);
                        dispatcher.dispatch(LibinputAction::Quiesce { devnum: devnum as u64 });
                        if let Some(drm_id) = Self::find_drm_id_for_devnum(state, devnum) {
                            self.remove_drm_backend(drm_id, state, dispatcher);
                            self.fatal_if_no_output(state)?;
                        }
                    }
                    DevicePauseKind::Pause | DevicePauseKind::Force => {
                        // Logind drops DRM master before this card's own PauseDevice
                        // is delivered. An earlier input pause has to stop KMS or the
                        // scheduler retries the failed commit and never reads dbus.
                        self.disarm_session_outputs(state, dispatcher);
                        let drm_id = Self::find_drm_id_for_devnum(state, devnum);
                        let parked_drm = self
                            .parked
                            .get(&devnum)
                            .is_some_and(|parked| matches!(parked.kind, ParkedKind::Drm(_)));
                        if let Some(drm_id) = drm_id {
                            log::info!(
                                "pausing primary DRM device {devnum}: stopping KMS submissions; allocator {} stays open",
                                state.drm.get(drm_id).describe_allocator()
                            );
                        } else if parked_drm {
                            log::info!(
                                "pausing parked primary DRM device {devnum}; its allocator is not open"
                            );
                        }
                        self.quiesce_device(devnum, state, dispatcher);
                        if drm_id.is_some() || parked_drm {
                            self.awaiting_drm_resume.insert(devnum);
                        }
                        dispatcher.dispatch(DbusAction::DevicePauseQuiesced { devnum });
                    }
                }
            }
            UdevAction::ResumeDevice { devnum, fd } => {
                if dispatcher.shutdown_requested() {
                    log::info!(
                        "cancelling resume of device {devnum} because shutdown already started"
                    );
                    drop(fd);
                    return Ok(());
                }
                self.resumed_fds.insert(devnum, fd);
                if state.session_active {
                    if self.retained_inputs.contains_key(&devnum) {
                        self.restore_ready_input(devnum, dispatcher);
                    } else {
                        self.restore_ready_drm(devnum, state, dispatcher)?;
                    }
                }
            }
            UdevAction::SessionActive => {
                if state.session_active && !dispatcher.shutdown_requested() {
                    let devnums: Vec<_> = self.retained_inputs.keys().copied().collect();
                    for devnum in devnums {
                        self.restore_ready_input(devnum, dispatcher);
                    }
                    let mut drm_devnums: Vec<_> = self
                        .parked
                        .iter()
                        .filter(|(_, parked)| matches!(parked.kind, ParkedKind::Drm(_)))
                        .map(|(devnum, _)| *devnum)
                        .collect();
                    for (_, drm) in state.drm.iter() {
                        if let Some(devnum) = drm.devnum() {
                            if self.awaiting_drm_resume.contains(&devnum)
                                || self.resumed_fds.contains_key(&devnum)
                            {
                                drm_devnums.push(devnum);
                            }
                        }
                    }
                    drm_devnums.sort_unstable();
                    drm_devnums.dedup();
                    for devnum in drm_devnums {
                        self.restore_ready_drm(devnum, state, dispatcher)?;
                    }
                    self.confirm_ready_outputs(state, dispatcher);
                }
            }
            UdevAction::InputLost { devnum } => {
                self.retained_inputs.remove(&devnum);
                self.resumed_fds.remove(&devnum);
                if self
                    .parked
                    .get(&devnum)
                    .is_some_and(|parked| matches!(parked.kind, ParkedKind::Input))
                {
                    self.parked.remove(&devnum);
                }
            }
            UdevAction::ProbeAwaitingMonitors => {
                let _ = self.probe_awaiting_monitors_at(Instant::now(), state, dispatcher);
            }
            UdevAction::Stop => self.shutdown_backends(state, dispatcher),
        }
        Ok(())
    }
}

/// Returns `true` when at least one `Mains` supply exists under `power_supply_dir`
/// and none of them reports `online == "1"`. Desktops/VMs with no `Mains` return `false`.
pub(crate) fn is_on_battery_at(power_supply_dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(power_supply_dir) else {
        return false;
    };
    let mut saw_mains = false;
    for entry in entries.flatten() {
        let entry_path = entry.path();
        let Ok(supply_type) = std::fs::read_to_string(entry_path.join("type")) else {
            continue;
        };
        if supply_type.trim() != "Mains" {
            continue;
        }
        saw_mains = true;
        if let Ok(online) = std::fs::read_to_string(entry_path.join("online")) {
            if online.trim() == "1" {
                return false;
            }
        }
    }
    saw_mains
}

impl Udev {
    pub fn new() -> Result<Box<Udev>, std::io::Error> {
        let udev_monitor = udev::MonitorBuilder::new()?
            .match_subsystem("input")?
            .match_subsystem("drm")?
            .match_subsystem("power_supply")?
            .listen()?;
        let pending = BTreeMap::default();

        Ok(Box::new(Udev {
            udev_monitor,
            pending,
            initial_drm: BTreeSet::new(),
            retained_inputs: BTreeMap::new(),
            parked: BTreeMap::new(),
            resumed_fds: BTreeMap::new(),
            awaiting_drm_resume: BTreeSet::new(),
            awaiting_monitor: BTreeSet::new(),
            last_input_probe: None,
            poll_op_id: None,
            startup_summary_logged: false,
        }))
    }

    fn insert_awaiting_monitor(&mut self, devnum: libc::dev_t, state: &mut State) {
        self.awaiting_monitor.insert(devnum);
        state.has_awaiting_drm_monitor = true;
    }

    fn remove_awaiting_monitor(&mut self, devnum: libc::dev_t, state: &mut State) {
        self.awaiting_monitor.remove(&devnum);
        if self.awaiting_monitor.is_empty() {
            self.last_input_probe = None;
            state.has_awaiting_drm_monitor = false;
        }
    }

    fn probe_awaiting_monitors_at(
        &mut self,
        now: Instant,
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) -> Vec<libc::dev_t> {
        if self.awaiting_monitor.is_empty() {
            self.last_input_probe = None;
            state.has_awaiting_drm_monitor = false;
            return Vec::new();
        }
        if !state.session_active || dispatcher.shutdown_requested() {
            return Vec::new();
        }
        if self
            .last_input_probe
            .is_some_and(|last| now.saturating_duration_since(last) < INPUT_MONITOR_PROBE_COOLDOWN)
        {
            return Vec::new();
        }
        let devnums: Vec<libc::dev_t> = self
            .awaiting_monitor
            .iter()
            .copied()
            .filter(|&devnum| self.drm_change_allowed(devnum, state))
            .collect();
        if devnums.is_empty() {
            return Vec::new();
        }
        self.last_input_probe = Some(now);
        for &devnum in &devnums {
            log::info!("probing awaiting DRM device {devnum} after user input");
            self.handle_drm_change_for_devnum(devnum, state, dispatcher);
        }
        if self.awaiting_monitor.is_empty() {
            self.last_input_probe = None;
            state.has_awaiting_drm_monitor = false;
        }
        devnums
    }

    fn dispatch_poll(&mut self, dispatcher: &mut Dispatcher) {
        let poll_op_id = RingId::fresh();
        self.poll_op_id = Some(poll_op_id);
        dispatcher.dispatch(IoUringAction::Poll {
            id: Some(poll_op_id),
            fd: self.udev_monitor.as_raw_fd(),
            dispatch_to: Redispatcher::to::<Self>(|result: std::io::Result<PollCompleted>| {
                match result {
                    Ok(PollCompleted {}) => UdevAction::Event,
                    Err(error) => UdevAction::PollFailed { message: error.to_string() },
                }
            }),
        });
    }

    fn enumerate(&mut self, dispatcher: &mut Dispatcher) -> std::io::Result<()> {
        let mut enumerator = udev::Enumerator::new()?;
        enumerator.match_subsystem("input")?;
        enumerator.match_subsystem("drm")?;
        for device in enumerator.scan_devices()? {
            self.handle_new_device(device, dispatcher);
        }
        self.initial_drm = self
            .pending
            .iter()
            .filter_map(|(devnum, pending)| {
                matches!(pending, PendingControl::Drm(_)).then_some(*devnum)
            })
            .collect();
        Ok(())
    }

    fn handle_event(
        &mut self,
        event: udev::Event,
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) -> std::result::Result<(), ModelFailure> {
        use udev::EventType::*;

        if event.device().subsystem() == Some(std::ffi::OsStr::new("power_supply")) {
            let on_battery = is_on_battery_at(Path::new("/sys/class/power_supply"));
            if state.on_battery != on_battery {
                state.on_battery = on_battery;
                for (output_id, output) in state.outputs.iter() {
                    if matches!(output.backend, crate::state::OutputBackend::Drm { .. }) {
                        dispatcher.dispatch_to(
                            crate::scheduler::output_scheduler_id(output_id),
                            crate::scheduler::OutputSchedulerAction::DrrPolicyChanged,
                        );
                    }
                }
            }
            return Ok(());
        }

        match event.event_type() {
            Add => self.handle_new_device(event.device(), dispatcher),
            Change => self.handle_change_device(event.device(), state, dispatcher),
            Remove => return self.handle_remove_device(event.device(), state, dispatcher),
            Bind | Unbind | Unknown => log::trace!("Ignored event {:?}", event.action()),
        }
        Ok(())
    }

    fn find_drm_id_for_devnum(state: &State, devnum: libc::dev_t) -> Option<DrmId> {
        state
            .drm
            .iter()
            .find_map(|(drm_id, drm)| (drm.devnum() == Some(devnum)).then_some(drm_id))
    }

    fn handle_change_device(
        &mut self,
        device: udev::Device,
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) {
        let Some(devnum) = device.devnum() else {
            return;
        };
        self.handle_drm_change_for_devnum(devnum, state, dispatcher);
    }

    /// A DRM change while the session is paused, or before the resume modeset, must
    /// not touch KMS or republish output state.
    fn drm_change_allowed(&self, devnum: libc::dev_t, state: &State) -> bool {
        state.session_active
            && !self.awaiting_drm_resume.contains(&devnum)
            && !self.parked.contains_key(&devnum)
    }

    /// Connector hotplug: outputs whose monitor left are removed, connected connectors
    /// without an output get one, and the outputs that stay refresh their EDID and
    /// modes. An accepted change notifies clients only for outputs whose published
    /// state actually moved.
    fn handle_drm_change_for_devnum(
        &mut self,
        devnum: libc::dev_t,
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) {
        if !self.drm_change_allowed(devnum, state) {
            return;
        }
        let Some(drm_id) = Self::find_drm_id_for_devnum(state, devnum) else {
            log::trace!("Ignored change event for unmanaged DRM device {devnum}");
            return;
        };
        let retrain_crtcs = self.remove_unplugged_outputs(drm_id, devnum, true, state, dispatcher);
        sync_drm_lease_hotplug(state, drm_id, dispatcher);
        self.add_plugged_outputs(drm_id, devnum, state, dispatcher);
        Self::sync_and_notify_output_nodes(state, drm_id, dispatcher);
        for crtc_id in retrain_crtcs {
            if let Some(output_id) = state.output_id_for_drm_crtc(drm_id, crtc_id) {
                state.force_output_redraw(output_id);
                crate::drm::request_output_frame(
                    state,
                    output_id,
                    crate::scheduler::RequestFrameReason::ModeChange,
                    dispatcher,
                );
            }
        }
        sync_color_control_globals(state, dispatcher);
    }

    fn sync_and_notify_output_nodes(state: &mut State, drm_id: DrmId, dispatcher: &mut Dispatcher) {
        let changed_outputs = sync_output_nodes_for_backend(state, drm_id);
        crate::drm::request_output_color_redraws(state, dispatcher);
        for output_id in changed_outputs {
            dispatcher.dispatch_to(
                crate::scheduler::output_scheduler_id(output_id),
                crate::scheduler::OutputSchedulerAction::ModeUpdated,
            );
            dispatcher.dispatch(ClientManagerAction::OutputStateChanged { output_id });
        }
    }

    fn teardown_unplugged_crtc(
        &mut self,
        drm_id: DrmId,
        devnum: libc::dev_t,
        drm_crtc_id: u32,
        retry_plugged: bool,
        reason: &str,
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) {
        let output_id = state.output_id_for_drm_crtc(drm_id, drm_crtc_id);
        log::info!("DRM device {devnum}: CRTC {drm_crtc_id}: {reason}");
        if let Some(output_id) = output_id {
            crate::drm::quiesce_output(state, dispatcher, drm_id, output_id);
        }
        if let Some(drm) = state.drm.try_get_mut(drm_id) {
            drm.disable_unplugged_output(drm_crtc_id);
        }
        if let Some(output_id) = output_id {
            self.unplug_output_node(output_id, devnum, state, dispatcher);
        } else if state
            .output_ids_for_backend(BackendOutputRef::new(drm_id))
            .is_empty()
        {
            self.insert_awaiting_monitor(devnum, state);
        }
        dispatcher.dispatch(UdevAction::FinalizeOutputRemoval {
            drm_id,
            drm_crtc_id,
            retry_plugged,
        });
    }

    /// Probe the connectors again and tear down every output whose monitor is gone,
    /// the way a removed device's outputs are. Its CRTC is switched off now and
    /// released by `FinalizeOutputRemoval`, once the output's models have stopped.
    /// Returns any surviving powered CRTC IDs that reported `link-status=BAD` and were
    /// armed for a modeset retrain.
    fn remove_unplugged_outputs(
        &mut self,
        drm_id: DrmId,
        devnum: libc::dev_t,
        arm_retrains: bool,
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) -> Vec<u32> {
        let outcome = match state.drm.get_mut(drm_id).reprobe_connectors(arm_retrains) {
            Ok(outcome) => outcome,
            Err(error) => {
                log::warn!("DRM device {devnum}: connector probe failed: {error}");
                return Vec::new();
            }
        };
        for output_id in state.output_ids_for_backend(BackendOutputRef::new(drm_id)) {
            if let Some(output) = state.outputs.try_get_mut(output_id) {
                output.drr_refresh_millihz = None;
            }
        }
        if outcome.unplugged_crtcs.is_empty() {
            return outcome.retrain_crtcs;
        }
        for drm_crtc_id in outcome.unplugged_crtcs {
            self.teardown_unplugged_crtc(
                drm_id,
                devnum,
                drm_crtc_id,
                true,
                "monitor was unplugged",
                state,
                dispatcher,
            );
        }
        self.publish_outputs_unplugged(state, dispatcher);
        outcome.retrain_crtcs
    }

    /// State side of one unplugged output. Unlike a removed device, a backend left
    /// without an output stays and keeps the session up until a monitor returns.
    fn unplug_output_node(
        &mut self,
        output_id: OutputId,
        devnum: libc::dev_t,
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) {
        let backend = state
            .outputs
            .try_get(output_id)
            .and_then(|output| output.backend_ref());
        self.remove_output_node(output_id, state, dispatcher);
        if backend.is_some_and(|backend| state.output_ids_for_backend(backend).is_empty()) {
            log::info!("DRM device {devnum} has no monitor left; waiting for one");
            self.insert_awaiting_monitor(devnum, state);
        }
    }

    /// Windows and workspaces moved to the outputs that remain: relayout, clamp the
    /// pointers, republish the heads and paint.
    fn publish_outputs_unplugged(&self, state: &mut State, dispatcher: &mut Dispatcher) {
        publish_outputs_unplugged(state, dispatcher);
    }

    /// Create an output for every connected connector of the backend that has none,
    /// through the same steps startup uses.
    fn add_plugged_outputs(
        &mut self,
        drm_id: DrmId,
        devnum: libc::dev_t,
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) {
        let drm_output_ids = state
            .drm
            .get_mut(drm_id)
            .add_connected_outputs(|name| state.config.output_color(name));
        if drm_output_ids.is_empty() {
            return;
        }
        self.remove_awaiting_monitor(devnum, state);
        let output_ids = self.add_output_nodes(drm_id, drm_output_ids, state, dispatcher, None);
        sync_color_control_globals(state, dispatcher);
        crate::wayland_objects::zwp_linux_dmabuf_feedback_v1::refresh_dmabuf_feedback(
            state, dispatcher,
        );
        crate::wayland_objects::zwp_linux_dmabuf_feedback_v1::reorder_surface_feedback(
            state, dispatcher,
        );
        crate::output_management::publish_output_changes(state, dispatcher, &output_ids);
    }

    /// Publish the backend's new DRM outputs: state output, automatic placement,
    /// `wl_output` global, scheduler and output model, then a first frame.
    fn add_output_nodes(
        &self,
        drm_id: DrmId,
        drm_output_ids: Vec<u32>,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        startup_hold_until: Option<Instant>,
    ) -> Vec<OutputId> {
        let mut output_ids = Vec::with_capacity(drm_output_ids.len());
        for drm_output_id in drm_output_ids {
            let output = Output::new(
                BackendOutputRef::new(drm_id),
                drm_output_id,
                state.drm.get(drm_id),
                &state.color_manager,
            );
            let output_id = state.insert_output(output);
            self.place_output_automatically(output_id, state);
            publish_output_global(state, dispatcher, output_id);
            let output_scheduler = state
                .drm
                .get(drm_id)
                .make_output_scheduler(output_id, startup_hold_until);
            let drm_model = state.drm.get(drm_id).make_output_model(drm_id, output_id);
            dispatcher
                .start_model(crate::scheduler::output_scheduler_id(output_id), output_scheduler);
            dispatcher.start_model(output_id, drm_model);
            output_ids.push(output_id);
        }
        sync_output_nodes_for_backend(state, drm_id);
        crate::seat::center_unpositioned_pointers(state, &output_ids);
        dispatcher.dispatch(ClientManagerAction::OutputHeadsChanged);
        // Both output models are queued to start, and the layout now has the
        // refreshed mode. The first frame is a full clear; nothing else asks
        // for one until input arrives.
        for output_id in &output_ids {
            crate::drm::request_output_frame(
                state,
                *output_id,
                crate::scheduler::RequestFrameReason::ModeChange,
                dispatcher,
            );
        }
        output_ids
    }

    fn handle_remove_device(
        &mut self,
        device: udev::Device,
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) -> std::result::Result<(), ModelFailure> {
        let Some(devnum) = device.devnum() else {
            return Ok(());
        };
        let Some(drm_id) = Self::find_drm_id_for_devnum(state, devnum) else {
            log::trace!("Ignored remove event for unmanaged DRM device {:?}", device.devnode());
            return Ok(());
        };
        self.remove_drm_backend(drm_id, state, dispatcher);
        self.fatal_if_no_output(state)
    }

    fn shutdown_backends(&mut self, state: &mut State, dispatcher: &mut Dispatcher) {
        if let Some(poll_op_id) = self.poll_op_id.take() {
            dispatcher.dispatch(IoUringAction::PollRemove { target: poll_op_id });
        }
        let drm_ids: Vec<_> = state.drm.iter().map(|(drm_id, _)| drm_id).collect();
        for drm_id in drm_ids {
            self.remove_drm_backend(drm_id, state, dispatcher);
        }
    }

    /// Disable the backend, then follow the hot-remove order: stop schedulers,
    /// discard presentation feedback, remove globals, stop output and reader
    /// models, release the logind device, and drop the backend.
    fn remove_drm_backend(
        &mut self,
        drm_id: DrmId,
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) {
        let backend = BackendOutputRef::new(drm_id);
        let has_outputs = !state.output_ids_for_backend(backend).is_empty();
        if state.drm.try_get(drm_id).is_none() && !has_outputs {
            return;
        }
        let devnum = state.drm.try_get(drm_id).and_then(|drm| drm.devnum());
        if let Some(devnum) = devnum {
            self.remove_awaiting_monitor(devnum, state);
        }
        if let Some(drm) = state.drm.try_get_mut(drm_id) {
            drm.disable_outputs();
        }

        for output_id in state.output_ids_for_backend(backend) {
            self.remove_output_node(output_id, state, dispatcher);
        }
        let _ =
            crate::output_management::restore_disabled_output_if_none_enabled(state, dispatcher);
        state.release_closing_snapshots_for_drm(drm_id);

        if let Some(global_name) = state.backend_syncobj_globals.remove(&drm_id) {
            let _ = state.remove_global(global_name);
            dispatcher.dispatch(ClientManagerAction::RegistryGlobalRemoved {
                name: global_name.as_u32(),
            });
        }
        let (available_connectors, revoked_ids) = if let Some(drm) = state.drm.try_get_mut(drm_id) {
            let available: Vec<ConnectorId> = drm
                .available_lease_connectors()
                .into_iter()
                .map(|c| c.connector_id)
                .collect();
            let revoked = drm.revoke_all_leases();
            (available, Some(revoked))
        } else {
            (Vec::new(), None)
        };
        match revoked_ids {
            Some(ids) => finish_leases_by_ids(state, drm_id, &ids, dispatcher),
            None => finish_all_leases_for_drm(state, drm_id, dispatcher),
        }
        withdraw_all_lease_connectors_for_drm(state, drm_id, &available_connectors, dispatcher);
        if let Some(global_name) = state.backend_drm_lease_globals.remove(&drm_id) {
            let _ = state.remove_global(global_name);
            dispatcher.dispatch(ClientManagerAction::RegistryGlobalRemoved {
                name: global_name.as_u32(),
            });
        }
        sync_color_control_globals(state, dispatcher);

        dispatcher.dispatch(ClientManagerAction::DiscardSurfacePresentationFeedbacksForBackend {
            drm_id,
        });
        if state.drm.try_get(drm_id).is_some() {
            discard_backend_presentation_feedbacks(state, drm_id, dispatcher);
        }
        dispatcher.stop_model(drm_id);
        if let Some(devnum) = devnum {
            log::info!(
                "releasing logind primary device {devnum}; the render-node allocator closes with the backend"
            );
            dispatcher.dispatch(DbusAction::ReleaseDevice { devnum });
        }
        dispatcher.dispatch(UdevAction::FinalizeBackendRemoval { drm_id });
    }

    fn handle_new_device(&mut self, device: udev::Device, dispatcher: &mut Dispatcher) {
        let Some(subsystem) = device.subsystem() else {
            return;
        };

        match subsystem.as_bytes() {
            b"input" => self.handle_new_input(device, dispatcher),
            b"drm" => self.handle_new_drm(device, dispatcher),
            _ => {}
        }
    }

    fn handle_new_input(&mut self, device: udev::Device, dispatcher: &mut Dispatcher) {
        if !device.is_initialized() {
            return;
        }
        let Some(devnum) = device.devnum() else {
            return;
        };
        dispatcher.dispatch(DbusAction::TakeDevice { devnum });
        self.pending.insert(devnum, PendingControl::Input(device));
    }

    fn handle_new_drm(&mut self, device: udev::Device, dispatcher: &mut Dispatcher) {
        if !device.is_initialized() {
            return;
        }
        let Some(devnum) = device.devnum() else {
            return;
        };

        let Some(sysname) = device.sysname().to_str() else {
            log::debug!("ignoring DRM device {devnum}: sysname is not UTF-8");
            return;
        };
        if !crate::drm::node::logind_takes_drm_node(sysname) {
            log::debug!(
                "ignoring DRM node {sysname} ({devnum}); logind TakeDevice is limited to cardN"
            );
            return;
        }
        log::info!("requesting logind TakeDevice for primary DRM node {sysname} ({devnum})");
        dispatcher.dispatch(DbusAction::TakeDevice { devnum });
        self.pending.insert(devnum, PendingControl::Drm(device));
    }

    fn on_input_taken(
        &mut self,
        device: udev::Device,
        fd: OwnedFd,
        inactive: bool,
        devnum: libc::dev_t,
        dispatcher: &mut Dispatcher,
    ) {
        let Some(devnode) = device.devnode().and_then(|devnode| devnode.to_str()) else {
            log::warn!("input device {devnum} has no devnode");
            self.parked
                .insert(devnum, ParkedSessionDevice { kind: ParkedKind::Input, fd: Some(fd) });
            return;
        };
        let devnode = devnode.to_string();
        self.retained_inputs.insert(devnum, devnode.clone());
        if inactive {
            log::info!("parking inactive input device {devnode}");
            self.parked
                .insert(devnum, ParkedSessionDevice { kind: ParkedKind::Input, fd: Some(fd) });
            return;
        }
        set_non_blocking(&fd);
        dispatcher.dispatch(LibinputAction::OpenInput { devnode, fd, devnum: devnum as u64 });
    }

    /// Stop using one device before logind is told the pause is complete.
    /// Stop every output clock. The card's own pause still quiesces that device.
    fn disarm_session_outputs(&self, state: &State, dispatcher: &mut Dispatcher) {
        for (output_id, _) in state.outputs.iter() {
            dispatcher.dispatch_to(
                crate::scheduler::output_scheduler_id(output_id),
                crate::scheduler::OutputSchedulerAction::Disarm,
            );
        }
    }

    fn quiesce_device(
        &mut self,
        devnum: libc::dev_t,
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) {
        if let Some(parked) = self.parked.get_mut(&devnum) {
            parked.fd.take();
        }
        if self.retained_inputs.contains_key(&devnum) {
            dispatcher.dispatch(LibinputAction::Quiesce { devnum: devnum as u64 });
        }
        if let Some(drm_id) = Self::find_drm_id_for_devnum(state, devnum) {
            quiesce_backend(state, dispatcher, drm_id);
            for output_id in state.output_ids_for_backend(BackendOutputRef::new(drm_id)) {
                dispatcher.dispatch_to(
                    crate::scheduler::output_scheduler_id(output_id),
                    crate::scheduler::OutputSchedulerAction::Disarm,
                );
            }
        }
        seat::quiesce_for_session_pause(state, dispatcher);
    }

    /// Open one retained input device with its newest session fd.
    fn restore_ready_input(&mut self, devnum: libc::dev_t, dispatcher: &mut Dispatcher) {
        let Some(devnode) = self.retained_inputs.get(&devnum).cloned() else {
            return;
        };
        let Some(fd) = self.take_input_fd(devnum) else {
            return;
        };
        set_non_blocking(&fd);
        dispatcher.dispatch(LibinputAction::Quiesce { devnum: devnum as u64 });
        dispatcher.dispatch(LibinputAction::OpenInput { devnode, fd, devnum: devnum as u64 });
    }

    /// ResumeDevice replaces a parked TakeDevice fd. The returned fd is consumed once.
    fn take_input_fd(&mut self, devnum: libc::dev_t) -> Option<OwnedFd> {
        let resumed = self.resumed_fds.remove(&devnum);
        let parked = self.parked.get_mut(&devnum).and_then(|parked| {
            matches!(parked.kind, ParkedKind::Input)
                .then(|| parked.fd.take())
                .flatten()
        });
        match (resumed, parked) {
            (Some(resumed), parked) => {
                drop(parked);
                Some(resumed)
            }
            (None, parked) => parked,
        }
    }

    /// Modeset a live DRM backend, or open a parked one, once a resume fd is available.
    fn restore_ready_drm(
        &mut self,
        devnum: libc::dev_t,
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) -> std::result::Result<(), ModelFailure> {
        if let Some(drm_id) = Self::find_drm_id_for_devnum(state, devnum) {
            let Some(fd) = self.resumed_fds.remove(&devnum) else {
                self.awaiting_drm_resume.insert(devnum);
                return Ok(());
            };
            self.awaiting_drm_resume.remove(&devnum);
            // Logind restores master on its copy of this file description before
            // ResumeDevice. Closing the duplicate leaves the original primary fd,
            // its framebuffer ids, and the allocator in place.
            let allocator = state.drm.get(drm_id).describe_allocator();
            drop(fd);
            log::info!(
                "resumed primary DRM device {devnum}: kept the primary fd; allocator {allocator} remains open"
            );
            // A monitor unplugged while the session was away is a hotplug, not a
            // failed restore.
            let _ = self.remove_unplugged_outputs(drm_id, devnum, false, state, dispatcher);
            sync_drm_lease_hotplug(state, drm_id, dispatcher);
            let failed = resume_drm_backend(state, dispatcher, drm_id);
            if !failed.is_empty() {
                for crtc_id in failed {
                    self.teardown_unplugged_crtc(
                        drm_id,
                        devnum,
                        crtc_id,
                        false,
                        "restore failed; parking for hotplug",
                        state,
                        dispatcher,
                    );
                }
                self.publish_outputs_unplugged(state, dispatcher);
            }
            crate::wayland_objects::zwp_linux_dmabuf_feedback_v1::refresh_dmabuf_feedback(
                state, dispatcher,
            );
            if !state
                .output_ids_for_backend(BackendOutputRef::new(drm_id))
                .is_empty()
            {
                Self::sync_and_notify_output_nodes(state, drm_id, dispatcher);
                sync_color_control_globals(state, dispatcher);
            }
            if state
                .output_ids_for_backend(BackendOutputRef::new(drm_id))
                .is_empty()
                && !self.awaiting_monitor.contains(&devnum)
            {
                self.remove_drm_backend(drm_id, state, dispatcher);
            } else {
                // And one plugged in meanwhile gets its output.
                self.add_plugged_outputs(drm_id, devnum, state, dispatcher);
            }
            self.confirm_ready_outputs(state, dispatcher);
            return self.finish_drm_restore(state);
        }

        let parked_drm = self
            .parked
            .get(&devnum)
            .is_some_and(|parked| matches!(parked.kind, ParkedKind::Drm(_)));
        if !parked_drm {
            return Ok(());
        }
        let Some(fd) = self.take_drm_fd(devnum) else {
            self.awaiting_drm_resume.insert(devnum);
            return Ok(());
        };
        let Some(parked) = self.parked.remove(&devnum) else {
            return Ok(());
        };
        let ParkedKind::Drm(device) = parked.kind else {
            return Ok(());
        };
        self.awaiting_drm_resume.remove(&devnum);
        self.on_drm_taken(device, fd, false, true, devnum, state, dispatcher)?;
        self.confirm_ready_outputs(state, dispatcher);
        self.finish_drm_restore(state)
    }

    /// Let schedulers paint outputs whose DRM device is no longer waiting for a resume fd.
    fn confirm_ready_outputs(&self, state: &State, dispatcher: &mut Dispatcher) {
        for (output_id, output) in state.outputs.iter() {
            if !output.enabled {
                continue;
            }
            let waiting = output
                .drm_id()
                .and_then(|drm_id| state.drm.try_get(drm_id))
                .and_then(|drm| drm.devnum())
                .is_some_and(|devnum| self.awaiting_drm_resume.contains(&devnum));
            if waiting {
                continue;
            }
            dispatcher.dispatch_to(
                crate::scheduler::output_scheduler_id(output_id),
                crate::scheduler::OutputSchedulerAction::Restored,
            );
        }
    }

    fn take_drm_fd(&mut self, devnum: libc::dev_t) -> Option<OwnedFd> {
        let resumed = self.resumed_fds.remove(&devnum);
        let parked = self.parked.get_mut(&devnum).and_then(|parked| {
            matches!(parked.kind, ParkedKind::Drm(_))
                .then(|| parked.fd.take())
                .flatten()
        });
        match (resumed, parked) {
            (Some(resumed), parked) => {
                drop(parked);
                Some(resumed)
            }
            (None, parked) => parked,
        }
    }

    fn finish_drm_restore(&self, state: &State) -> std::result::Result<(), ModelFailure> {
        if self.drm_restore_pending() {
            Ok(())
        } else {
            self.fatal_if_no_output(state)
        }
    }

    fn drm_restore_pending(&self) -> bool {
        !self.initial_drm.is_empty()
            || !self.awaiting_drm_resume.is_empty()
            || !self.awaiting_monitor.is_empty()
            || self
                .parked
                .values()
                .any(|parked| matches!(parked.kind, ParkedKind::Drm(_)))
    }

    /// Known limitation: a DRM device re-taken here builds new `Output` values, so a
    /// client-disabled output on it comes back enabled (its `management.disabled` is
    /// lost). Clients see it reappear and may disable it again.
    fn on_drm_taken(
        &mut self,
        device: udev::Device,
        fd: OwnedFd,
        inactive: bool,
        from_resume: bool,
        devnum: libc::dev_t,
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) -> std::result::Result<(), ModelFailure> {
        if inactive {
            log::info!("parking inactive DRM device {devnum}");
            self.parked.insert(
                devnum,
                ParkedSessionDevice { kind: ParkedKind::Drm(device), fd: Some(fd) },
            );
            return Ok(());
        }

        log::debug!("DRM device taken: {:?}", device.devnode());

        let renderer = state.config.general.renderer;
        let drm =
            match Drm::create_drm(fd, device, renderer, |name| state.config.output_color(name)) {
                Ok(drm) => drm,
                Err(crate::drm::DrmCreateError::RenderOnly { devnode, driver }) => {
                    log::info!("skipping render-only DRM device {devnode} ({driver}): no KMS");
                    if !state
                        .skipped_drm_devices
                        .iter()
                        .any(|skipped| skipped.devnode == devnode)
                    {
                        state.skipped_drm_devices.push(tema_ipc::SkippedDrmDevice {
                            devnode,
                            driver,
                            reason: "render-only, no KMS".to_string(),
                        });
                    }
                    dispatcher.dispatch(DbusAction::ReleaseDevice { devnum });
                    return self.settle_initial_drm(devnum, state);
                }
                Err(crate::drm::DrmCreateError::Failed(error)) => {
                    if from_resume {
                        crate::runner::isolate_session_fault(
                            crate::runner::SessionFault::UnusableResumeFd,
                            format!("DRM device {devnum} failed: {error}"),
                        );
                    } else {
                        log::error!("DRM device {devnum} failed: {error}");
                    }
                    dispatcher.dispatch(DbusAction::ReleaseDevice { devnum });
                    return self.settle_initial_drm(devnum, state);
                }
            };
        let drm_id = state.drm.insert(drm);
        let drm_output_ids = state
            .drm
            .get(drm_id)
            .outputs
            .keys()
            .copied()
            .collect::<Vec<_>>();
        let fd = state.drm.get(drm_id).fd();
        dispatcher.start_model(drm_id, DrmReader::new(drm_id, fd));
        self.record_drm_startup_outputs(devnum, !drm_output_ids.is_empty(), state);
        if drm_output_ids.is_empty() {
            log::info!("DRM device {devnum} started with no connected monitor; waiting for one");
        } else {
            let startup_hold_until = (!from_resume && self.initial_drm.contains(&devnum))
                .then(|| Instant::now() + crate::scheduler::STARTUP_BACKGROUND_HOLD);
            self.add_output_nodes(drm_id, drm_output_ids, state, dispatcher, startup_hold_until);
        }
        let _ = state.take_output_color_redraws();
        if state.drm.get(drm_id).supports_linux_drm_syncobj() {
            let global = WpLinuxDrmSyncobjManagerV1Global::new(drm_id);
            let (interface, version) = global.interface();
            let name = state.insert_global(global);
            state.backend_syncobj_globals.insert(drm_id, name);
            dispatcher.dispatch(ClientManagerAction::RegistryGlobalAdded {
                name: name.as_u32(),
                interface: interface.to_string(),
                version,
            });
        }
        let _ = state.drm.get_mut(drm_id).sync_lease_connectors();
        {
            let global = WpDrmLeaseDeviceV1Global::new(drm_id);
            let (interface, version) = global.interface();
            let name = state.insert_global(global);
            state.backend_drm_lease_globals.insert(drm_id, name);
            dispatcher.dispatch(ClientManagerAction::RegistryGlobalAdded {
                name: name.as_u32(),
                interface: interface.to_string(),
                version,
            });
        }
        sync_color_control_globals(state, dispatcher);
        crate::wayland_objects::zwp_linux_dmabuf_feedback_v1::refresh_dmabuf_feedback(
            state, dispatcher,
        );
        crate::wayland_objects::zwp_linux_dmabuf_feedback_v1::reorder_surface_feedback(
            state, dispatcher,
        );
        self.settle_initial_drm(devnum, state)
    }

    /// One failed connector is skipped. The session ends only when every
    /// initial DRM device has settled and none of them produced an output.
    fn bringup_decision(ready_outputs: usize, pending_devices: usize) -> Bringup {
        if ready_outputs > 0 {
            Bringup::Continue
        } else if pending_devices > 0 {
            Bringup::WaitForDevice
        } else {
            Bringup::FatalNoOutput
        }
    }

    fn shutdown_if_no_output(&self, state: &State) -> std::result::Result<(), ModelFailure> {
        Self::fatal_when(Self::bringup_decision(usable_output_count(state), self.initial_drm.len()))
    }

    fn record_drm_startup_outputs(
        &mut self,
        devnum: libc::dev_t,
        has_outputs: bool,
        state: &mut State,
    ) {
        if has_outputs {
            self.remove_awaiting_monitor(devnum, state);
        } else {
            self.insert_awaiting_monitor(devnum, state);
        }
    }

    fn settle_initial_drm(
        &mut self,
        devnum: libc::dev_t,
        state: &State,
    ) -> std::result::Result<(), ModelFailure> {
        if !self.initial_drm.remove(&devnum) {
            return Ok(());
        }
        self.fatal_if_no_output(state)?;
        if self.initial_drm.is_empty() && !self.startup_summary_logged {
            self.startup_summary_logged = true;
            log::info!(
                "Tema startup summary:\n{}",
                tema_ipc::format_system_info(&crate::drm::build_system_info(state)).trim_end()
            );
        }
        Ok(())
    }

    fn fatal_if_no_output(&self, state: &State) -> std::result::Result<(), ModelFailure> {
        let pending = usize::from(self.drm_restore_pending());
        Self::fatal_when(Self::bringup_decision(usable_output_count(state), pending))
    }

    fn fatal_when(decision: Bringup) -> std::result::Result<(), ModelFailure> {
        match decision {
            Bringup::FatalNoOutput => Err(ModelFailure::Shutdown(session_shutdown(
                SessionFault::NoUsableOutput,
                "no usable output",
            ))),
            Bringup::Continue | Bringup::WaitForDevice => Ok(()),
        }
    }

    fn remove_output_node(
        &self,
        output_id: OutputId,
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) {
        remove_output_node(output_id, state, dispatcher);
    }

    fn place_output_automatically(&self, output_id: OutputId, state: &mut State) {
        place_output_automatically(output_id, state);
    }
}

/// Windows and workspaces moved to the outputs that remain: relayout, clamp the
/// pointers, republish the heads and paint.
pub(crate) fn publish_outputs_unplugged(state: &mut State, dispatcher: &mut Dispatcher) {
    let _ = crate::output_management::restore_disabled_output_if_none_enabled(state, dispatcher);
    crate::output_management::publish_layout_after_disable(state, dispatcher);
    dispatcher.dispatch(ClientManagerAction::OutputHeadsChanged);
    sync_color_control_globals(state, dispatcher);
    let remaining: Vec<OutputId> = state
        .outputs
        .iter()
        .filter(|(_, output)| output.enabled)
        .map(|(output_id, _)| output_id)
        .collect();
    for output_id in remaining {
        crate::drm::request_output(state, output_id, dispatcher);
    }
}

pub(crate) fn remove_output_node(
    output_id: OutputId,
    state: &mut State,
    dispatcher: &mut Dispatcher,
) {
    dispatcher.stop_model(crate::scheduler::output_scheduler_id(output_id));
    match state
        .outputs
        .try_get(output_id)
        .map(|output| output.backend)
    {
        Some(crate::state::OutputBackend::Virtual { .. }) => {
            dispatcher.stop_model(crate::virtual_output::virtual_output_model_id(output_id));
        }
        Some(crate::state::OutputBackend::Drm { .. }) | None => {
            dispatcher.stop_model(output_id);
        }
    }
    if let Some(control) = state.gamma_control_owner(output_id) {
        dispatcher.dispatch(ClientManagerAction::InvalidateGammaControl { control });
    }
    dispatcher.dispatch(ClientManagerAction::OutputRemoved { output_id });
    let global_name = state
        .outputs
        .try_get(output_id)
        .and_then(|output| output.global_name);
    if let Some(global_name) = global_name {
        let _ = state.remove_global(global_name);
        dispatcher
            .dispatch(ClientManagerAction::RegistryGlobalRemoved { name: global_name.as_u32() });
    }
    let _ = state.remove_output(output_id, dispatcher);
}

pub(crate) fn place_output_automatically(output_id: OutputId, state: &mut State) {
    let next_x = state
        .outputs
        .iter()
        .filter(|(other_output_id, _)| *other_output_id != output_id)
        .filter(|(_, output)| output.enabled)
        .filter_map(|(_, output)| output.logical_bounds().map(|bounds| bounds.x2()))
        .max()
        .unwrap_or(0);
    let Some(output) = state.outputs.try_get_mut(output_id) else {
        return;
    };
    let (dx, dy) = (next_x - output.x, -output.y);
    output.x = next_x;
    output.y = 0;
    // Workspaces that returned to this output were placed against its old origin.
    if dx == 0 && dy == 0 {
        return;
    }
    let workspaces = state
        .workspace_group_for_output(output_id)
        .and_then(|group_id| state.workspace_groups.try_get(group_id))
        .map(|group| group.workspaces.clone())
        .unwrap_or_default();
    for workspace_id in workspaces {
        state.translate_workspace_floating_windows(workspace_id, dx, dy);
    }
}

fn set_non_blocking(fd: &impl AsFd) {
    let flags = fcntl::fcntl(fd, F_GETFL).unwrap();
    let flags = OFlag::from_bits_retain(flags);

    if !flags.contains(OFlag::O_NONBLOCK) {
        fcntl::fcntl(fd, FcntlArg::F_SETFL(OFlag::O_NONBLOCK | flags)).unwrap();
    }
}

fn sync_color_control_global(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    should_exist: bool,
    interface_name: &'static str,
    make_global: fn() -> Box<dyn Global>,
) {
    match (should_exist, state.globals.name_for_interface(interface_name)) {
        (true, None) => {
            let global = make_global();
            let (interface, version) = global.interface();
            let name = state.insert_global(global);
            dispatcher.dispatch(ClientManagerAction::RegistryGlobalAdded {
                name: name.as_u32(),
                interface: interface.to_string(),
                version,
            });
        }
        (false, Some(name)) => {
            let _ = state.remove_global(name);
            dispatcher.dispatch(ClientManagerAction::RegistryGlobalRemoved { name: name.as_u32() });
        }
        _ => {}
    }
}

fn collect_lease_hotplug_updates(
    mut diff: ConnectorDiff,
    mut revoke_connector: impl FnMut(ConnectorId) -> (Vec<u64>, Vec<LeaseableConnector>),
) -> (Vec<u64>, ConnectorDiff) {
    let mut all_revoked_ids = Vec::new();
    for &connector_id in &diff.removed {
        let (revoked_ids, surviving) = revoke_connector(connector_id);
        all_revoked_ids.extend(revoked_ids);
        for connector in surviving {
            if !diff
                .added
                .iter()
                .any(|existing| existing.connector_id == connector.connector_id)
            {
                diff.added.push(connector);
            }
        }
    }
    (all_revoked_ids, diff)
}

fn dispatch_lease_hotplug_updates(
    state: &State,
    drm_id: DrmId,
    revoked_ids: &[u64],
    diff: ConnectorDiff,
    dispatcher: &mut Dispatcher,
) {
    if !revoked_ids.is_empty() {
        finish_leases_by_ids(state, drm_id, revoked_ids, dispatcher);
    }
    if !diff.added.is_empty() || !diff.removed.is_empty() {
        broadcast_lease_connector_diff(state, drm_id, diff.added, diff.removed, dispatcher);
    }
}

fn sync_drm_lease_hotplug(state: &mut State, drm_id: DrmId, dispatcher: &mut Dispatcher) {
    let Some(drm) = state.drm.try_get_mut(drm_id) else {
        return;
    };
    let diff = drm.sync_lease_connectors();
    let (revoked_ids, diff) =
        collect_lease_hotplug_updates(diff, |id| drm.revoke_leases_for_connector(id));
    dispatch_lease_hotplug_updates(state, drm_id, &revoked_ids, diff, dispatcher);
}

#[cfg(test)]
impl Udev {
    pub(crate) fn test_retain_input(&mut self, devnum: libc::dev_t, devnode: impl Into<String>) {
        self.retained_inputs.insert(devnum, devnode.into());
    }

    pub(crate) fn test_has_retained_input(&self, devnum: libc::dev_t) -> bool {
        self.retained_inputs.contains_key(&devnum)
    }
}

/// Outputs that can show something. A client-disabled output is kept in `state.outputs`
/// but is not usable, so it does not keep a session without a lit output alive.
fn usable_output_count(state: &State) -> usize {
    state
        .outputs
        .iter()
        .filter(|(_, output)| output.enabled)
        .count()
}

pub(crate) fn publish_output_global(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    output_id: OutputId,
) {
    let global = WlOutputGlobal::new(output_id);
    let (interface, version) = global.interface();
    let global_name = state.insert_global(global);
    if let Some(output) = state.outputs.try_get_mut(output_id) {
        output.global_name = Some(global_name);
    }
    dispatcher.dispatch(ClientManagerAction::RegistryGlobalAdded {
        name: global_name.as_u32(),
        interface: interface.to_string(),
        version,
    });
}

/// Withdraw an output's `wl_output` global; the output stays in `state.outputs`.
pub(crate) fn withdraw_output_global(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    output_id: OutputId,
) {
    let global_name = state
        .outputs
        .try_get_mut(output_id)
        .and_then(|output| output.global_name.take());
    if let Some(global_name) = global_name {
        let _ = state.remove_global(global_name);
        dispatcher
            .dispatch(ClientManagerAction::RegistryGlobalRemoved { name: global_name.as_u32() });
    }
}

pub(crate) fn sync_color_control_globals(state: &mut State, dispatcher: &mut Dispatcher) {
    sync_color_control_global(
        state,
        dispatcher,
        state.any_output_supports_gamma_control(),
        "zwlr_gamma_control_manager_v1",
        ZwlrGammaControlManagerV1Global::new,
    );
    sync_color_control_global(
        state,
        dispatcher,
        state.any_output_supports_ctm_control(),
        "hyprland_ctm_control_manager_v1",
        HyprlandCtmControlManagerV1Global::new,
    );
}

#[cfg(test)]
mod tests {
    use {
        super::{usable_output_count, Bringup, Udev},
        crate::{
            state::{BackendOutputRef, DrmId},
            test_support::{state_for_tests, test_output},
        },
        std::time::Instant,
    };

    #[test]
    fn a_client_disabled_output_does_not_keep_the_session_alive() {
        let mut state = state_for_tests();
        let output_id = state.outputs.insert(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "DP-1",
        ));
        assert_eq!(usable_output_count(&state), 1);
        state.outputs[output_id].enabled = false;
        assert_eq!(usable_output_count(&state), 0);
    }

    #[test]
    fn bringup_keeps_a_session_that_has_one_working_output() {
        assert_eq!(Udev::bringup_decision(1, 0), Bringup::Continue);
        assert_eq!(Udev::bringup_decision(1, 3), Bringup::Continue);
    }

    #[test]
    fn bringup_waits_while_an_initial_device_is_still_pending() {
        assert_eq!(Udev::bringup_decision(0, 2), Bringup::WaitForDevice);
    }

    #[test]
    fn bringup_is_fatal_when_every_initial_device_failed() {
        assert_eq!(Udev::bringup_decision(0, 0), Bringup::FatalNoOutput);
    }

    #[test]
    fn a_monitor_poll_failure_shuts_the_session_down() {
        use crate::{
            runner::{Model, ModelFailure, ShutdownReason},
            test_support::state_for_tests,
        };

        let mut udev = Udev::new().expect("udev monitor");
        let mut state = state_for_tests();
        let mut dispatcher = crate::runner::Dispatcher::default();
        let error = udev
            .process(
                &mut state,
                super::UdevAction::PollFailed { message: "monitor closed".into() },
                &mut dispatcher,
            )
            .expect_err("poll failure is fatal");
        assert!(matches!(
            error,
            ModelFailure::Shutdown(ShutdownReason::Fatal { source: "udev", .. })
        ));
    }

    #[test]
    fn the_last_failed_device_with_no_output_is_fatal() {
        use crate::{
            runner::{Model, ModelFailure, ShutdownReason},
            test_support::state_for_tests,
        };

        let mut udev = Udev::new().expect("udev monitor");
        udev.initial_drm.insert(7);
        udev.initial_drm.insert(8);
        let mut state = state_for_tests();
        let mut dispatcher = crate::runner::Dispatcher::default();
        udev.process(
            &mut state,
            super::UdevAction::DeviceTakeFailed { devnum: 7 },
            &mut dispatcher,
        )
        .expect("another initial device is still pending");
        let error = udev
            .process(&mut state, super::UdevAction::DeviceTakeFailed { devnum: 8 }, &mut dispatcher)
            .expect_err("no output remains");
        assert!(matches!(
            error,
            ModelFailure::Shutdown(ShutdownReason::Fatal { source: "drm", .. })
        ));
    }

    #[test]
    fn pause_confirms_once_per_request_and_resume_keeps_the_latest_fd() {
        use std::os::fd::AsRawFd;

        use crate::{dbus::DbusAction, runner::Model, test_support::state_for_tests};

        let mut udev = Udev::new().expect("udev monitor");
        let mut state = state_for_tests();
        let mut dispatcher = crate::runner::Dispatcher::default();
        udev.process(
            &mut state,
            super::UdevAction::PauseDevice { devnum: 4, kind: super::DevicePauseKind::Pause },
            &mut dispatcher,
        )
        .expect("pause");
        assert_eq!(
            dispatcher.test_count_queued_action(|action: &DbusAction| {
                matches!(action, DbusAction::DevicePauseQuiesced { devnum: 4 })
            }),
            1
        );

        let first = std::fs::File::open("/dev/null").unwrap().into();
        let second = std::fs::File::open("/dev/null").unwrap().into();
        let second_raw = AsRawFd::as_raw_fd(&second);
        udev.process(
            &mut state,
            super::UdevAction::ResumeDevice { devnum: 4, fd: first },
            &mut dispatcher,
        )
        .expect("first resume");
        udev.process(
            &mut state,
            super::UdevAction::ResumeDevice { devnum: 4, fd: second },
            &mut dispatcher,
        )
        .expect("second resume");
        assert_eq!(udev.resumed_fds.get(&4).unwrap().as_raw_fd(), second_raw);

        udev.process(
            &mut state,
            super::UdevAction::PauseDevice { devnum: 9, kind: super::DevicePauseKind::Gone },
            &mut dispatcher,
        )
        .expect("gone without a backend");
        assert!(!dispatcher.shutdown_requested());
        assert!(udev.resumed_fds.get(&4).is_some());
    }

    #[test]
    fn session_pause_disarms_every_output() {
        use crate::{
            runner::Model, scheduler::OutputSchedulerAction, state::BackendOutputRef,
            test_support::test_output,
        };

        let mut udev = Udev::new().expect("udev monitor");
        let mut state = crate::test_support::state_for_tests();
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(crate::state::DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "DP-1",
        ));
        let mut dispatcher = crate::runner::Dispatcher::default();
        udev.retained_inputs.insert(42, "/dev/input/event0".into());
        udev.retained_inputs.insert(43, "/dev/input/event1".into());
        let scheduler_id = crate::scheduler::output_scheduler_id(output_id);
        let disarms = |dispatcher: &crate::runner::Dispatcher| {
            dispatcher.test_count_queued_action(|action: &OutputSchedulerAction| {
                matches!(action, OutputSchedulerAction::Disarm)
            })
        };

        udev.process(
            &mut state,
            super::UdevAction::PauseDevice { devnum: 42, kind: super::DevicePauseKind::Pause },
            &mut dispatcher,
        )
        .expect("pause input");
        assert_eq!(disarms(&dispatcher), 1);
        assert!(dispatcher.test_has_queued_action_for(
            scheduler_id,
            |action: &OutputSchedulerAction| matches!(action, OutputSchedulerAction::Disarm),
        ));

        udev.process(
            &mut state,
            super::UdevAction::PauseDevice { devnum: 43, kind: super::DevicePauseKind::Force },
            &mut dispatcher,
        )
        .expect("force pause");
        assert_eq!(disarms(&dispatcher), 2);

        udev.process(
            &mut state,
            super::UdevAction::PauseDevice { devnum: 44, kind: super::DevicePauseKind::Gone },
            &mut dispatcher,
        )
        .expect("device removal");
        assert_eq!(disarms(&dispatcher), 2);
    }

    #[test]
    fn an_inactive_take_is_parked_until_pause_quiesces_it() {
        use std::os::fd::AsRawFd;

        use crate::{dbus::DbusAction, libinput::LibinputAction, runner::Model};

        let input = first_device("input");
        let drm = first_device("drm");
        let input_devnum = input.devnum().expect("input devnum");
        let drm_devnum = drm.devnum().expect("drm devnum");
        let mut udev = Udev::new().expect("udev monitor");
        udev.pending
            .insert(input_devnum, super::PendingControl::Input(input));
        udev.pending
            .insert(drm_devnum, super::PendingControl::Drm(drm));
        udev.initial_drm.insert(drm_devnum);

        let mut state = crate::test_support::state_for_tests();
        let mut dispatcher = crate::runner::Dispatcher::default();
        let input_fd: std::os::fd::OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let input_raw = input_fd.as_raw_fd();
        udev.process(
            &mut state,
            super::UdevAction::DeviceTaken { fd: input_fd, inactive: true, devnum: input_devnum },
            &mut dispatcher,
        )
        .expect("park input");
        let drm_fd: std::os::fd::OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let drm_raw = drm_fd.as_raw_fd();
        udev.process(
            &mut state,
            super::UdevAction::DeviceTaken { fd: drm_fd, inactive: true, devnum: drm_devnum },
            &mut dispatcher,
        )
        .expect("park drm");

        assert!(udev.initial_drm.contains(&drm_devnum));
        assert!(!dispatcher.shutdown_requested());
        assert!(!dispatcher.test_has_queued_action(|action: &DbusAction| {
            matches!(action, DbusAction::ReleaseDevice { .. })
        }));
        assert!(!dispatcher.test_has_queued_action(|action: &LibinputAction| {
            matches!(action, LibinputAction::OpenInput { .. })
        }));
        assert_eq!(
            udev.parked
                .get(&input_devnum)
                .unwrap()
                .fd
                .as_ref()
                .unwrap()
                .as_raw_fd(),
            input_raw
        );
        assert_eq!(
            udev.parked
                .get(&drm_devnum)
                .unwrap()
                .fd
                .as_ref()
                .unwrap()
                .as_raw_fd(),
            drm_raw
        );
        assert!(udev.retained_inputs.contains_key(&input_devnum));

        state.seats.seat0.keyboard.update_key(30, true);
        udev.process(
            &mut state,
            super::UdevAction::PauseDevice {
                devnum: input_devnum,
                kind: super::DevicePauseKind::Pause,
            },
            &mut dispatcher,
        )
        .expect("pause input");
        assert!(udev.parked.get(&input_devnum).unwrap().fd.is_none());
        assert!(udev.retained_inputs.contains_key(&input_devnum));
        assert!(state.seats.seat0.keyboard.pressed_keys().0.is_empty());
        assert!(dispatcher.test_has_queued_action(|action: &LibinputAction| {
            matches!(action, LibinputAction::Quiesce { devnum } if *devnum == input_devnum as u64)
        }));
        assert!(dispatcher.test_has_queued_action(|action: &DbusAction| {
            matches!(action, DbusAction::DevicePauseQuiesced { devnum } if *devnum == input_devnum)
        }));
        assert!(matches!(udev.parked.get(&drm_devnum).unwrap().kind, super::ParkedKind::Drm(_)));
    }

    #[test]
    fn resume_opens_a_retained_input_once_the_session_is_active() {
        use std::os::fd::AsRawFd;

        use crate::{libinput::LibinputAction, runner::Model};

        let mut udev = Udev::new().expect("udev monitor");
        let mut state = crate::test_support::state_for_tests();
        state.session_active = false;
        let mut dispatcher = crate::runner::Dispatcher::default();
        let devnum = 42;
        udev.retained_inputs
            .insert(devnum, "/dev/input/event0".into());

        let first: std::os::fd::OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let second: std::os::fd::OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let second_raw = second.as_raw_fd();
        udev.process(
            &mut state,
            super::UdevAction::ResumeDevice { devnum, fd: first },
            &mut dispatcher,
        )
        .expect("resume before active");
        udev.process(
            &mut state,
            super::UdevAction::ResumeDevice { devnum, fd: second },
            &mut dispatcher,
        )
        .expect("duplicate resume");
        assert!(!dispatcher.test_has_queued_action(|action: &LibinputAction| {
            matches!(action, LibinputAction::OpenInput { .. })
        }));
        assert_eq!(udev.resumed_fds.get(&devnum).unwrap().as_raw_fd(), second_raw);
        udev.process(&mut state, super::UdevAction::Stop, &mut dispatcher)
            .expect("stop while the resume fd is still parked");
        assert_eq!(udev.resumed_fds.get(&devnum).unwrap().as_raw_fd(), second_raw);
        assert!(udev.retained_inputs.contains_key(&devnum));

        state.session_active = true;
        udev.process(&mut state, super::UdevAction::SessionActive, &mut dispatcher)
            .expect("active after resume");
        assert!(udev.resumed_fds.get(&devnum).is_none());
        assert_eq!(
            dispatcher.test_count_queued_action(|action: &LibinputAction| {
                matches!(action, LibinputAction::OpenInput { fd, .. } if fd.as_raw_fd() == second_raw)
            }),
            1
        );

        let mut dispatcher = crate::runner::Dispatcher::default();
        state.session_active = true;
        udev.process(&mut state, super::UdevAction::SessionActive, &mut dispatcher)
            .expect("active before the next resume");
        assert!(!dispatcher.test_has_queued_action(|action: &LibinputAction| {
            matches!(action, LibinputAction::OpenInput { .. })
        }));
        let third: std::os::fd::OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let third_raw = third.as_raw_fd();
        udev.process(
            &mut state,
            super::UdevAction::ResumeDevice { devnum, fd: third },
            &mut dispatcher,
        )
        .expect("resume after active");
        assert!(udev.resumed_fds.get(&devnum).is_none());
        assert!(dispatcher.test_has_queued_action(|action: &LibinputAction| {
            matches!(
                action,
                LibinputAction::OpenInput { fd, .. } if fd.as_raw_fd() == third_raw
            )
        }));

        udev.process(
            &mut state,
            super::UdevAction::PauseDevice { devnum, kind: super::DevicePauseKind::Pause },
            &mut dispatcher,
        )
        .expect("pause again");
        assert!(udev.retained_inputs.contains_key(&devnum));
        let fourth: std::os::fd::OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let fourth_raw = fourth.as_raw_fd();
        udev.process(
            &mut state,
            super::UdevAction::ResumeDevice { devnum, fd: fourth },
            &mut dispatcher,
        )
        .expect("resume again");
        assert!(dispatcher.test_has_queued_action(|action: &LibinputAction| {
            matches!(action, LibinputAction::OpenInput { fd, .. } if fd.as_raw_fd() == fourth_raw)
        }));
    }

    #[test]
    fn a_drm_resume_fd_stays_stored_until_modeset() {
        use std::os::fd::AsRawFd;

        use crate::{libinput::LibinputAction, runner::Model};

        let mut udev = Udev::new().expect("udev monitor");
        let mut state = crate::test_support::state_for_tests();
        let mut dispatcher = crate::runner::Dispatcher::default();
        let devnum = 7;
        let fd: std::os::fd::OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let raw = fd.as_raw_fd();
        udev.process(&mut state, super::UdevAction::ResumeDevice { devnum, fd }, &mut dispatcher)
            .expect("drm resume");
        assert_eq!(udev.resumed_fds.get(&devnum).unwrap().as_raw_fd(), raw);
        assert!(!dispatcher.test_has_queued_action(|action: &LibinputAction| {
            matches!(action, LibinputAction::OpenInput { .. })
        }));
    }

    #[test]
    fn a_parked_drm_device_waits_for_a_resume_fd_then_fails_closed() {
        use crate::{
            dbus::DbusAction,
            runner::{Model, ModelFailure, ShutdownReason},
        };

        let drm = first_device("drm");
        let devnum = drm.devnum().expect("drm devnum");
        let mut udev = Udev::new().expect("udev monitor");
        udev.parked.insert(
            devnum,
            super::ParkedSessionDevice { kind: super::ParkedKind::Drm(drm), fd: None },
        );
        let mut state = crate::test_support::state_for_tests();
        state.session_active = true;
        let mut dispatcher = crate::runner::Dispatcher::default();
        udev.process(&mut state, super::UdevAction::SessionActive, &mut dispatcher)
            .expect("active before the resume fd");
        assert!(udev.awaiting_drm_resume.contains(&devnum));
        assert!(!dispatcher.shutdown_requested());
        assert!(udev.parked.contains_key(&devnum));

        let fd: std::os::fd::OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let error = udev
            .process(&mut state, super::UdevAction::ResumeDevice { devnum, fd }, &mut dispatcher)
            .expect_err("the parked fd cannot be restored");
        assert!(matches!(
            error,
            ModelFailure::Shutdown(ShutdownReason::Fatal { source: "drm", .. })
        ));
        assert!(udev.resumed_fds.get(&devnum).is_none());
        assert!(dispatcher.test_has_queued_action(|action: &DbusAction| {
            matches!(action, DbusAction::ReleaseDevice { .. })
        }));
    }

    #[test]
    fn a_failed_drm_resume_leaves_another_output_in_place() {
        use crate::{
            dbus::DbusAction, runner::Model, state::BackendOutputRef, test_support::test_output,
        };

        let drm = first_device("drm");
        let devnum = drm.devnum().expect("drm devnum");
        let mut udev = Udev::new().expect("udev monitor");
        udev.parked.insert(
            devnum,
            super::ParkedSessionDevice { kind: super::ParkedKind::Drm(drm), fd: None },
        );
        let mut state = crate::test_support::state_for_tests();
        state.session_active = true;
        let surviving = state.insert_output(test_output(
            BackendOutputRef::new(crate::state::DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "surviving",
        ));
        let mut dispatcher = crate::runner::Dispatcher::default();
        let fd: std::os::fd::OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        udev.process(&mut state, super::UdevAction::ResumeDevice { devnum, fd }, &mut dispatcher)
            .expect("the other output keeps the session up");
        assert!(!dispatcher.shutdown_requested());
        assert_eq!(state.outputs.try_get(surviving).unwrap().name, "surviving");
        assert!(dispatcher.test_has_queued_action(|action: &DbusAction| {
            matches!(action, DbusAction::ReleaseDevice { .. })
        }));
    }

    #[test]
    fn shutdown_cancels_a_stored_input_resume() {
        use crate::{
            libinput::LibinputAction,
            runner::{Model, ShutdownReason},
        };

        let mut udev = Udev::new().expect("udev monitor");
        let mut state = crate::test_support::state_for_tests();
        state.session_active = true;
        let mut dispatcher = crate::runner::Dispatcher::default();
        let devnum = 42;
        udev.retained_inputs
            .insert(devnum, "/dev/input/event0".into());
        dispatcher.request_shutdown(ShutdownReason::Quit);
        let fd: std::os::fd::OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        udev.process(&mut state, super::UdevAction::ResumeDevice { devnum, fd }, &mut dispatcher)
            .expect("resume during shutdown");
        assert!(udev.resumed_fds.get(&devnum).is_none());
        assert!(!dispatcher.test_has_queued_action(|action: &LibinputAction| {
            matches!(action, LibinputAction::OpenInput { .. })
        }));

        state.session_active = false;
        let fd: std::os::fd::OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let mut dispatcher = crate::runner::Dispatcher::default();
        udev.process(&mut state, super::UdevAction::ResumeDevice { devnum, fd }, &mut dispatcher)
            .expect("store a resume fd");
        assert!(udev.resumed_fds.get(&devnum).is_some());
        state.session_active = true;
        dispatcher.request_shutdown(ShutdownReason::Signal(libc::SIGTERM));
        udev.process(&mut state, super::UdevAction::SessionActive, &mut dispatcher)
            .expect("active during shutdown");
        assert!(udev.resumed_fds.get(&devnum).is_some());
        assert!(!dispatcher.test_has_queued_action(|action: &LibinputAction| {
            matches!(action, LibinputAction::OpenInput { .. })
        }));
    }

    fn output_change_was_broadcast(dispatcher: &crate::runner::Dispatcher) -> bool {
        use crate::{clients::ClientManagerAction, scheduler::OutputSchedulerAction};

        dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::OutputStateChanged { .. })
        }) || dispatcher.test_has_queued_action(|action: &OutputSchedulerAction| {
            matches!(action, OutputSchedulerAction::ModeUpdated)
        })
    }

    #[test]
    fn a_drm_change_is_ignored_until_the_session_can_restore() {
        use super::{ParkedKind, ParkedSessionDevice};

        let mut udev = Udev::new().expect("udev monitor");
        let mut state = crate::test_support::state_for_tests();
        let devnum = 42;

        state.session_active = false;
        let mut dispatcher = crate::runner::Dispatcher::default();
        udev.handle_drm_change_for_devnum(devnum, &mut state, &mut dispatcher);
        assert!(!output_change_was_broadcast(&dispatcher));

        state.session_active = true;
        udev.awaiting_drm_resume.insert(devnum);
        let mut dispatcher = crate::runner::Dispatcher::default();
        udev.handle_drm_change_for_devnum(devnum, &mut state, &mut dispatcher);
        assert!(!output_change_was_broadcast(&dispatcher));

        udev.awaiting_drm_resume.remove(&devnum);
        udev.parked
            .insert(devnum, ParkedSessionDevice { kind: ParkedKind::Input, fd: None });
        let mut dispatcher = crate::runner::Dispatcher::default();
        udev.handle_drm_change_for_devnum(devnum, &mut state, &mut dispatcher);
        assert!(!output_change_was_broadcast(&dispatcher));
    }

    #[test]
    fn a_drm_change_without_a_backend_publishes_nothing() {
        let mut udev = Udev::new().expect("udev monitor");
        let mut state = crate::test_support::state_for_tests();
        state.session_active = true;
        let mut dispatcher = crate::runner::Dispatcher::default();
        udev.handle_drm_change_for_devnum(42, &mut state, &mut dispatcher);
        assert!(!output_change_was_broadcast(&dispatcher));
    }

    #[test]
    fn unplugging_the_last_monitor_keeps_the_session_waiting_for_one() {
        use crate::{
            clients::ClientManagerAction, state::BackendOutputRef, test_support::test_output,
        };

        let mut udev = Udev::new().expect("udev monitor");
        let mut state = crate::test_support::state_for_tests();
        state.session_active = true;
        let backend = BackendOutputRef::new(crate::state::DrmId::from(0usize));
        let first = state.insert_output(test_output(backend, 1, 0, 0, 1920, 1080, "DP-1"));
        let second = state.insert_output(test_output(backend, 2, 1920, 0, 1920, 1080, "DP-2"));
        let devnum = 7;
        let mut dispatcher = crate::runner::Dispatcher::default();

        udev.unplug_output_node(first, devnum, &mut state, &mut dispatcher);
        assert!(state.outputs.try_get(first).is_none());
        assert!(dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::OutputRemoved { output_id } if *output_id == first)
        }));
        // Another monitor of the device is still there.
        assert!(udev.awaiting_monitor.is_empty());
        assert_eq!(state.active_output, Some(second));

        udev.unplug_output_node(second, devnum, &mut state, &mut dispatcher);
        assert_eq!(state.outputs.iter().count(), 0);
        assert_eq!(state.active_output, None);
        assert!(udev.awaiting_monitor.contains(&devnum));
        assert!(!dispatcher.shutdown_requested());
        udev.fatal_if_no_output(&state)
            .expect("a device waiting for a monitor keeps the session");

        // Without the device (it was removed too) nothing can bring an output back.
        udev.awaiting_monitor.remove(&devnum);
        udev.fatal_if_no_output(&state)
            .expect_err("no output and no device left");
    }

    #[test]
    fn finalizing_an_unplugged_output_of_a_removed_backend_does_nothing() {
        use crate::runner::Model;

        let mut udev = Udev::new().expect("udev monitor");
        let mut state = crate::test_support::state_for_tests();
        state.session_active = true;
        let mut dispatcher = crate::runner::Dispatcher::default();
        udev.process(
            &mut state,
            super::UdevAction::FinalizeOutputRemoval {
                drm_id: crate::state::DrmId::from(3usize),
                drm_crtc_id: 40,
                retry_plugged: true,
            },
            &mut dispatcher,
        )
        .expect("the backend is gone");
        assert!(!output_change_was_broadcast(&dispatcher));
    }

    #[test]
    fn finalize_backend_removal_purges_closing_snapshots_for_removed_drm() {
        use crate::{region::RectI, runner::Model, test_support::test_resolved_wl_surface_client1};

        let mut udev = Udev::new().expect("udev monitor");
        let mut state = state_for_tests();
        let make_snapshot = |id: u64, drm_raw: usize| {
            let bounds = RectI::new(0, 0, 32, 24).unwrap();
            crate::visual_animation::RetainedClosingSnapshot::new(
                id,
                test_resolved_wl_surface_client1(id as usize),
                crate::window::WindowId::for_tests(id),
                None,
                bounds,
                bounds,
                None,
                DrmId::from(drm_raw),
                crate::render::inert_texture(),
                crate::color::ColorManager::untagged_srgb_gamma22(),
            )
        };
        state.closing_snapshots.push(make_snapshot(10, 0));
        state.closing_snapshots.push(make_snapshot(11, 1));
        state.closing_snapshots.push(make_snapshot(12, 0));

        let mut dispatcher = crate::runner::Dispatcher::default();
        udev.process(
            &mut state,
            super::UdevAction::FinalizeBackendRemoval { drm_id: DrmId::from(0usize) },
            &mut dispatcher,
        )
        .expect("backend removal finalizes cleanly");

        assert_eq!(state.closing_snapshots.len(), 1);
        assert_eq!(state.closing_snapshots[0].id(), 11);
        assert_eq!(state.closing_snapshots[0].drm_id(), DrmId::from(1usize));
    }

    #[test]
    fn drm_device_lost_removes_lost_backend_and_keeps_surviving_gpu() {
        use crate::runner::Model;

        let mut udev = Udev::new().expect("udev monitor");
        let mut state = state_for_tests();
        let lost = DrmId::from(0usize);
        let surviving = DrmId::from(1usize);
        let lost_out = state.insert_output(test_output(
            BackendOutputRef::new(lost),
            1,
            0,
            0,
            1920,
            1080,
            "DP-1",
        ));
        let surviving_out = state.insert_output(test_output(
            BackendOutputRef::new(surviving),
            2,
            1920,
            0,
            1920,
            1080,
            "DP-2",
        ));

        let mut dispatcher = crate::runner::Dispatcher::default();
        udev.process(
            &mut state,
            super::UdevAction::DrmDeviceLost { drm_id: lost },
            &mut dispatcher,
        )
        .expect("surviving GPU keeps session alive");

        assert!(state.outputs.try_get(lost_out).is_none());
        assert!(state.outputs.try_get(surviving_out).is_some());
        assert!(dispatcher.test_has_queued_action(|action: &super::UdevAction| {
            matches!(action, super::UdevAction::FinalizeBackendRemoval { drm_id } if *drm_id == lost)
        }));
    }

    #[test]
    fn drm_device_lost_shuts_down_gracefully_when_last_output_lost() {
        use crate::runner::{Model, ModelFailure, ShutdownReason};

        let mut udev = Udev::new().expect("udev monitor");
        let mut state = state_for_tests();
        let drm_id = DrmId::from(0usize);
        let out_id = state.insert_output(test_output(
            BackendOutputRef::new(drm_id),
            1,
            0,
            0,
            1920,
            1080,
            "DP-1",
        ));

        let mut dispatcher = crate::runner::Dispatcher::default();
        let error = udev
            .process(&mut state, super::UdevAction::DrmDeviceLost { drm_id }, &mut dispatcher)
            .expect_err("losing the last output is fatal");

        assert!(state.outputs.try_get(out_id).is_none());
        assert!(matches!(
            error,
            ModelFailure::Shutdown(ShutdownReason::Fatal { source: "drm", ref message })
                if message == "no usable output"
        ));
    }

    #[test]
    fn zero_output_startup_gpu_enters_awaiting_monitor_and_keeps_session_alive() {
        use crate::runner::{ModelFailure, ShutdownReason};

        let mut udev = Udev::new().expect("udev monitor");
        let mut state = crate::test_support::state_for_tests();
        let devnum = 7;
        udev.initial_drm.insert(devnum);

        udev.record_drm_startup_outputs(devnum, false, &mut state);
        udev.settle_initial_drm(devnum, &state)
            .expect("0-connector GPU keeps session alive waiting for hotplug");
        assert!(udev.awaiting_monitor.contains(&devnum));

        udev.awaiting_monitor.remove(&devnum);
        let error = udev
            .fatal_if_no_output(&state)
            .expect_err("no outputs and no awaiting device should trigger NoUsableOutput");
        assert!(matches!(
            error,
            ModelFailure::Shutdown(ShutdownReason::Fatal { source: "drm", ref message })
                if message == "no usable output"
        ));
    }

    #[test]
    fn failed_restore_of_last_output_parks_backend_in_awaiting_monitor_without_session_exit() {
        let mut udev = Udev::new().expect("udev monitor");
        let mut state = state_for_tests();
        state.session_active = true;
        let drm_id = DrmId::from(0usize);
        let devnum = 7;
        let crtc_id = 40;
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(drm_id),
            crtc_id,
            0,
            0,
            1920,
            1080,
            "DP-1",
        ));
        let mut dispatcher = crate::runner::Dispatcher::default();

        udev.teardown_unplugged_crtc(
            drm_id,
            devnum,
            crtc_id,
            false,
            "restore failed",
            &mut state,
            &mut dispatcher,
        );
        udev.finish_drm_restore(&state)
            .expect("parking failed restore output keeps session alive");

        assert!(state.outputs.try_get(output_id).is_none());
        assert!(udev.awaiting_monitor.contains(&devnum));
        assert!(dispatcher.test_has_queued_action(|action: &super::UdevAction| {
            matches!(
                action,
                super::UdevAction::FinalizeOutputRemoval {
                    drm_id: id,
                    drm_crtc_id: crtc,
                    retry_plugged: false,
                } if *id == drm_id && *crtc == crtc_id
            )
        }));
    }

    fn first_device(subsystem: &str) -> udev::Device {
        let mut enumerator = udev::Enumerator::new().expect("udev enumerator");
        enumerator.match_subsystem(subsystem).expect("subsystem");
        enumerator
            .scan_devices()
            .expect("scan")
            .find(|device| device.devnum().is_some() && device.devnode().is_some())
            .unwrap_or_else(|| panic!("missing {subsystem} device"))
    }

    #[test]
    fn drm_lease_hotplug_unplug_revokes_lease_and_withdraws_connectors() {
        use {
            crate::{
                clients::{ClientAction, ClientId},
                drm::lease::{ConnectorDiff, LeaseableConnector},
                kms::ConnectorId,
                protocol_generated::{WpDrmLeaseConnectorV1Id, WpDrmLeaseV1Id},
                runner::Model,
                test_support::test_client_and_dispatcher,
                wayland_objects::{
                    wp_drm_lease_device_v1::WpDrmLeaseDeviceV1, wp_drm_lease_v1::WpDrmLeaseV1,
                },
            },
            std::collections::BTreeSet,
        };

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let drm_id = DrmId::from(0usize);
        let other_drm_id = DrmId::from(1usize);
        let device = WpDrmLeaseDeviceV1::insert_for_tests(&mut client, &mut state, drm_id, 10);

        let conn_leased = ConnectorId::new(41).unwrap();
        let conn_surviving = ConnectorId::new(42).unwrap();
        let conn_unleased = ConnectorId::new(43).unwrap();
        let make_conn = |connector_id: ConnectorId| LeaseableConnector {
            connector_id,
            name: format!("DP-{}", connector_id.raw()),
            description: "Test HMD".to_string(),
            possible_crtcs: BTreeSet::new(),
        };

        // Initially conn_unleased is announced on device (conn_leased & conn_surviving were
        // withdrawn when the multi-connector lease was granted).
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            assert!(WpDrmLeaseDeviceV1::announce_connectors(
                device,
                &mut client,
                &mut state,
                &[make_conn(conn_unleased)],
                &mut client_dispatcher,
            ));
        }

        let (lease_obj, _) =
            client.insert_object(&mut state, WpDrmLeaseV1::new(WpDrmLeaseV1Id::from(30), drm_id));
        lease_obj.ref_mut(&mut state).set_lease_id(7);
        state.drm_leases.push(lease_obj);

        let (other_lease_obj, _) = client
            .insert_object(&mut state, WpDrmLeaseV1::new(WpDrmLeaseV1Id::from(31), other_drm_id));
        other_lease_obj.ref_mut(&mut state).set_lease_id(7);
        state.drm_leases.push(other_lease_obj);

        // Simulate unplugging both conn_leased (revoking lease 7 with conn_surviving remaining
        // connected) and conn_unleased.
        let diff = ConnectorDiff { added: Vec::new(), removed: vec![conn_leased, conn_unleased] };
        let (revoked_ids, diff) = super::collect_lease_hotplug_updates(diff, |id| {
            if id == conn_leased {
                (vec![7], vec![make_conn(conn_surviving)])
            } else {
                (Vec::new(), Vec::new())
            }
        });
        super::dispatch_lease_hotplug_updates(&state, drm_id, &revoked_ids, diff, &mut dispatcher);

        let actions =
            dispatcher.test_take_actions_for::<ClientAction, ClientId>(ClientId::from_raw(1));
        assert!(actions.iter().any(|action| matches!(
            action,
            ClientAction::DrmLeaseFinished { lease } if *lease == lease_obj
        )));
        assert!(!actions.iter().any(|action| matches!(
            action,
            ClientAction::DrmLeaseFinished { lease } if *lease == other_lease_obj
        )));
        assert!(actions.iter().any(|action| matches!(
            action,
            ClientAction::DrmLeaseDeviceSync { device: d, added, removed }
                if *d == device
                    && added.iter().any(|c| c.connector_id == conn_surviving)
                    && removed.contains(&conn_unleased)
        )));

        // Deliver queued ClientActions through Client::process and verify wire events.
        for action in actions {
            client.process(&mut state, action, &mut dispatcher).unwrap();
        }
        assert_eq!(state.drm_leases, vec![other_lease_obj]);

        let mut sent = Vec::new();
        dispatcher.test_for_each_sent_event(|event| {
            let words: Vec<u32> = event
                .buffer
                .chunks_exact(4)
                .map(|c| u32::from_ne_bytes(c.try_into().unwrap()))
                .collect();
            let mut at = 0;
            while at + 2 <= words.len() {
                let obj = words[at];
                let op = (words[at + 1] & 0xffff) as u16;
                let len_words = ((words[at + 1] >> 16) as usize) / 4;
                if len_words < 2 || at + len_words > words.len() {
                    break;
                }
                sent.push((obj, op, words[at + 2..at + len_words].to_vec()));
                at += len_words;
            }
        });
        let announced_ids: Vec<u32> = sent
            .iter()
            .filter(|(obj, op, words)| *obj == 10 && *op == 1 && !words.is_empty())
            .map(|(_, _, words)| words[0])
            .collect();
        assert_eq!(announced_ids.len(), 2);
        let surviving_wire_id = WpDrmLeaseConnectorV1Id::from(announced_ids[1]);
        assert!(client.contains_object(surviving_wire_id, &state));
        assert_eq!(
            client
                .resolve(surviving_wire_id, &state)
                .unwrap()
                .rref(&state)
                .connector_id(),
            conn_surviving
        );
        // Lease 30 emitted Finished (opcode 1).
        assert!(sent.iter().any(|(obj, op, _)| *obj == 30 && *op == 1));
        // Unleased connector emitted Withdrawn (opcode 4), and device 10 emitted Done (opcode 2).
        assert!(sent
            .iter()
            .any(|(obj, op, _)| *obj == announced_ids[0] && *op == 4));
        assert!(sent.iter().any(|(obj, op, _)| *obj == 10 && *op == 2));
    }

    #[test]
    fn remove_drm_backend_revokes_drm_leases_withdraws_connectors_and_removes_global() {
        use {
            crate::{
                clients::{ClientAction, ClientId, ClientManagerAction},
                drm::lease::LeaseableConnector,
                kms::ConnectorId,
                protocol_generated::WpDrmLeaseV1Id,
                runner::Model,
                test_support::test_client_and_dispatcher,
                wayland_objects::{
                    wp_drm_lease_device_v1::{WpDrmLeaseDeviceV1, WpDrmLeaseDeviceV1Global},
                    wp_drm_lease_v1::WpDrmLeaseV1,
                },
            },
            std::collections::BTreeSet,
        };

        let mut udev = Udev::new().expect("udev monitor");
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);

        let lost = DrmId::from(0usize);
        let surviving = DrmId::from(1usize);
        let _lost_out = state.insert_output(test_output(
            BackendOutputRef::new(lost),
            1,
            0,
            0,
            1920,
            1080,
            "DP-1",
        ));

        let lost_global = state.insert_global(WpDrmLeaseDeviceV1Global::new(lost));
        state.backend_drm_lease_globals.insert(lost, lost_global);
        let surviving_global = state.insert_global(WpDrmLeaseDeviceV1Global::new(surviving));
        state
            .backend_drm_lease_globals
            .insert(surviving, surviving_global);

        let lost_device = WpDrmLeaseDeviceV1::insert_for_tests(&mut client, &mut state, lost, 10);
        let conn_id = ConnectorId::new(55).unwrap();
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            assert!(WpDrmLeaseDeviceV1::announce_connectors(
                lost_device,
                &mut client,
                &mut state,
                &[LeaseableConnector {
                    connector_id: conn_id,
                    name: "DP-55".to_string(),
                    description: "VR HMD".to_string(),
                    possible_crtcs: BTreeSet::new(),
                }],
                &mut client_dispatcher,
            ));
        }

        let (lost_lease, _) =
            client.insert_object(&mut state, WpDrmLeaseV1::new(WpDrmLeaseV1Id::from(30), lost));
        lost_lease.ref_mut(&mut state).set_lease_id(1);
        state.drm_leases.push(lost_lease);

        let (surviving_lease, _) = client
            .insert_object(&mut state, WpDrmLeaseV1::new(WpDrmLeaseV1Id::from(31), surviving));
        surviving_lease.ref_mut(&mut state).set_lease_id(2);
        state.drm_leases.push(surviving_lease);

        udev.remove_drm_backend(lost, &mut state, &mut dispatcher);

        assert!(!state.backend_drm_lease_globals.contains_key(&lost));
        assert_eq!(state.backend_drm_lease_globals.get(&surviving), Some(&surviving_global));
        assert!(state.globals.get(lost_global.as_u32()).is_none());
        assert!(state.globals.get(surviving_global.as_u32()).is_some());
        assert!(dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(
                action,
                ClientManagerAction::RegistryGlobalRemoved { name } if *name == lost_global.as_u32()
            )
        }));

        let actions =
            dispatcher.test_take_actions_for::<ClientAction, ClientId>(ClientId::from_raw(1));
        assert!(actions.iter().any(|action| matches!(
            action,
            ClientAction::DrmLeaseFinished { lease } if *lease == lost_lease
        )));
        assert!(!actions.iter().any(|action| matches!(
            action,
            ClientAction::DrmLeaseFinished { lease } if *lease == surviving_lease
        )));
        assert!(actions.iter().any(|action| matches!(
            action,
            ClientAction::DrmLeaseDeviceSync { device, removed, .. }
                if *device == lost_device && removed == &[conn_id]
        )));

        for action in actions {
            client.process(&mut state, action, &mut dispatcher).unwrap();
        }
        assert_eq!(state.drm_leases, vec![surviving_lease]);
    }

    #[test]
    fn udev_start_with_configured_virtual_output_succeeds_without_drm_devices() {
        use crate::{
            config::VirtualOutputConfig,
            runner::{Model, ModelFailure, ShutdownReason},
        };

        let mut udev = Udev::new().expect("udev monitor");
        let mut state = state_for_tests();
        state.config.virtual_outputs.push(VirtualOutputConfig {
            name: "HEADLESS-1".to_string(),
            width: 1920,
            height: 1080,
            refresh_millihz: 60_000,
            scale: Some(1.5),
            position: Some((100, 200)),
            mirror: None,
        });
        let mut dispatcher = crate::runner::Dispatcher::default();

        udev.process(&mut state, super::UdevAction::Start, &mut dispatcher)
            .expect("configured virtual output keeps startup alive");

        // Ensure zero physical DRM devices still succeeds when a virtual output exists.
        udev.initial_drm.clear();
        udev.shutdown_if_no_output(&state)
            .expect("0 DRM devices with 1 virtual output must not shut down");

        assert_eq!(usable_output_count(&state), 1);
        let (_, output) = state
            .outputs
            .iter()
            .next()
            .expect("configured virtual output created");
        assert!(output.backend.is_virtual());
        assert_eq!(output.name, "HEADLESS-1");
        assert_eq!((output.x, output.y), (100, 200));
        assert_eq!(output.current_mode.width, 1920);
        assert_eq!(output.current_mode.height, 1080);
        assert_eq!(output.current_mode.refresh_millihz, 60_000);

        // Without any usable output and 0 DRM devices, startup must still fail cleanly.
        let empty_state = state_for_tests();
        let error = udev
            .shutdown_if_no_output(&empty_state)
            .expect_err("0 DRM devices and 0 virtual outputs must fail");
        assert!(matches!(
            error,
            ModelFailure::Shutdown(ShutdownReason::Fatal { source: "drm", ref message })
                if message == "no usable output"
        ));
    }

    #[test]
    fn probe_awaiting_monitors_respects_cooldown_and_clears_when_empty() {
        let mut udev = Udev::new().expect("udev monitor");
        let mut state = state_for_tests();
        state.session_active = true;
        let mut dispatcher = crate::runner::Dispatcher::default();
        let t0 = Instant::now();

        assert!(udev
            .probe_awaiting_monitors_at(t0, &mut state, &mut dispatcher)
            .is_empty());
        assert_eq!(udev.last_input_probe, None);
        assert!(!state.has_awaiting_drm_monitor);

        udev.insert_awaiting_monitor(7, &mut state);
        assert!(state.has_awaiting_drm_monitor);

        assert_eq!(udev.probe_awaiting_monitors_at(t0, &mut state, &mut dispatcher), vec![7]);
        assert_eq!(udev.last_input_probe, Some(t0));

        assert!(udev
            .probe_awaiting_monitors_at(
                t0 + std::time::Duration::from_millis(500),
                &mut state,
                &mut dispatcher,
            )
            .is_empty());
        assert_eq!(udev.last_input_probe, Some(t0));

        let t1 = t0 + super::INPUT_MONITOR_PROBE_COOLDOWN;
        assert_eq!(udev.probe_awaiting_monitors_at(t1, &mut state, &mut dispatcher), vec![7]);
        assert_eq!(udev.last_input_probe, Some(t1));

        udev.remove_awaiting_monitor(7, &mut state);
        assert_eq!(udev.last_input_probe, None);
        assert!(!state.has_awaiting_drm_monitor);
    }

    #[test]
    fn probe_awaiting_monitors_skips_inactive_session_shutdown_and_disallowed_devices_without_burning_cooldown(
    ) {
        use crate::runner::ShutdownReason;

        let mut udev = Udev::new().expect("udev monitor");
        let mut state = state_for_tests();
        let mut dispatcher = crate::runner::Dispatcher::default();
        let t0 = Instant::now();

        udev.insert_awaiting_monitor(7, &mut state);

        state.session_active = false;
        assert!(udev
            .probe_awaiting_monitors_at(t0, &mut state, &mut dispatcher)
            .is_empty());
        assert_eq!(udev.last_input_probe, None);

        state.session_active = true;
        let mut shutdown_dispatcher = crate::runner::Dispatcher::default();
        shutdown_dispatcher.request_shutdown(ShutdownReason::Quit);
        assert!(udev
            .probe_awaiting_monitors_at(t0, &mut state, &mut shutdown_dispatcher)
            .is_empty());
        assert_eq!(udev.last_input_probe, None);

        udev.awaiting_drm_resume.insert(7);
        assert!(udev
            .probe_awaiting_monitors_at(t0, &mut state, &mut dispatcher)
            .is_empty());
        assert_eq!(udev.last_input_probe, None);

        udev.awaiting_drm_resume.remove(&7);
        assert_eq!(udev.probe_awaiting_monitors_at(t0, &mut state, &mut dispatcher), vec![7]);
    }

    #[test]
    fn probe_awaiting_monitors_action_coalesces_and_runs_through_model_process() {
        use crate::runner::{Model, ModelAction};

        assert!(super::UdevAction::ProbeAwaitingMonitors.coalesce());
        assert!(!super::UdevAction::Event.coalesce());

        let mut udev = Udev::new().expect("udev monitor");
        let mut state = state_for_tests();
        state.session_active = true;
        let mut dispatcher = crate::runner::Dispatcher::default();

        udev.insert_awaiting_monitor(7, &mut state);
        udev.process(&mut state, super::UdevAction::ProbeAwaitingMonitors, &mut dispatcher)
            .expect("probing awaiting monitors succeeds");
        assert!(udev.last_input_probe.is_some());
    }

    #[test]
    fn is_on_battery_at_handles_ac_battery_dual_mains_and_desktop() {
        let missing = std::path::Path::new("/nonexistent/tema-power-supply-test");
        assert!(!super::is_on_battery_at(missing));

        let temp = crate::test_support::Temp::new_dir().unwrap();
        let root = temp.to_path_buf();

        // Desktop/VM with no Mains entries -> false.
        assert!(!super::is_on_battery_at(&root));

        // Only a Battery entry (no Mains) -> false.
        let bat0 = root.join("BAT0");
        std::fs::create_dir_all(&bat0).unwrap();
        std::fs::write(bat0.join("type"), "Battery\n").unwrap();
        assert!(!super::is_on_battery_at(&root));

        // Single Mains online=0 -> true (on battery).
        let ac = root.join("AC");
        std::fs::create_dir_all(&ac).unwrap();
        std::fs::write(ac.join("type"), "Mains\n").unwrap();
        std::fs::write(ac.join("online"), "0\n").unwrap();
        assert!(super::is_on_battery_at(&root));

        // Single Mains online=1 -> false (on AC).
        std::fs::write(ac.join("online"), "1\n").unwrap();
        assert!(!super::is_on_battery_at(&root));

        // Dual Mains: one offline, one online -> false (on AC).
        std::fs::write(ac.join("online"), "0\n").unwrap();
        let usbc = root.join("ucsi-source-psy-USBC000:001");
        std::fs::create_dir_all(&usbc).unwrap();
        std::fs::write(usbc.join("type"), "Mains\n").unwrap();
        std::fs::write(usbc.join("online"), "1\n").unwrap();
        assert!(!super::is_on_battery_at(&root));

        // Dual Mains: both offline -> true (on battery).
        std::fs::write(usbc.join("online"), "0\n").unwrap();
        assert!(super::is_on_battery_at(&root));
    }
}
