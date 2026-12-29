//! Virtual/headless outputs paced by a synthetic `TimerFd` vblank.

use std::{
    os::fd::{AsFd, AsRawFd},
    time::{Duration, Instant},
};

use nix::sys::timerfd::{self, Expiration, TimerFd, TimerFlags, TimerSetTimeFlags};

use crate::{
    clients::ClientManagerAction,
    io_uring::{model::IoUringAction, ring::RingId},
    runner::{Dispatcher, Model, ModelAction, ModelFailure, ModelInstanceId, Phase, Redispatcher},
    scheduler::{
        frame_clock::{ClockDecision, PresentFlags, PresentSample},
        output_scheduler_id, FrameCompletionOutcome, OutputScheduler, OutputSchedulerAction,
        RenderAttemptOutcome, RequestFrameReason,
    },
    state::{FractionalScale, Output, OutputId, OutputMode, State},
};

const MAX_VIRTUAL_OUTPUT_DIMENSION: i32 = 16_384;
const DEFAULT_VIRTUAL_REFRESH_MILLIHZ: i32 = 60_000;

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, derive_more::From)]
pub struct VirtualOutputModelId(u64);

impl ModelInstanceId for VirtualOutputModelId {
    type Model = VirtualOutputModel;

    fn into_raw(self) -> u64 {
        self.0
    }
}

pub fn virtual_output_model_id(output_id: OutputId) -> VirtualOutputModelId {
    VirtualOutputModelId::from(output_id.as_u64())
}

pub enum VirtualOutputAction {
    RenderFrame { decision: ClockDecision },
    SessionChanged { active: bool },
    FlipWatchdog,
    SyncPower,
    VblankFired { ring_id: RingId },
    Stop,
}

impl ModelAction for VirtualOutputAction {
    fn phase(&self) -> usize {
        match self {
            Self::RenderFrame { .. } => Phase::Present as usize,
            Self::SessionChanged { .. }
            | Self::FlipWatchdog
            | Self::SyncPower
            | Self::VblankFired { .. }
            | Self::Stop => Phase::EventHandling as usize,
        }
    }
}

pub struct VirtualOutputModel {
    output_id: OutputId,
    timer_fd: TimerFd,
    read_ring_id: Option<RingId>,
    vblank_armed: bool,
    frame_seq: u64,
    stopped: bool,
}

impl VirtualOutputModel {
    pub fn new(output_id: OutputId) -> Self {
        let timer_fd = TimerFd::new(
            timerfd::ClockId::CLOCK_MONOTONIC,
            TimerFlags::TFD_CLOEXEC | TimerFlags::TFD_NONBLOCK,
        )
        .expect("failed to create virtual output vblank timerfd");
        Self {
            output_id,
            timer_fd,
            read_ring_id: None,
            vblank_armed: false,
            frame_seq: 0,
            stopped: false,
        }
    }

    fn cancel_armed_timer(&mut self, dispatcher: &mut Dispatcher) {
        let _ = self.timer_fd.unset();
        if let Some(ring_id) = self.read_ring_id.take() {
            dispatcher.dispatch(IoUringAction::Cancel { target: ring_id });
        }
        self.vblank_armed = false;
    }

    fn present_sample(&mut self) -> PresentSample {
        self.frame_seq = self.frame_seq.saturating_add(1);
        PresentSample {
            present_time: Instant::now(),
            sequence: self.frame_seq,
            flags: PresentFlags {
                zero_copy: false,
                refresh_is_constant: true,
                async_flip: false,
                kernel_timestamp: false,
            },
            timing: None,
        }
    }

    fn render_frame(&mut self, state: &mut State, dispatcher: &mut Dispatcher) {
        let Some(output) = state.outputs.try_get(self.output_id) else {
            dispatcher.dispatch_to(
                output_scheduler_id(self.output_id),
                OutputSchedulerAction::RenderAttempted {
                    outcome: RenderAttemptOutcome::OutputUnavailable,
                },
            );
            return;
        };
        if !state.session_active || !output.enabled || !output.powered {
            dispatcher.dispatch_to(
                output_scheduler_id(self.output_id),
                OutputSchedulerAction::RenderAttempted {
                    outcome: RenderAttemptOutcome::OutputUnavailable,
                },
            );
            return;
        }
        if self.vblank_armed {
            dispatcher.dispatch_to(
                output_scheduler_id(self.output_id),
                OutputSchedulerAction::RenderAttempted {
                    outcome: RenderAttemptOutcome::PipelineBusy,
                },
            );
            return;
        }

        let refresh_millihz = output.current_mode.refresh_millihz.max(1000);
        let frame_time_msec = crate::utils::monotonic_time_msec();
        if crate::capture::output_sample_pending(&state.capture, self.output_id) {
            crate::drm::render_virtual_output_capture(
                state,
                self.output_id,
                frame_time_msec,
                dispatcher,
            );
            crate::capture::publish_screencopy(state, dispatcher);
            crate::capture::publish_ext_frames(state, dispatcher);
        }
        crate::drm::dispatch_virtual_output_frame_callbacks(
            state,
            self.output_id,
            frame_time_msec,
            dispatcher,
        );
        state.drain_pending_buffer_releases(dispatcher);

        let interval = Duration::from_nanos(1_000_000_000_000u64 / refresh_millihz as u64)
            .max(Duration::from_micros(1));
        if let Err(error) = self
            .timer_fd
            .set(Expiration::OneShot(interval.into()), TimerSetTimeFlags::empty())
        {
            log::warn!(
                "virtual output {:?}: failed to arm synthetic vblank timer: {error}",
                self.output_id
            );
            dispatcher.dispatch_to(
                output_scheduler_id(self.output_id),
                OutputSchedulerAction::RenderAttempted {
                    outcome: RenderAttemptOutcome::OutputUnavailable,
                },
            );
            return;
        }

        let ring_id = RingId::fresh();
        self.read_ring_id = Some(ring_id);
        self.vblank_armed = true;
        dispatcher.dispatch(IoUringAction::Read {
            id: Some(ring_id),
            fd: self.timer_fd.as_fd().as_raw_fd(),
            offset: 0,
            length: std::mem::size_of::<u64>(),
            dispatch_to: Redispatcher::to_instance(
                virtual_output_model_id(self.output_id),
                move |_| VirtualOutputAction::VblankFired { ring_id },
            ),
        });
        dispatcher.dispatch_to(
            output_scheduler_id(self.output_id),
            OutputSchedulerAction::RenderAttempted { outcome: RenderAttemptOutcome::Started },
        );
    }
}

impl Model for VirtualOutputModel {
    type State = State;
    type Action = VirtualOutputAction;

    const STOP: Option<Self::Action> = Some(VirtualOutputAction::Stop);

    fn process(
        &mut self,
        state: &mut State,
        action: Self::Action,
        dispatcher: &mut Dispatcher,
    ) -> Result<(), ModelFailure> {
        if self.stopped {
            if matches!(action, VirtualOutputAction::VblankFired { .. }) {
                self.read_ring_id = None;
                self.vblank_armed = false;
            }
            return Ok(());
        }

        match action {
            VirtualOutputAction::RenderFrame { decision: _ } => {
                self.render_frame(state, dispatcher);
            }
            VirtualOutputAction::VblankFired { ring_id } => {
                if !self.vblank_armed || self.read_ring_id != Some(ring_id) {
                    return Ok(());
                }
                self.vblank_armed = false;
                self.read_ring_id = None;
                let sample = self.present_sample();
                dispatcher.dispatch_to(
                    output_scheduler_id(self.output_id),
                    OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::Presented(
                        sample,
                    )),
                );
                for mirror_id in state.output_mirrors_of(self.output_id) {
                    crate::drm::request_output(state, mirror_id, dispatcher);
                }
            }
            VirtualOutputAction::FlipWatchdog => {
                if self.vblank_armed {
                    self.cancel_armed_timer(dispatcher);
                    let sample = self.present_sample();
                    dispatcher.dispatch_to(
                        output_scheduler_id(self.output_id),
                        OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::Presented(
                            sample,
                        )),
                    );
                }
            }
            VirtualOutputAction::SyncPower => {
                if state.session_active && state.output_is_active(self.output_id) {
                    dispatcher.dispatch_to(
                        output_scheduler_id(self.output_id),
                        OutputSchedulerAction::Restored,
                    );
                } else {
                    self.cancel_armed_timer(dispatcher);
                    dispatcher.dispatch_to(
                        output_scheduler_id(self.output_id),
                        OutputSchedulerAction::Disarm,
                    );
                    state.drain_pending_buffer_releases(dispatcher);
                }
            }
            VirtualOutputAction::SessionChanged { active } => {
                if !active {
                    self.cancel_armed_timer(dispatcher);
                } else if state.output_is_active(self.output_id) {
                    dispatcher.dispatch_to(
                        output_scheduler_id(self.output_id),
                        OutputSchedulerAction::Restored,
                    );
                }
            }
            VirtualOutputAction::Stop => {
                self.stopped = true;
                self.cancel_armed_timer(dispatcher);
            }
        }
        Ok(())
    }
}

pub(crate) fn create_virtual_output(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    name: Option<String>,
    width: i32,
    height: i32,
    refresh_millihz: i32,
    scale: Option<f64>,
    position: Option<(i32, i32)>,
) -> Result<(OutputId, String), String> {
    if !(1..=MAX_VIRTUAL_OUTPUT_DIMENSION).contains(&width)
        || !(1..=MAX_VIRTUAL_OUTPUT_DIMENSION).contains(&height)
    {
        return Err(format!(
            "invalid virtual output size {width}x{height}: width and height must be in 1..={MAX_VIRTUAL_OUTPUT_DIMENSION}"
        ));
    }
    if let Some(scale) = scale {
        if FractionalScale::try_from_f64(scale).is_none() {
            return Err(format!("invalid virtual output scale {scale}"));
        }
    }

    let id = match name {
        Some(ref requested) => {
            if requested.trim().is_empty() {
                return Err("virtual output name must not be empty".to_string());
            }
            if state
                .outputs
                .iter()
                .any(|(_, output)| output.name == *requested)
            {
                return Err(format!("output '{requested}' already exists"));
            }
            let id = state.next_virtual_output_id;
            state.next_virtual_output_id = state.next_virtual_output_id.saturating_add(1);
            id
        }
        None => {
            let mut allocated_id = state.next_virtual_output_id;
            loop {
                state.next_virtual_output_id = state.next_virtual_output_id.saturating_add(1);
                let candidate = format!("HEADLESS-{allocated_id}");
                if !state
                    .outputs
                    .iter()
                    .any(|(_, output)| output.name == candidate)
                {
                    break allocated_id;
                }
                allocated_id = state.next_virtual_output_id;
            }
        }
    };
    let output_name = name.unwrap_or_else(|| format!("HEADLESS-{id}"));
    let resolved_refresh =
        if refresh_millihz <= 0 { DEFAULT_VIRTUAL_REFRESH_MILLIHZ } else { refresh_millihz };
    let mode = OutputMode { width, height, refresh_millihz: resolved_refresh };

    let output =
        Output::new_virtual(id, output_name.clone(), mode, scale, position, &state.color_manager);
    let output_id = state.insert_output(output);
    if position.is_none() {
        crate::udev::place_output_automatically(output_id, state);
    }
    crate::udev::publish_output_global(state, dispatcher, output_id);
    dispatcher.start_model(output_scheduler_id(output_id), OutputScheduler::new(output_id));
    dispatcher.add_model(virtual_output_model_id(output_id), VirtualOutputModel::new(output_id));
    crate::seat::center_unpositioned_pointers(state, &[output_id]);
    dispatcher.dispatch(ClientManagerAction::OutputHeadsChanged);
    crate::output_management::publish_output_changes(state, dispatcher, &[output_id]);
    crate::drm::request_output_frame(state, output_id, RequestFrameReason::ModeChange, dispatcher);

    Ok((output_id, output_name))
}

pub(crate) fn remove_virtual_output(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    name: &str,
) -> Result<(), String> {
    let output_id = state
        .outputs
        .iter()
        .find(|(_, output)| output.name == name)
        .map(|(output_id, _)| output_id)
        .ok_or_else(|| format!("output '{name}' not found"))?;
    if !state.outputs[output_id].backend.is_virtual() {
        return Err(format!("output '{name}' is not a virtual output"));
    }

    crate::udev::remove_output_node(output_id, state, dispatcher);
    crate::udev::publish_outputs_unplugged(state, dispatcher);
    Ok(())
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            output_management::{
                apply_configuration, ApplyKind, HeadRequest, HeadSettings, ModeRequest,
            },
            scheduler::frame_clock::{ClockDisposition, FrameClockMode},
            state::{BackendOutputRef, DrmId},
            test_support::{state_for_tests, test_output},
        },
    };

    fn test_clock_decision() -> ClockDecision {
        let now = Instant::now();
        ClockDecision {
            target_present: Some(now),
            latest_render_start: now,
            latest_submit_or_commit: now,
            mode: FrameClockMode::Fixed,
            disposition: ClockDisposition::RenderNow,
        }
    }

    #[test]
    fn create_and_remove_virtual_output_registers_and_cleans_up_state_and_globals() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();

        let (output_id, name) = create_virtual_output(
            &mut state,
            &mut dispatcher,
            None,
            1920,
            1080,
            60_000,
            Some(1.5),
            None,
        )
        .unwrap();

        assert_eq!(name, "HEADLESS-1");
        let output = &state.outputs[output_id];
        assert!(output.backend.is_virtual());
        assert_eq!(output.backend.drm_id(), None);
        assert_eq!(output.backend.drm_crtc_id(), None);
        assert_eq!(output.backend.drm_ref(), None);
        assert_eq!(output.backend.backend_ref(), None);
        assert_eq!(
            output.current_mode,
            OutputMode { width: 1920, height: 1080, refresh_millihz: 60_000 }
        );
        assert_eq!(output.scale, FractionalScale::ONE_POINT_FIVE);
        assert_eq!(output.management.scale_override, Some(FractionalScale::ONE_POINT_FIVE));
        assert!(output.global_name.is_some());
        assert!(state.workspace_group_for_output(output_id).is_some());
        assert!(dispatcher.test_has_queued_action::<ClientManagerAction>(|action| {
            matches!(action, ClientManagerAction::RegistryGlobalAdded { .. })
        }));
        assert!(dispatcher.test_has_queued_action::<ClientManagerAction>(|action| {
            matches!(action, ClientManagerAction::OutputHeadsChanged)
        }));
        assert!(dispatcher.test_has_queued_action::<OutputSchedulerAction>(|action| {
            matches!(action, OutputSchedulerAction::RequestFrame { .. })
        }));

        let mut remove_dispatcher = Dispatcher::default();
        remove_virtual_output(&mut state, &mut remove_dispatcher, "HEADLESS-1").unwrap();
        assert!(state.outputs.try_get(output_id).is_none());
        assert!(state.workspace_group_for_output(output_id).is_none());
        assert!(remove_dispatcher.test_has_queued_action::<ClientManagerAction>(|action| {
            matches!(action, ClientManagerAction::OutputRemoved { output_id: id } if *id == output_id)
        }));
        assert!(remove_dispatcher.test_has_queued_action::<ClientManagerAction>(|action| {
            matches!(action, ClientManagerAction::RegistryGlobalRemoved { .. })
        }));
    }

    #[test]
    fn virtual_output_rejects_invalid_size_duplicate_name_and_removing_physical_output() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();

        assert!(create_virtual_output(
            &mut state,
            &mut dispatcher,
            None,
            0,
            1080,
            60_000,
            None,
            None
        )
        .is_err());
        assert!(create_virtual_output(
            &mut state,
            &mut dispatcher,
            None,
            1920,
            -1,
            60_000,
            None,
            None
        )
        .is_err());
        assert!(create_virtual_output(
            &mut state,
            &mut dispatcher,
            None,
            16_385,
            1080,
            60_000,
            None,
            None
        )
        .is_err());
        assert!(create_virtual_output(
            &mut state,
            &mut dispatcher,
            Some("  ".into()),
            1920,
            1080,
            60_000,
            None,
            None
        )
        .is_err());

        create_virtual_output(
            &mut state,
            &mut dispatcher,
            Some("V1".into()),
            1280,
            720,
            60_000,
            None,
            None,
        )
        .unwrap();
        assert!(create_virtual_output(
            &mut state,
            &mut dispatcher,
            Some("V1".into()),
            1280,
            720,
            60_000,
            None,
            None,
        )
        .is_err());

        let physical_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(1usize)),
            1,
            0,
            0,
            1920,
            1080,
            "DP-1",
        ));
        assert!(state.outputs[physical_id].backend.drm_ref().is_some());
        assert!(remove_virtual_output(&mut state, &mut dispatcher, "DP-1").is_err());
        assert!(remove_virtual_output(&mut state, &mut dispatcher, "MISSING").is_err());
    }

    #[test]
    fn virtual_output_model_render_arms_timer_and_vblank_completes_frame() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let (output_id, _) = create_virtual_output(
            &mut state,
            &mut dispatcher,
            None,
            1920,
            1080,
            60_000,
            None,
            None,
        )
        .unwrap();

        let mut model = VirtualOutputModel::new(output_id);
        let mut render_dispatcher = Dispatcher::default();
        model
            .process(
                &mut state,
                VirtualOutputAction::RenderFrame { decision: test_clock_decision() },
                &mut render_dispatcher,
            )
            .unwrap();

        assert!(model.vblank_armed);
        assert!(model.read_ring_id.is_some());
        assert!(render_dispatcher.test_has_queued_action::<IoUringAction>(|action| {
            matches!(action, IoUringAction::Read { .. })
        }));
        assert!(render_dispatcher.test_has_queued_action::<OutputSchedulerAction>(|action| {
            matches!(
                action,
                OutputSchedulerAction::RenderAttempted { outcome: RenderAttemptOutcome::Started }
            )
        }));

        // A second render while vblank is armed reports PipelineBusy.
        let mut busy_dispatcher = Dispatcher::default();
        model
            .process(
                &mut state,
                VirtualOutputAction::RenderFrame { decision: test_clock_decision() },
                &mut busy_dispatcher,
            )
            .unwrap();
        assert!(busy_dispatcher.test_has_queued_action::<OutputSchedulerAction>(|action| {
            matches!(
                action,
                OutputSchedulerAction::RenderAttempted {
                    outcome: RenderAttemptOutcome::PipelineBusy
                }
            )
        }));

        // VblankFired disarms and reports FrameCompleted(Presented).
        let ring_id = model.read_ring_id.unwrap();
        let mut vblank_dispatcher = Dispatcher::default();
        model
            .process(
                &mut state,
                VirtualOutputAction::VblankFired { ring_id },
                &mut vblank_dispatcher,
            )
            .unwrap();
        assert!(!model.vblank_armed);
        assert!(model.read_ring_id.is_none());
        assert_eq!(model.frame_seq, 1);
        assert!(vblank_dispatcher.test_has_queued_action::<OutputSchedulerAction>(|action| {
            matches!(
                action,
                OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::Presented(sample))
                    if sample.sequence == 1
            )
        }));

        // Stop cancels any armed timer read.
        let mut second_render = Dispatcher::default();
        model
            .process(
                &mut state,
                VirtualOutputAction::RenderFrame { decision: test_clock_decision() },
                &mut second_render,
            )
            .unwrap();
        assert!(model.vblank_armed);
        let mut stop_dispatcher = Dispatcher::default();
        model
            .process(&mut state, VirtualOutputAction::Stop, &mut stop_dispatcher)
            .unwrap();
        assert!(!model.vblank_armed);
        assert!(stop_dispatcher.test_has_queued_action::<IoUringAction>(|action| {
            matches!(action, IoUringAction::Cancel { .. })
        }));
    }

    #[test]
    fn output_management_mode_disable_enable_works_on_virtual_output() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();

        let (v1, _) = create_virtual_output(
            &mut state,
            &mut dispatcher,
            Some("HEADLESS-1".into()),
            1920,
            1080,
            60_000,
            None,
            Some((0, 0)),
        )
        .unwrap();
        let (v2, _) = create_virtual_output(
            &mut state,
            &mut dispatcher,
            Some("HEADLESS-2".into()),
            1280,
            720,
            60_000,
            None,
            Some((1920, 0)),
        )
        .unwrap();

        // Change v2 mode to a custom resolution + scale + position.
        let requests = vec![
            HeadRequest {
                output_id: v1,
                enabled: true,
                settings: HeadSettings::default(),
            },
            HeadRequest {
                output_id: v2,
                enabled: true,
                settings: HeadSettings {
                    mode: Some(ModeRequest::Custom {
                        width: 2560,
                        height: 1440,
                        refresh_millihz: 120_000,
                    }),
                    position: Some((2000, 100)),
                    scale: Some(2.0),
                    ..Default::default()
                },
            },
        ];
        assert_eq!(
            apply_configuration(&mut state, &mut dispatcher, &requests, ApplyKind::Test),
            Ok(())
        );
        assert_eq!(
            apply_configuration(&mut state, &mut dispatcher, &requests, ApplyKind::Apply),
            Ok(())
        );
        let new_mode = OutputMode { width: 2560, height: 1440, refresh_millihz: 120_000 };
        assert_eq!(state.outputs[v2].current_mode, new_mode);
        assert!(state.outputs[v2].management.modes.contains(&new_mode));
        assert_eq!((state.outputs[v2].x, state.outputs[v2].y), (2000, 100));
        assert_eq!(state.outputs[v2].scale, FractionalScale::TWO);

        // Disable v2.
        let disable_req = vec![
            HeadRequest {
                output_id: v1,
                enabled: true,
                settings: HeadSettings::default(),
            },
            HeadRequest {
                output_id: v2,
                enabled: false,
                settings: HeadSettings::default(),
            },
        ];
        let mut disable_disp = Dispatcher::default();
        assert_eq!(
            apply_configuration(&mut state, &mut disable_disp, &disable_req, ApplyKind::Apply),
            Ok(())
        );
        assert!(!state.outputs[v2].enabled);
        assert!(state.outputs[v2].management.disabled);
        assert!(disable_disp.test_has_queued_action::<OutputSchedulerAction>(|action| {
            matches!(action, OutputSchedulerAction::Disarm)
        }));

        // Re-enable v2.
        let enable_req = vec![
            HeadRequest {
                output_id: v1,
                enabled: true,
                settings: HeadSettings::default(),
            },
            HeadRequest {
                output_id: v2,
                enabled: true,
                settings: HeadSettings::default(),
            },
        ];
        let mut enable_disp = Dispatcher::default();
        assert_eq!(
            apply_configuration(&mut state, &mut enable_disp, &enable_req, ApplyKind::Apply),
            Ok(())
        );
        assert!(state.outputs[v2].enabled);
        assert!(!state.outputs[v2].management.disabled);
        assert!(enable_disp.test_has_queued_action::<OutputSchedulerAction>(|action| {
            matches!(action, OutputSchedulerAction::Restored)
        }));
    }

    #[test]
    fn virtual_output_session_changed_and_sync_power_update_scheduler() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let (output_id, _) = create_virtual_output(
            &mut state,
            &mut dispatcher,
            None,
            1920,
            1080,
            60_000,
            None,
            None,
        )
        .unwrap();

        let mut model = VirtualOutputModel::new(output_id);
        let mut render_disp = Dispatcher::default();
        model
            .process(
                &mut state,
                VirtualOutputAction::RenderFrame { decision: test_clock_decision() },
                &mut render_disp,
            )
            .unwrap();
        assert!(model.vblank_armed);

        // VT switch away cancels armed timer.
        let mut away_disp = Dispatcher::default();
        model
            .process(
                &mut state,
                VirtualOutputAction::SessionChanged { active: false },
                &mut away_disp,
            )
            .unwrap();
        assert!(!model.vblank_armed);
        assert!(model.read_ring_id.is_none());
        assert!(away_disp.test_has_queued_action::<IoUringAction>(|action| {
            matches!(action, IoUringAction::Cancel { .. })
        }));

        // VT return while output is active dispatches Restored to OutputScheduler.
        let mut return_disp = Dispatcher::default();
        model
            .process(
                &mut state,
                VirtualOutputAction::SessionChanged { active: true },
                &mut return_disp,
            )
            .unwrap();
        assert!(return_disp.test_has_queued_action_for::<OutputSchedulerAction, _>(
            output_scheduler_id(output_id),
            |action| matches!(action, OutputSchedulerAction::Restored),
        ));

        // Re-arm timer, then power off -> SyncPower cancels timer and disarms scheduler.
        let mut rearm_disp = Dispatcher::default();
        model
            .process(
                &mut state,
                VirtualOutputAction::RenderFrame { decision: test_clock_decision() },
                &mut rearm_disp,
            )
            .unwrap();
        assert!(model.vblank_armed);

        state.outputs[output_id].powered = false;
        let mut off_disp = Dispatcher::default();
        model
            .process(&mut state, VirtualOutputAction::SyncPower, &mut off_disp)
            .unwrap();
        assert!(!model.vblank_armed);
        assert!(model.read_ring_id.is_none());
        assert!(off_disp.test_has_queued_action::<IoUringAction>(|action| {
            matches!(action, IoUringAction::Cancel { .. })
        }));
        assert!(off_disp.test_has_queued_action_for::<OutputSchedulerAction, _>(
            output_scheduler_id(output_id),
            |action| matches!(action, OutputSchedulerAction::Disarm),
        ));

        // VT return while powered off does not dispatch Restored.
        let mut inactive_return_disp = Dispatcher::default();
        model
            .process(
                &mut state,
                VirtualOutputAction::SessionChanged { active: true },
                &mut inactive_return_disp,
            )
            .unwrap();
        assert!(!inactive_return_disp.test_has_queued_action_for::<OutputSchedulerAction, _>(
            output_scheduler_id(output_id),
            |action| matches!(action, OutputSchedulerAction::Restored),
        ));

        // Power back on -> SyncPower dispatches Restored to OutputScheduler.
        state.outputs[output_id].powered = true;
        let mut on_disp = Dispatcher::default();
        model
            .process(&mut state, VirtualOutputAction::SyncPower, &mut on_disp)
            .unwrap();
        assert!(on_disp.test_has_queued_action_for::<OutputSchedulerAction, _>(
            output_scheduler_id(output_id),
            |action| matches!(action, OutputSchedulerAction::Restored),
        ));
    }

    #[test]
    fn virtual_output_ignores_stale_vblank_events() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let (output_id, _) = create_virtual_output(
            &mut state,
            &mut dispatcher,
            None,
            1920,
            1080,
            60_000,
            None,
            None,
        )
        .unwrap();

        let mut model = VirtualOutputModel::new(output_id);

        // Ignored when !vblank_armed.
        let mut unarmed_disp = Dispatcher::default();
        model
            .process(
                &mut state,
                VirtualOutputAction::VblankFired { ring_id: RingId::fresh() },
                &mut unarmed_disp,
            )
            .unwrap();
        assert_eq!(model.frame_seq, 0);
        assert!(!unarmed_disp.test_has_queued_action::<OutputSchedulerAction>(|action| {
            matches!(action, OutputSchedulerAction::FrameCompleted(_))
        }));

        // Arm vblank.
        let mut render_disp = Dispatcher::default();
        model
            .process(
                &mut state,
                VirtualOutputAction::RenderFrame { decision: test_clock_decision() },
                &mut render_disp,
            )
            .unwrap();
        let armed_ring_id = model.read_ring_id.unwrap();

        // Ignored when ring_id mismatches read_ring_id.
        let mut mismatch_disp = Dispatcher::default();
        model
            .process(
                &mut state,
                VirtualOutputAction::VblankFired { ring_id: RingId::fresh() },
                &mut mismatch_disp,
            )
            .unwrap();
        assert!(model.vblank_armed);
        assert_eq!(model.read_ring_id, Some(armed_ring_id));
        assert_eq!(model.frame_seq, 0);
        assert!(!mismatch_disp.test_has_queued_action::<OutputSchedulerAction>(|action| {
            matches!(action, OutputSchedulerAction::FrameCompleted(_))
        }));

        // Matching ring_id completes the frame.
        let mut match_disp = Dispatcher::default();
        model
            .process(
                &mut state,
                VirtualOutputAction::VblankFired { ring_id: armed_ring_id },
                &mut match_disp,
            )
            .unwrap();
        assert!(!model.vblank_armed);
        assert!(model.read_ring_id.is_none());
        assert_eq!(model.frame_seq, 1);
        assert!(match_disp.test_has_queued_action::<OutputSchedulerAction>(|action| {
            matches!(
                action,
                OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::Presented(sample))
                    if sample.sequence == 1
            )
        }));
    }
}
