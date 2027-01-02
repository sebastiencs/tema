use std::{
    collections::VecDeque,
    os::fd::{AsFd, AsRawFd},
    sync::OnceLock,
    time::{Duration, Instant},
};

fn frame_timing_log_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("TEMA_FRAME_TIMING")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
    })
}

use nix::sys::timerfd::{self, Expiration, TimerFd, TimerFlags, TimerSetTimeFlags};

use crate::{
    io_uring::{model::IoUringAction, ring::RingId},
    runner::{Dispatcher, Model, ModelAction, ModelInstanceId, Phase},
    state::{OutputId, State},
};

use super::{
    frame_clock::{
        ClockDisposition, FrameClock, FrameClockMode, FrameClockStateSnapshot, RequestFrameReason,
    },
    FrameCompletionOutcome,
};

const MIN_TIMER_ARM_DURATION: Duration = Duration::from_nanos(1);
const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(1);
const MIN_RETRY_BACKOFF_BASE: Duration = Duration::from_millis(8);
const FALLBACK_PIPELINE_WATCHDOG: Duration = Duration::from_secs(2);
pub const STARTUP_BACKGROUND_HOLD: Duration = Duration::from_millis(300);
/// Minimum presented frames within `DRR_SUSTAINED_FRAME_WINDOW` before passive
/// repaints count as active motion/video and reset/step-up DRR.
const DRR_SUSTAINED_FRAME_THRESHOLD: usize = 6;
/// Sliding window for sustained passive frame rate detection (~12 fps sustained).
const DRR_SUSTAINED_FRAME_WINDOW: Duration = Duration::from_millis(500);

fn reason_is_immediate_drr_activity(reason: RequestFrameReason) -> bool {
    matches!(
        reason,
        RequestFrameReason::Input | RequestFrameReason::Animation | RequestFrameReason::ModeChange
    )
}

fn one_shot_expiration(deadline: Instant, now: Instant) -> Expiration {
    Expiration::OneShot(
        deadline
            .saturating_duration_since(now)
            .max(MIN_TIMER_ARM_DURATION)
            .into(),
    )
}

fn retry_backoff_delay(nominal_interval: Duration, consecutive_discards: u32) -> Duration {
    let base = nominal_interval.max(MIN_RETRY_BACKOFF_BASE);
    let shift = consecutive_discards.saturating_sub(1).min(7);
    base.saturating_mul(1u32 << shift).min(MAX_RETRY_BACKOFF)
}

#[derive(Clone, Debug)]
pub struct OutputSchedulerSnapshot {
    pub clock: FrameClockStateSnapshot,
    pub blocked_on_pipeline: bool,
    pub flip_watchdog_deadline: Option<Instant>,
    pub render_dispatched: bool,
    pub session_active: bool,
    pub presented_frames: u64,
    pub discarded_frames: u64,
    pub watchdog_timeouts: u64,
    pub last_predicted_present: Option<Instant>,
    pub last_actual_present: Option<Instant>,
    pub last_present_error_ns: Option<i128>,
    pub mode_transition_count: u64,
    pub vrr_transition_count: u64,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, derive_more::From)]
pub struct OutputSchedulerId(u64);

impl ModelInstanceId for OutputSchedulerId {
    type Model = OutputScheduler;

    fn into_raw(self) -> u64 {
        self.0
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum ArmedTimer {
    Disarmed,
    Armed(Instant),
    Unknown,
}

#[derive(Debug)]
pub struct OutputScheduler {
    output_id: OutputId,
    clock: FrameClock,
    timer_fd: TimerFd,
    read_op_id: Option<RingId>,
    render_dispatched: bool,
    blocked_on_pipeline: bool,
    flip_watchdog_deadline: Option<Instant>,
    session_active: bool,
    /// Cleared on pause. A fresh frame waits until restore sets this again.
    restore_confirmed: bool,
    presented_frames: u64,
    discarded_frames: u64,
    consecutive_discards: u32,
    retry_backoff_until: Option<Instant>,
    startup_hold_until: Option<Instant>,
    animation_wakeup: Option<Instant>,
    drr_idle_deadline: Option<Instant>,
    underlay_idle_deadline: Option<Instant>,
    drr_stepped_down: bool,
    last_output_activity: Option<Instant>,
    drr_recent_presents: VecDeque<Instant>,
    armed_timer: ArmedTimer,
    #[cfg(test)]
    timer_updates: usize,
    watchdog_timeouts: u64,
    last_predicted_present: Option<Instant>,
    pending_paced_target_present: Option<Instant>,
    in_flight_paced_target_present: Option<Instant>,
    last_actual_present: Option<Instant>,
    last_present_error_ns: Option<i128>,
    mode_transition_count: u64,
    vrr_transition_count: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RenderAttemptOutcome {
    Started,
    /// The DRM output pipeline already has a flip in flight (`WaitingForFlip`).
    PipelineBusy,
    /// Session inactive, output unlit/powered off, missing CRTC, or commits stopped.
    OutputUnavailable,
}

#[derive(Debug)]
pub enum OutputSchedulerAction {
    Start,
    RequestFrame {
        reason: RequestFrameReason,
    },
    Arm,
    RenderAttempted {
        outcome: RenderAttemptOutcome,
    },
    ScheduleAnimation {
        delay_msec: Option<u32>,
    },
    PipelineBlocked {
        watchdog_deadline: Instant,
    },
    FrameCompleted(FrameCompletionOutcome),
    ModeUpdated,
    DrrPolicyChanged,
    NoteActivity,
    ArmUnderlayIdleCollapse {
        deadline: Instant,
    },
    CancelUnderlayIdleCollapse,
    SessionChanged {
        active: bool,
    },
    /// Cancel pending frame and watchdog work while a device pause is in progress.
    Disarm,
    /// The output's KMS state has been restored, so one fresh frame may be scheduled.
    Restored,
    Fired,
    Failed {
        error: std::io::Error,
    },
    Stop,
}

impl ModelAction for OutputSchedulerAction {
    fn phase(&self) -> usize {
        match self {
            Self::RequestFrame { .. } | Self::Fired => Phase::Present as usize,
            Self::Start
            | Self::Arm
            | Self::RenderAttempted { .. }
            | Self::ScheduleAnimation { .. }
            | Self::PipelineBlocked { .. }
            | Self::FrameCompleted(_)
            | Self::ModeUpdated
            | Self::DrrPolicyChanged
            | Self::NoteActivity
            | Self::ArmUnderlayIdleCollapse { .. }
            | Self::CancelUnderlayIdleCollapse
            | Self::SessionChanged { .. }
            | Self::Disarm
            | Self::Restored
            | Self::Failed { .. }
            | Self::Stop => Phase::EventHandling as usize,
        }
    }
}

pub fn output_scheduler_id(output_id: OutputId) -> OutputSchedulerId {
    OutputSchedulerId::from(output_id.as_u64())
}

impl OutputScheduler {
    pub fn new(output_id: OutputId) -> Self {
        let timer_fd = TimerFd::new(
            timerfd::ClockId::CLOCK_MONOTONIC,
            TimerFlags::TFD_CLOEXEC | TimerFlags::TFD_NONBLOCK,
        )
        .expect("failed to create output scheduler timerfd");
        Self {
            output_id,
            clock: FrameClock::new(),
            timer_fd,
            read_op_id: None,
            render_dispatched: false,
            blocked_on_pipeline: false,
            flip_watchdog_deadline: None,
            session_active: true,
            restore_confirmed: true,
            presented_frames: 0,
            discarded_frames: 0,
            consecutive_discards: 0,
            retry_backoff_until: None,
            startup_hold_until: None,
            animation_wakeup: None,
            drr_idle_deadline: None,
            underlay_idle_deadline: None,
            drr_stepped_down: false,
            last_output_activity: None,
            drr_recent_presents: VecDeque::with_capacity(DRR_SUSTAINED_FRAME_THRESHOLD),
            armed_timer: ArmedTimer::Disarmed,
            #[cfg(test)]
            timer_updates: 0,
            watchdog_timeouts: 0,
            last_predicted_present: None,
            pending_paced_target_present: None,
            in_flight_paced_target_present: None,
            last_actual_present: None,
            last_present_error_ns: None,
            mode_transition_count: 0,
            vrr_transition_count: 0,
        }
    }

    pub fn with_startup_hold(mut self, until: Option<Instant>) -> Self {
        self.startup_hold_until = until;
        self
    }

    fn snapshot(&self) -> OutputSchedulerSnapshot {
        OutputSchedulerSnapshot {
            clock: self.clock.snapshot(),
            blocked_on_pipeline: self.blocked_on_pipeline,
            flip_watchdog_deadline: self.flip_watchdog_deadline,
            render_dispatched: self.render_dispatched,
            session_active: self.session_active,
            presented_frames: self.presented_frames,
            discarded_frames: self.discarded_frames,
            watchdog_timeouts: self.watchdog_timeouts,
            last_predicted_present: self.last_predicted_present,
            last_actual_present: self.last_actual_present,
            last_present_error_ns: self.last_present_error_ns,
            mode_transition_count: self.mode_transition_count,
            vrr_transition_count: self.vrr_transition_count,
        }
    }

    fn persist_snapshot(&self, state: &mut State) {
        state
            .frame_scheduler
            .insert(self.output_id, self.snapshot());
    }

    fn sync_mode_from_state(&mut self, state: &State) {
        let previous_mode = self.clock.mode();
        let previous_refresh_is_constant = self.clock.refresh_is_constant();
        let previous_refresh_millihz = self.clock.snapshot().nominal_refresh_millihz;
        if !self.session_active || !state.session_active {
            self.clock.update_mode(FrameClockMode::Passive, 60_000);
            self.clock.set_tearing(false);
            if self.clock.mode() != previous_mode
                || self.clock.snapshot().nominal_refresh_millihz != previous_refresh_millihz
            {
                self.pending_paced_target_present = None;
                self.in_flight_paced_target_present = None;
            }
            if previous_mode != FrameClockMode::Passive {
                self.mode_transition_count = self.mode_transition_count.saturating_add(1);
                log::debug!(
                    "output scheduler {:?}: mode transition {:?} -> Passive",
                    self.output_id,
                    previous_mode
                );
            }
            return;
        }
        let (nominal_refresh_millihz, vrr_capable, vrr_policy_enabled, vrr_range) = state
            .outputs
            .try_get(self.output_id)
            .map(|output| {
                (
                    output.effective_refresh_millihz().max(0) as u32,
                    output.vrr_capable,
                    output.vrr_policy_enabled,
                    output.vrr_range,
                )
            })
            .unwrap_or((60_000, false, false, None));
        let vrr_policy_enabled = vrr_policy_enabled && state.output_vrr_allowed(self.output_id);
        let mode = if nominal_refresh_millihz == 0 {
            FrameClockMode::Passive
        } else if vrr_capable && vrr_policy_enabled && vrr_range.is_some() {
            FrameClockMode::Variable
        } else {
            FrameClockMode::Fixed
        };
        self.clock.update_mode(mode, nominal_refresh_millihz);
        if self.clock.mode() != previous_mode
            || self.clock.snapshot().nominal_refresh_millihz != previous_refresh_millihz
        {
            self.pending_paced_target_present = None;
            self.in_flight_paced_target_present = None;
        }
        self.clock
            .update_vrr_state(vrr_range, vrr_capable && vrr_policy_enabled && vrr_range.is_some());
        let tearing = state
            .outputs
            .try_get(self.output_id)
            .is_some_and(|output| output.tearing_active)
            || state.output_tearing_candidate(self.output_id).is_some();
        self.clock.set_tearing(tearing);
        if previous_mode != mode || previous_refresh_is_constant != self.clock.refresh_is_constant()
        {
            if previous_mode != mode {
                self.mode_transition_count = self.mode_transition_count.saturating_add(1);
            }
            if previous_refresh_is_constant != self.clock.refresh_is_constant() {
                self.vrr_transition_count = self.vrr_transition_count.saturating_add(1);
            }
            log::debug!(
                "output scheduler {:?}: mode transition {:?} -> {:?}, refresh_constant={} nominal_refresh_millihz={}",
                self.output_id,
                previous_mode,
                mode,
                self.clock.refresh_is_constant(),
                nominal_refresh_millihz
            );
        }
    }

    fn set_drr_stepped_down(&mut self, state: &mut State, stepped_down: bool) {
        self.drr_stepped_down = stepped_down;
        if let Some(output) = state.outputs.try_get_mut(self.output_id) {
            output.drr_stepped_down = stepped_down;
        }
    }

    fn note_drr_activity(&mut self, state: &mut State, dispatcher: &mut Dispatcher, now: Instant) {
        self.last_output_activity = Some(now);
        let was_stepped_down = self.drr_stepped_down;
        if was_stepped_down {
            self.set_drr_stepped_down(state, false);
            crate::drm::dispatch_output_drr_step_up(state, self.output_id, dispatcher);
        }
        if !self.session_active || !state.output_drr_eligible(self.output_id) {
            self.drr_idle_deadline = None;
        } else if was_stepped_down || self.drr_idle_deadline.is_none_or(|d| d <= now) {
            self.drr_idle_deadline =
                Some(now + Duration::from_millis(u64::from(state.config.general.drr_idle_ms)));
        }
    }

    fn ensure_drr_idle_armed(
        &mut self,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        now: Instant,
    ) {
        if !self.session_active || !state.output_drr_eligible(self.output_id) {
            self.drr_idle_deadline = None;
            if self.drr_stepped_down {
                self.set_drr_stepped_down(state, false);
                crate::drm::dispatch_output_drr_step_up(state, self.output_id, dispatcher);
            }
        } else if !self.drr_stepped_down && self.drr_idle_deadline.is_none() {
            self.drr_idle_deadline =
                Some(now + Duration::from_millis(u64::from(state.config.general.drr_idle_ms)));
        }
    }

    fn record_passive_present(
        &mut self,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        now: Instant,
    ) {
        self.ensure_drr_idle_armed(state, dispatcher, now);
        if let Some(cutoff) = now.checked_sub(DRR_SUSTAINED_FRAME_WINDOW) {
            while self
                .drr_recent_presents
                .front()
                .is_some_and(|&t| t < cutoff)
            {
                self.drr_recent_presents.pop_front();
            }
        }
        self.drr_recent_presents.push_back(now);
        while self.drr_recent_presents.len() > DRR_SUSTAINED_FRAME_THRESHOLD {
            self.drr_recent_presents.pop_front();
        }
        if self.drr_recent_presents.len() >= DRR_SUSTAINED_FRAME_THRESHOLD {
            self.note_drr_activity(state, dispatcher, now);
        }
    }

    fn on_drr_policy_changed(&mut self, state: &mut State, dispatcher: &mut Dispatcher) {
        self.ensure_drr_idle_armed(state, dispatcher, Instant::now());
        self.arm_from_clock(dispatcher);
    }

    fn request_frame(
        &mut self,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        reason: RequestFrameReason,
    ) {
        let now = Instant::now();
        if reason_is_immediate_drr_activity(reason) {
            self.note_drr_activity(state, dispatcher, now);
        } else {
            self.ensure_drr_idle_armed(state, dispatcher, now);
        }
        self.sync_mode_from_state(state);
        if reason != RequestFrameReason::CursorOnly {
            state.mark_output_scene_dirty(self.output_id);
        }
        self.clock.request_frame(reason);
        self.try_dispatch_render(state, dispatcher);
        self.arm_from_clock(dispatcher);
    }

    fn schedule_animation(
        &mut self,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        delay_msec: Option<u32>,
    ) {
        if !self.session_active {
            return;
        }
        let Some(delay_msec) = delay_msec else {
            return;
        };
        self.note_drr_activity(state, dispatcher, Instant::now());
        self.sync_mode_from_state(state);
        let delay = Duration::from_millis(u64::from(delay_msec).max(1));
        let wakeup = Instant::now() + delay;
        self.animation_wakeup = Some(
            self.animation_wakeup
                .map_or(wakeup, |prev| prev.min(wakeup)),
        );
        self.arm_from_clock(dispatcher);
    }

    fn arm_from_clock(&mut self, dispatcher: &mut Dispatcher) {
        let target = if self.render_dispatched {
            None
        } else if self.blocked_on_pipeline {
            self.flip_watchdog_deadline
        } else if !self.session_active {
            None
        } else {
            let now = Instant::now();
            if self.retry_backoff_until.is_some_and(|until| now >= until) {
                self.retry_backoff_until = None;
            }
            if self.startup_hold_until.is_some_and(|until| now >= until) {
                self.startup_hold_until = None;
            }
            if let Some(until) = self.retry_backoff_until {
                Some(until)
            } else if let Some(until) = self.startup_hold_until {
                Some(until)
            } else {
                let next_deadline = match (self.clock.next_deadline(), self.animation_wakeup) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                if !self.clock.pending_work() && self.animation_wakeup.is_none() {
                    [next_deadline, self.drr_idle_deadline, self.underlay_idle_deadline]
                        .into_iter()
                        .flatten()
                        .min()
                } else {
                    next_deadline
                }
            }
        };
        if let Err(error) = self.set_expiration(target) {
            log::warn!("failed to arm output scheduler timer: {:?}", error);
        }
        if target.is_some() {
            self.dispatch_read(dispatcher);
        }
    }

    fn disarm_clock(&mut self, state: &mut State) {
        self.session_active = false;
        self.restore_confirmed = false;
        self.blocked_on_pipeline = false;
        self.flip_watchdog_deadline = None;
        self.consecutive_discards = 0;
        self.retry_backoff_until = None;
        self.startup_hold_until = None;
        self.animation_wakeup = None;
        self.drr_idle_deadline = None;
        self.underlay_idle_deadline = None;
        self.drr_recent_presents.clear();
        self.set_drr_stepped_down(state, false);
        if let Some(out) = state.outputs.try_get_mut(self.output_id) {
            out.drr_refresh_millihz = None;
        }
        self.clock.update_mode(FrameClockMode::Passive, 60_000);
        self.pending_paced_target_present = None;
        self.in_flight_paced_target_present = None;
        let _ = self.set_expiration(None);
    }

    /// One ModeChange after both the session and this output's KMS restore are ready.
    fn maybe_resume_after_restore(&mut self, state: &mut State, dispatcher: &mut Dispatcher) {
        if dispatcher.shutdown_requested()
            || !self.restore_confirmed
            || !state.session_active
            || self.session_active
            || !state.output_is_active(self.output_id)
        {
            return;
        }
        self.session_active = true;
        self.blocked_on_pipeline = false;
        self.flip_watchdog_deadline = None;
        self.sync_mode_from_state(state);
        self.ensure_drr_idle_armed(state, dispatcher, Instant::now());
        state.mark_output_scene_dirty(self.output_id);
        self.clock.request_frame(RequestFrameReason::ModeChange);
        self.try_dispatch_render(state, dispatcher);
        self.arm_from_clock(dispatcher);
    }

    fn try_dispatch_render(&mut self, state: &State, dispatcher: &mut Dispatcher) {
        if self
            .retry_backoff_until
            .is_some_and(|until| Instant::now() >= until)
        {
            self.retry_backoff_until = None;
        }
        if self.startup_hold_until.is_some_and(|until| {
            Instant::now() >= until || state.output_has_mapped_background_layer(self.output_id)
        }) {
            self.startup_hold_until = None;
        }
        if !self.session_active
            || self.render_dispatched
            || self.blocked_on_pipeline
            || self.retry_backoff_until.is_some()
            || self.startup_hold_until.is_some()
            || !self.clock.pending_work()
        {
            return;
        }
        let decision = self.clock.decide(Instant::now());
        match decision.disposition {
            ClockDisposition::RenderNow | ClockDisposition::MissedTarget => {
                if crate::logger::ENABLE_NOISY_LOG {
                    log::debug!(
                        "output scheduler {:?}: dispatch render mode={:?} target_present={:?} latest_render_start={:?} disposition={:?}",
                        self.output_id,
                        decision.mode,
                        decision.target_present,
                        decision.latest_render_start,
                        decision.disposition
                    );
                }
                self.render_dispatched = true;
                self.last_predicted_present = decision.target_present;
                self.pending_paced_target_present = (decision.disposition
                    == ClockDisposition::RenderNow
                    && self.clock.target_is_vblank_paced())
                .then_some(decision.target_present)
                .flatten();
                crate::drm::dispatch_output_render_frame(
                    state,
                    self.output_id,
                    decision,
                    dispatcher,
                );
            }
            ClockDisposition::WaitUntil(_) | ClockDisposition::Skip => {}
        }
    }

    fn on_render_attempted(&mut self, dispatcher: &mut Dispatcher, outcome: RenderAttemptOutcome) {
        self.render_dispatched = false;
        match outcome {
            RenderAttemptOutcome::Started => {
                self.blocked_on_pipeline = false;
                self.flip_watchdog_deadline = None;
                self.in_flight_paced_target_present = self.pending_paced_target_present.take();
                self.clock.consume_pending_work();
                self.arm_from_clock(dispatcher);
            }
            RenderAttemptOutcome::PipelineBusy => {
                self.pending_paced_target_present = None;
                self.blocked_on_pipeline = true;
                if self.flip_watchdog_deadline.is_none() {
                    self.flip_watchdog_deadline = Some(Instant::now() + FALLBACK_PIPELINE_WATCHDOG);
                }
                self.arm_from_clock(dispatcher);
            }
            RenderAttemptOutcome::OutputUnavailable => {
                self.pending_paced_target_present = None;
                // Do NOT set blocked_on_pipeline = true when no flip is in flight, and
                // unconditionally disarm timerfd so pending_work cannot spin at 1ns while
                // waiting for Restored / ModeUpdated / Arm / RequestFrame.
                let _ = self.set_expiration(None);
            }
        }
    }

    fn on_pipeline_blocked(&mut self, dispatcher: &mut Dispatcher, watchdog_deadline: Instant) {
        self.render_dispatched = false;
        self.pending_paced_target_present = None;
        self.blocked_on_pipeline = true;
        self.flip_watchdog_deadline = Some(watchdog_deadline);
        self.arm_from_clock(dispatcher);
    }

    fn on_frame_completed(
        &mut self,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        outcome: FrameCompletionOutcome,
    ) {
        self.sync_mode_from_state(state);
        self.blocked_on_pipeline = false;
        self.flip_watchdog_deadline = None;
        match outcome {
            FrameCompletionOutcome::Presented(sample) => {
                self.consecutive_discards = 0;
                self.retry_backoff_until = None;
                self.presented_frames = self.presented_frames.saturating_add(1);
                let prev_present = self.last_actual_present;
                self.last_actual_present = Some(sample.present_time);
                self.last_present_error_ns = self.last_predicted_present.map(|predicted| {
                    if sample.present_time >= predicted {
                        sample.present_time.duration_since(predicted).as_nanos() as i128
                    } else {
                        -(predicted.duration_since(sample.present_time).as_nanos() as i128)
                    }
                });
                if frame_timing_log_enabled() {
                    let dt_us = prev_present
                        .map(|prev| {
                            sample
                                .present_time
                                .saturating_duration_since(prev)
                                .as_micros()
                        })
                        .unwrap_or(0);
                    let snap = self.clock.snapshot();
                    let err_us = self.last_present_error_ns.map(|ns| ns / 1000);
                    if let Some(timing) = sample.timing {
                        log::info!(
                            "frame_timing {:?}: seq={} dt_us={} err_us={:?} path={:?} scene_us={} render_us={} commit_us={} submit_to_present_us={:?} budgets_us=({},{}) safety_us={} mode={:?} vrr={}",
                            self.output_id,
                            sample.sequence,
                            dt_us,
                            err_us,
                            timing.path,
                            timing.scene_build_duration.as_micros(),
                            timing.render_submit_duration.as_micros(),
                            timing.commit_duration.as_micros(),
                            timing.submit_to_present.map(|d| d.as_micros()),
                            snap.render_budget.as_micros(),
                            snap.submit_budget.as_micros(),
                            snap.safety_margin.as_micros(),
                            snap.mode,
                            snap.vrr_enabled,
                        );
                    } else {
                        log::info!(
                            "frame_timing {:?}: seq={} dt_us={} err_us={:?} timing=none budgets_us=({},{}) safety_us={} mode={:?} vrr={}",
                            self.output_id,
                            sample.sequence,
                            dt_us,
                            err_us,
                            snap.render_budget.as_micros(),
                            snap.submit_budget.as_micros(),
                            snap.safety_margin.as_micros(),
                            snap.mode,
                            snap.vrr_enabled,
                        );
                    }
                }
                if crate::logger::ENABLE_NOISY_LOG {
                    log::debug!(
                        "output scheduler {:?}: presented sequence={} refresh_constant={} total_presented={} present_error_ns={:?} render_budget_us={} submit_budget_us={} safety_margin_us={}",
                        self.output_id,
                        sample.sequence,
                        sample.flags.refresh_is_constant,
                        self.presented_frames,
                        self.last_present_error_ns,
                        self.clock.snapshot().render_budget.as_micros(),
                        self.clock.snapshot().submit_budget.as_micros(),
                        self.clock.snapshot().safety_margin.as_micros(),
                    );
                }
                if let Some(paced_target) = self.in_flight_paced_target_present.take() {
                    self.clock.observe_paced_present(paced_target, &sample);
                }
                self.clock.notify_presented(sample);
                self.record_passive_present(state, dispatcher, Instant::now());
            }
            FrameCompletionOutcome::MissedTarget => {
                self.in_flight_paced_target_present = None;
                self.clock.note_missed_frame();
            }
            FrameCompletionOutcome::Discarded => {
                self.in_flight_paced_target_present = None;
                self.discarded_frames = self.discarded_frames.saturating_add(1);
                self.consecutive_discards = self.consecutive_discards.saturating_add(1);
                if self.session_active {
                    let delay = retry_backoff_delay(
                        self.clock.nominal_interval(),
                        self.consecutive_discards,
                    );
                    self.retry_backoff_until = Some(Instant::now() + delay);
                    state.mark_output_scene_dirty(self.output_id);
                    self.clock
                        .request_frame(RequestFrameReason::RetryAfterPresent);
                }
            }
            FrameCompletionOutcome::NoPresent => {
                self.in_flight_paced_target_present = None;
                self.consecutive_discards = 0;
                self.retry_backoff_until = None;
                self.clock.notify_no_present(Instant::now());
            }
        }
        let sample_at = Some(self.clock.predict_next_present(Instant::now()));
        dispatcher.dispatch(crate::drm::VisualAnimationPumpAction::KickOutput {
            output_id: self.output_id,
            sample_at,
        });
        self.try_dispatch_render(state, dispatcher);
        self.arm_from_clock(dispatcher);
    }

    fn dispatch_read(&mut self, dispatcher: &mut Dispatcher) {
        if self.read_op_id.is_some() {
            return;
        }
        let read_op_id = RingId::fresh();
        self.read_op_id = Some(read_op_id);
        dispatcher.dispatch(IoUringAction::Read {
            id: Some(read_op_id),
            fd: self.timer_fd.as_fd().as_raw_fd(),
            offset: 0,
            length: std::mem::size_of::<u64>(),
            dispatch_to: crate::runner::Redispatcher::to_instance(
                output_scheduler_id(self.output_id),
                |result| match result {
                    Ok(_) => OutputSchedulerAction::Fired,
                    Err(error) => OutputSchedulerAction::Failed { error },
                },
            ),
        });
    }

    fn set_expiration(&mut self, expiration: Option<Instant>) -> std::io::Result<()> {
        match (self.armed_timer, expiration) {
            (ArmedTimer::Disarmed, None) => return Ok(()),
            (ArmedTimer::Armed(armed), Some(target)) if armed == target => return Ok(()),
            _ => {}
        }
        let result = match expiration {
            Some(deadline) => self
                .timer_fd
                .set(one_shot_expiration(deadline, Instant::now()), TimerSetTimeFlags::empty())
                .map_err(std::io::Error::other),
            None => self.timer_fd.unset().map_err(std::io::Error::other),
        };
        match result {
            Ok(()) => {
                #[cfg(test)]
                {
                    self.timer_updates += 1;
                }
                self.armed_timer = match expiration {
                    Some(deadline) => ArmedTimer::Armed(deadline),
                    None => ArmedTimer::Disarmed,
                };
                Ok(())
            }
            Err(error) => {
                self.armed_timer = ArmedTimer::Unknown;
                Err(error)
            }
        }
    }
}

impl Model for OutputScheduler {
    type State = State;
    type Action = OutputSchedulerAction;

    const START: Option<Self::Action> = Some(OutputSchedulerAction::Start);
    const STOP: Option<Self::Action> = Some(OutputSchedulerAction::Stop);

    fn process(
        &mut self,
        state: &mut State,
        action: Self::Action,
        dispatcher: &mut Dispatcher,
    ) -> std::result::Result<(), crate::runner::ModelFailure> {
        match action {
            OutputSchedulerAction::Start => {
                self.sync_mode_from_state(state);
                self.ensure_drr_idle_armed(state, dispatcher, Instant::now());
                self.arm_from_clock(dispatcher);
                self.dispatch_read(dispatcher);
            }
            OutputSchedulerAction::RequestFrame { reason } => {
                self.request_frame(state, dispatcher, reason);
            }
            OutputSchedulerAction::Arm | OutputSchedulerAction::ModeUpdated => {
                self.sync_mode_from_state(state);
                self.try_dispatch_render(state, dispatcher);
                self.arm_from_clock(dispatcher);
            }
            OutputSchedulerAction::DrrPolicyChanged => {
                self.on_drr_policy_changed(state, dispatcher);
            }
            OutputSchedulerAction::NoteActivity => {
                self.note_drr_activity(state, dispatcher, Instant::now());
                self.arm_from_clock(dispatcher);
            }
            OutputSchedulerAction::ArmUnderlayIdleCollapse { deadline } => {
                if self.session_active {
                    self.underlay_idle_deadline = Some(deadline);
                    self.arm_from_clock(dispatcher);
                }
            }
            OutputSchedulerAction::CancelUnderlayIdleCollapse => {
                if self.underlay_idle_deadline.take().is_some() {
                    self.arm_from_clock(dispatcher);
                }
            }
            OutputSchedulerAction::RenderAttempted { outcome } => {
                self.on_render_attempted(dispatcher, outcome);
            }
            OutputSchedulerAction::ScheduleAnimation { delay_msec } => {
                self.schedule_animation(state, dispatcher, delay_msec);
            }
            OutputSchedulerAction::PipelineBlocked { watchdog_deadline } => {
                self.on_pipeline_blocked(dispatcher, watchdog_deadline);
            }
            OutputSchedulerAction::FrameCompleted(outcome) => {
                self.on_frame_completed(state, dispatcher, outcome);
            }
            OutputSchedulerAction::SessionChanged { active } => {
                crate::drm::dispatch_output_session_changed(
                    state,
                    self.output_id,
                    active,
                    dispatcher,
                );
                if active {
                    self.maybe_resume_after_restore(state, dispatcher);
                } else {
                    self.disarm_clock(state);
                }
            }
            OutputSchedulerAction::Restored => {
                self.consecutive_discards = 0;
                self.retry_backoff_until = None;
                self.restore_confirmed = true;
                if !self.session_active {
                    self.maybe_resume_after_restore(state, dispatcher);
                } else {
                    let waiting_for_flip = state.output_is_waiting_for_flip(self.output_id);
                    let cleared_stale_block = self.blocked_on_pipeline && !waiting_for_flip;
                    if cleared_stale_block {
                        self.blocked_on_pipeline = false;
                        self.flip_watchdog_deadline = None;
                        self.in_flight_paced_target_present = None;
                    }
                    if !dispatcher.shutdown_requested()
                        && state.session_active
                        && state.output_is_active(self.output_id)
                        && (cleared_stale_block || self.clock.pending_work())
                    {
                        self.sync_mode_from_state(state);
                        self.try_dispatch_render(state, dispatcher);
                        self.arm_from_clock(dispatcher);
                    }
                }
            }
            OutputSchedulerAction::Disarm => self.disarm_clock(state),
            OutputSchedulerAction::Fired => {
                self.read_op_id = None;
                self.armed_timer = ArmedTimer::Unknown;
                let now = Instant::now();
                if self.blocked_on_pipeline
                    && self
                        .flip_watchdog_deadline
                        .is_some_and(|deadline| now >= deadline)
                {
                    self.watchdog_timeouts = self.watchdog_timeouts.saturating_add(1);
                    log::warn!(
                        "output scheduler {:?}: flip watchdog timeout count={}",
                        self.output_id,
                        self.watchdog_timeouts
                    );
                    crate::drm::dispatch_output_flip_watchdog(state, self.output_id, dispatcher);
                } else {
                    if self.retry_backoff_until.is_some_and(|until| now >= until) {
                        self.retry_backoff_until = None;
                    }
                    if self.animation_wakeup.is_some_and(|at| now >= at) {
                        self.animation_wakeup = None;
                        state.mark_output_scene_dirty(self.output_id);
                        self.clock.request_frame(RequestFrameReason::Animation);
                    }
                    if self.drr_idle_deadline.is_some_and(|d| now >= d) {
                        if !state.output_drr_eligible(self.output_id) || self.drr_stepped_down {
                            self.drr_idle_deadline = None;
                        } else if !self.clock.pending_work()
                            && !self.blocked_on_pipeline
                            && self.animation_wakeup.is_none()
                        {
                            self.drr_idle_deadline = None;
                            let drr_idle =
                                Duration::from_millis(u64::from(state.config.general.drr_idle_ms));
                            let latest = state
                                .last_input_activity
                                .into_iter()
                                .chain(self.last_output_activity)
                                .max();
                            if let Some(defer_until) =
                                latest.map(|t| t + drr_idle).filter(|&until| until > now)
                            {
                                self.drr_idle_deadline = Some(defer_until);
                            } else {
                                self.drr_recent_presents.clear();
                                self.set_drr_stepped_down(state, true);
                                crate::drm::dispatch_output_drr_step_down(
                                    state,
                                    self.output_id,
                                    dispatcher,
                                );
                            }
                        }
                    }
                    if self.underlay_idle_deadline.is_some_and(|d| now >= d)
                        && !self.clock.pending_work()
                        && !self.blocked_on_pipeline
                        && self.animation_wakeup.is_none()
                    {
                        self.underlay_idle_deadline = None;
                        crate::drm::dispatch_output_underlay_collapse(
                            state,
                            self.output_id,
                            dispatcher,
                        );
                    }
                    self.try_dispatch_render(state, dispatcher);
                    self.arm_from_clock(dispatcher);
                }
            }
            OutputSchedulerAction::Failed { error } => {
                self.read_op_id = None;
                log::warn!("output scheduler timer read failed: {:?}", error);
                self.dispatch_read(dispatcher);
            }
            OutputSchedulerAction::Stop => {
                self.animation_wakeup = None;
                self.drr_idle_deadline = None;
                self.underlay_idle_deadline = None;
                self.drr_recent_presents.clear();
                self.set_drr_stepped_down(state, false);
                let _ = self.set_expiration(None);
                if let Some(read_op_id) = self.read_op_id.take() {
                    dispatcher.dispatch(IoUringAction::Cancel { target: read_op_id });
                }
                state.frame_scheduler.remove(&self.output_id);
                return Ok(());
            }
        }
        self.persist_snapshot(state);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            drm::DrmAction,
            runner::Dispatcher,
            state::{BackendOutputRef, DrmId},
            test_support::{state_for_tests, test_output},
        },
    };

    #[test]
    fn vrr_capable_output_dispatches_variable_mode_render() {
        let mut state = state_for_tests();
        state.config.general.vrr = crate::config::VrrMode::On;
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "test-output",
        ));
        {
            let output = state.outputs.try_get_mut(output_id).unwrap();
            output.vrr_capable = true;
            output.vrr_policy_enabled = true;
            output.vrr_enabled = true;
            output.vrr_range = Some(crate::scheduler::frame_clock::VrrRange {
                min_refresh_millihz: 48_000,
                max_refresh_millihz: 60_000,
            });
        }

        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Input },
                &mut dispatcher,
            )
            .unwrap();

        assert!(dispatcher.test_has_queued_action_for::<DrmAction, _>(output_id, |action| {
            matches!(
                action,
                DrmAction::RenderFrame { decision }
                    if decision.mode == FrameClockMode::Variable
            )
        }));
        let snapshot = state.frame_scheduler.get(&output_id).expect("snapshot");
        assert_eq!(
            snapshot.clock.vrr,
            Some(crate::scheduler::frame_clock::VrrRange {
                min_refresh_millihz: 48_000,
                max_refresh_millihz: 60_000,
            })
        );
    }

    fn capable_vrr_output(state: &mut State) -> OutputId {
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "test-output",
        ));
        let output = state.outputs.try_get_mut(output_id).unwrap();
        output.vrr_capable = true;
        output.vrr_policy_enabled = true;
        output.vrr_enabled = true;
        output.vrr_range = Some(crate::scheduler::frame_clock::VrrRange {
            min_refresh_millihz: 48_000,
            max_refresh_millihz: 60_000,
        });
        output_id
    }

    fn request_frame_mode(state: &mut State, output_id: OutputId) -> FrameClockMode {
        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();
        scheduler
            .process(
                state,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Input },
                &mut dispatcher,
            )
            .unwrap();
        let mut mode = None;
        dispatcher.test_matching_actions_for::<DrmAction, _>(output_id, |action| {
            if let DrmAction::RenderFrame { decision } = action {
                mode = Some(decision.mode);
            }
        });
        mode.expect("a render decision")
    }

    #[test]
    fn vrr_off_dispatches_fixed_mode_render() {
        let mut state = state_for_tests();
        let output_id = capable_vrr_output(&mut state);
        state.config.general.vrr = crate::config::VrrMode::Off;
        assert_eq!(request_frame_mode(&mut state, output_id), FrameClockMode::Fixed);
    }

    #[test]
    fn vrr_auto_turns_variable_for_a_fullscreen_game() {
        use crate::{
            clients::ClientId,
            protocol_generated::WlSurfaceId,
            test_support::{make_fullscreen_root, test_client_and_dispatcher},
            wayland_objects::{wl_surface::WlSurface, wp_content_type_v1::ContentType},
        };
        let mut state = state_for_tests();
        let output_id = capable_vrr_output(&mut state);
        state.config.general.vrr = crate::config::VrrMode::Auto;
        assert_eq!(request_frame_mode(&mut state, output_id), FrameClockMode::Fixed);

        let (mut client, _) = test_client_and_dispatcher(1);
        let (root, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(41), ClientId::from_raw(1), 6),
        );
        make_fullscreen_root(&mut state, root);
        root.ref_mut(&mut state)
            .test_set_committed_content_type(ContentType::Game);
        assert_eq!(request_frame_mode(&mut state, output_id), FrameClockMode::Variable);
    }

    #[test]
    fn non_vrr_output_dispatches_fixed_mode_render() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "test-output",
        ));

        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Input },
                &mut dispatcher,
            )
            .unwrap();

        assert!(dispatcher.test_has_queued_action_for::<DrmAction, _>(output_id, |action| {
            matches!(
                action,
                DrmAction::RenderFrame { decision }
                    if decision.mode == FrameClockMode::Fixed
            )
        }));
    }

    #[test]
    fn blocked_pipeline_arms_flip_watchdog() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "test-output",
        ));

        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::PipelineBlocked {
                    watchdog_deadline: Instant::now() - Duration::from_millis(1),
                },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(&mut state, OutputSchedulerAction::Fired, &mut dispatcher)
            .unwrap();

        assert!(dispatcher.test_has_queued_action_for::<DrmAction, _>(output_id, |action| {
            matches!(action, DrmAction::FlipWatchdog)
        }));
    }

    #[test]
    fn request_while_pipeline_blocked_keeps_work_queued_without_redispatch() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "test-output",
        ));

        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();
        let watchdog_deadline = Instant::now() + Duration::from_millis(10);
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::PipelineBlocked { watchdog_deadline },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage },
                &mut dispatcher,
            )
            .unwrap();

        assert!(!dispatcher.test_has_queued_action_for::<DrmAction, _>(output_id, |action| {
            matches!(action, DrmAction::RenderFrame { .. })
        }));
        let snapshot = state.frame_scheduler.get(&output_id).expect("snapshot");
        assert!(snapshot.blocked_on_pipeline);
        assert!(snapshot.clock.pending_work);
        assert_eq!(snapshot.flip_watchdog_deadline, Some(watchdog_deadline));
    }

    #[test]
    fn scheduler_persists_debug_snapshot_into_state() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "test-output",
        ));
        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();

        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage },
                &mut dispatcher,
            )
            .unwrap();

        let snapshot = state.frame_scheduler.get(&output_id).expect("snapshot");
        assert!(snapshot.clock.pending_work);
        assert_eq!(snapshot.clock.mode, FrameClockMode::Fixed);
    }

    #[test]
    fn disarm_drops_pending_schedule_work() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "test-output",
        ));
        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage },
                &mut dispatcher,
            )
            .unwrap();
        scheduler.blocked_on_pipeline = true;
        scheduler.flip_watchdog_deadline = Some(std::time::Instant::now());
        scheduler
            .process(&mut state, OutputSchedulerAction::Disarm, &mut dispatcher)
            .unwrap();
        assert!(!scheduler.session_active);
        assert!(!scheduler.blocked_on_pipeline);
        assert!(scheduler.flip_watchdog_deadline.is_none());
        assert_eq!(scheduler.clock.mode(), FrameClockMode::Passive);
    }

    fn render_frames(dispatcher: &Dispatcher) -> usize {
        dispatcher.test_count_queued_action(|action: &DrmAction| {
            matches!(action, DrmAction::RenderFrame { .. })
        })
    }

    #[test]
    fn a_restore_leaves_a_powered_off_output_disarmed() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "test-output",
        ));
        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();
        scheduler
            .process(&mut state, OutputSchedulerAction::Disarm, &mut dispatcher)
            .unwrap();
        state.session_active = true;
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::SessionChanged { active: true },
                &mut dispatcher,
            )
            .unwrap();

        state.outputs.get_mut(output_id).powered = false;
        scheduler
            .process(&mut state, OutputSchedulerAction::Restored, &mut dispatcher)
            .unwrap();
        assert!(!scheduler.session_active);
        assert_eq!(render_frames(&dispatcher), 0);

        state.outputs.get_mut(output_id).powered = true;
        scheduler
            .process(&mut state, OutputSchedulerAction::Restored, &mut dispatcher)
            .unwrap();
        assert!(scheduler.session_active);
        assert_eq!(render_frames(&dispatcher), 1);

        // Restored is idempotent: the clock is not restarted.
        scheduler
            .process(&mut state, OutputSchedulerAction::Restored, &mut dispatcher)
            .unwrap();
        assert_eq!(render_frames(&dispatcher), 1);
    }

    #[test]
    fn a_restore_leaves_a_layout_disabled_output_disarmed() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "test-output",
        ));
        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();
        scheduler
            .process(&mut state, OutputSchedulerAction::Disarm, &mut dispatcher)
            .unwrap();
        state.session_active = true;
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::SessionChanged { active: true },
                &mut dispatcher,
            )
            .unwrap();

        // Disabled in the layout but still powered: it must never be resumed.
        state.outputs.get_mut(output_id).enabled = false;
        state.outputs.get_mut(output_id).powered = true;
        scheduler
            .process(&mut state, OutputSchedulerAction::Restored, &mut dispatcher)
            .unwrap();
        assert!(!scheduler.session_active);
        assert_eq!(render_frames(&dispatcher), 0);
    }

    #[test]
    fn resume_waits_for_restore_then_requests_one_mode_change() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "test-output",
        ));
        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();
        scheduler
            .process(&mut state, OutputSchedulerAction::Disarm, &mut dispatcher)
            .unwrap();
        state.session_active = true;
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::SessionChanged { active: true },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(render_frames(&dispatcher), 0);
        assert!(!scheduler.session_active);

        scheduler
            .process(&mut state, OutputSchedulerAction::Restored, &mut dispatcher)
            .unwrap();
        assert!(scheduler.session_active);
        assert_eq!(render_frames(&dispatcher), 1);
        assert!(dispatcher.test_has_queued_action(|action: &DrmAction| {
            matches!(
                action,
                DrmAction::RenderFrame { decision }
                    if decision.mode == FrameClockMode::Fixed
                        && decision.disposition == ClockDisposition::RenderNow
            )
        }));

        scheduler
            .process(&mut state, OutputSchedulerAction::Restored, &mut dispatcher)
            .unwrap();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::SessionChanged { active: true },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(render_frames(&dispatcher), 1);

        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RenderAttempted { outcome: RenderAttemptOutcome::Started },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::FrameCompleted(super::FrameCompletionOutcome::Presented(
                    crate::scheduler::frame_clock::PresentSample {
                        present_time: std::time::Instant::now(),
                        sequence: 1,
                        flags: crate::scheduler::frame_clock::PresentFlags {
                            zero_copy: false,
                            refresh_is_constant: true,
                            async_flip: false,
                            kernel_timestamp: true,
                        },
                        timing: None,
                    },
                )),
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(scheduler.clock.mode(), FrameClockMode::Fixed);
        assert!(scheduler.clock.refresh_is_constant());
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(scheduler.clock.mode(), FrameClockMode::Fixed);
    }

    #[test]
    fn a_device_resume_frames_once_without_another_active_signal() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "test-output",
        ));
        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();
        state.session_active = false;
        scheduler
            .process(&mut state, OutputSchedulerAction::Restored, &mut dispatcher)
            .unwrap();
        assert_eq!(render_frames(&dispatcher), 0);

        scheduler
            .process(&mut state, OutputSchedulerAction::Disarm, &mut dispatcher)
            .unwrap();
        state.session_active = true;
        scheduler
            .process(&mut state, OutputSchedulerAction::Restored, &mut dispatcher)
            .unwrap();
        assert!(scheduler.session_active);
        assert_eq!(render_frames(&dispatcher), 1);
        scheduler
            .process(&mut state, OutputSchedulerAction::Restored, &mut dispatcher)
            .unwrap();
        assert_eq!(render_frames(&dispatcher), 1);
    }

    #[test]
    fn shutdown_does_not_request_the_post_resume_frame() {
        use crate::runner::ShutdownReason;

        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "test-output",
        ));
        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();
        scheduler
            .process(&mut state, OutputSchedulerAction::Disarm, &mut dispatcher)
            .unwrap();
        state.session_active = true;
        dispatcher.request_shutdown(ShutdownReason::Quit);
        scheduler
            .process(&mut state, OutputSchedulerAction::Restored, &mut dispatcher)
            .unwrap();
        assert_eq!(render_frames(&dispatcher), 0);
        assert!(!scheduler.session_active);
    }

    #[test]
    fn a_commit_during_a_tearing_flip_renders_when_the_frame_completes() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "DP-1",
        ));
        state.outputs.try_get_mut(output_id).unwrap().tearing_active = true;

        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::PipelineBlocked {
                    watchdog_deadline: Instant::now() + Duration::from_secs(1),
                },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::SurfaceCommit },
                &mut dispatcher,
            )
            .unwrap();
        assert!(!dispatcher.test_has_queued_action_for::<DrmAction, _>(output_id, |action| {
            matches!(action, DrmAction::RenderFrame { .. })
        }));

        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::Presented(
                    crate::scheduler::frame_clock::PresentSample {
                        present_time: Instant::now(),
                        sequence: 1,
                        flags: crate::scheduler::frame_clock::PresentFlags {
                            zero_copy: false,
                            refresh_is_constant: true,
                            async_flip: false,
                            kernel_timestamp: true,
                        },
                        timing: None,
                    },
                )),
                &mut dispatcher,
            )
            .unwrap();
        assert!(dispatcher.test_has_queued_action_for::<DrmAction, _>(output_id, |action| {
            matches!(
                action,
                DrmAction::RenderFrame { decision }
                    if decision.disposition == ClockDisposition::RenderNow
                        && decision.mode == FrameClockMode::Fixed
            )
        }));
        assert_eq!(scheduler.clock.mode(), FrameClockMode::Fixed);
    }

    #[test]
    fn past_due_deadline_arms_timerfd_with_one_ns_floor() {
        let now = Instant::now();
        assert_eq!(
            one_shot_expiration(now - Duration::from_millis(10), now),
            Expiration::OneShot(MIN_TIMER_ARM_DURATION.into())
        );

        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "test-output",
        ));
        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();
        scheduler.blocked_on_pipeline = true;
        scheduler.flip_watchdog_deadline = Some(Instant::now() - Duration::from_millis(10));
        scheduler.arm_from_clock(&mut dispatcher);

        let mut polls =
            [nix::poll::PollFd::new(scheduler.timer_fd.as_fd(), nix::poll::PollFlags::POLLIN)];
        assert!(nix::poll::poll(&mut polls, 50u16).expect("poll timerfd") > 0);

        let mut buf = [0u8; 8];
        let bytes = nix::unistd::read(&scheduler.timer_fd, &mut buf).expect("read timerfd");
        assert_eq!(bytes, 8);
        assert!(u64::from_ne_bytes(buf) >= 1);
    }

    #[test]
    fn inactive_session_disarms_timerfd_even_with_immediate_pending_work() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "test-output",
        ));
        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();
        scheduler.session_active = false;
        scheduler.clock.request_frame(RequestFrameReason::Explicit);
        scheduler.arm_from_clock(&mut dispatcher);

        assert!(scheduler.timer_fd.get().ok().flatten().is_none());
    }

    #[test]
    fn discarded_frames_apply_exponential_retry_backoff_and_reset_on_present() {
        let nominal = Duration::from_millis(16);
        assert_eq!(retry_backoff_delay(nominal, 1), Duration::from_millis(16));
        assert_eq!(retry_backoff_delay(nominal, 2), Duration::from_millis(32));
        assert_eq!(retry_backoff_delay(nominal, 3), Duration::from_millis(64));
        assert_eq!(retry_backoff_delay(nominal, 8), Duration::from_secs(1));
        assert_eq!(retry_backoff_delay(Duration::from_millis(4), 1), MIN_RETRY_BACKOFF_BASE);

        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "test-output",
        ));
        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();

        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::Discarded),
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(render_frames(&dispatcher), 0);
        assert_eq!(scheduler.consecutive_discards, 1);
        assert!(scheduler.retry_backoff_until.is_some());
        assert!(scheduler.timer_fd.get().ok().flatten().is_some());

        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::Presented(
                    crate::scheduler::frame_clock::PresentSample {
                        present_time: Instant::now(),
                        sequence: 1,
                        flags: crate::scheduler::frame_clock::PresentFlags {
                            zero_copy: false,
                            refresh_is_constant: true,
                            async_flip: false,
                            kernel_timestamp: true,
                        },
                        timing: None,
                    },
                )),
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(scheduler.consecutive_discards, 0);
        assert!(scheduler.retry_backoff_until.is_none());

        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::Discarded),
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(scheduler.consecutive_discards, 1);
        assert!(scheduler.retry_backoff_until.is_some());

        scheduler
            .process(&mut state, OutputSchedulerAction::Restored, &mut dispatcher)
            .unwrap();
        assert_eq!(scheduler.consecutive_discards, 0);
        assert!(scheduler.retry_backoff_until.is_none());
    }

    #[test]
    fn output_unavailable_render_attempt_does_not_wedge_pipeline_and_restored_recovers_pending_work(
    ) {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "test-output",
        ));
        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();

        state.outputs.get_mut(output_id).powered = false;
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(render_frames(&dispatcher), 1);
        assert!(scheduler.render_dispatched);

        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RenderAttempted {
                    outcome: RenderAttemptOutcome::OutputUnavailable,
                },
                &mut dispatcher,
            )
            .unwrap();
        assert!(!scheduler.blocked_on_pipeline);
        assert!(!scheduler.render_dispatched);
        assert!(scheduler.timer_fd.get().ok().flatten().is_none());

        state.outputs.get_mut(output_id).powered = true;
        let mut restored_dispatcher = Dispatcher::default();
        scheduler
            .process(&mut state, OutputSchedulerAction::Restored, &mut restored_dispatcher)
            .unwrap();
        assert_eq!(render_frames(&restored_dispatcher), 1);
    }

    #[test]
    fn schedule_animation_does_not_stall_concurrent_damage() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "test-output",
        ));
        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();

        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::ScheduleAnimation { delay_msec: Some(200) },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(render_frames(&dispatcher), 0);
        assert!(scheduler.animation_wakeup.is_some());

        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(render_frames(&dispatcher), 1);
        assert!(scheduler.animation_wakeup.is_some());
    }

    #[test]
    fn schedule_animation_fires_render_when_wakeup_is_due() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "test-output",
        ));
        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();

        scheduler.animation_wakeup = Some(Instant::now() - Duration::from_millis(1));
        scheduler
            .process(&mut state, OutputSchedulerAction::Fired, &mut dispatcher)
            .unwrap();
        assert!(scheduler.animation_wakeup.is_none());
        assert_eq!(render_frames(&dispatcher), 1);
    }

    #[test]
    fn output_scheduler_action_phases() {
        let output_id = OutputId::from(1usize);
        let scheduler_id = output_scheduler_id(output_id);
        let mut dispatcher = Dispatcher::default();

        dispatcher.dispatch_to(
            scheduler_id,
            OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage },
        );
        dispatcher.dispatch_to(scheduler_id, OutputSchedulerAction::Fired);
        dispatcher.dispatch_to(
            scheduler_id,
            OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::NoPresent),
        );
        dispatcher.dispatch_to(
            scheduler_id,
            OutputSchedulerAction::ScheduleAnimation { delay_msec: Some(16) },
        );
        dispatcher.dispatch_to(
            scheduler_id,
            OutputSchedulerAction::RenderAttempted { outcome: RenderAttemptOutcome::Started },
        );
        dispatcher
            .dispatch_to(scheduler_id, OutputSchedulerAction::SessionChanged { active: true });
        dispatcher.dispatch_to(scheduler_id, OutputSchedulerAction::Disarm);
        dispatcher.dispatch_to(scheduler_id, OutputSchedulerAction::Restored);
        dispatcher.dispatch_to(scheduler_id, OutputSchedulerAction::ModeUpdated);
        dispatcher.dispatch_to(scheduler_id, OutputSchedulerAction::Arm);
        dispatcher.dispatch_to(scheduler_id, OutputSchedulerAction::DrrPolicyChanged);
        dispatcher.dispatch_to(scheduler_id, OutputSchedulerAction::NoteActivity);
        dispatcher.dispatch_to(
            scheduler_id,
            OutputSchedulerAction::ArmUnderlayIdleCollapse { deadline: Instant::now() },
        );
        dispatcher.dispatch_to(scheduler_id, OutputSchedulerAction::CancelUnderlayIdleCollapse);
        dispatcher.dispatch_to(
            scheduler_id,
            OutputSchedulerAction::Failed { error: std::io::Error::other("test") },
        );
        dispatcher.dispatch_to(scheduler_id, OutputSchedulerAction::Stop);

        assert_eq!(
            dispatcher.test_queued_phase::<OutputSchedulerAction>(|a| matches!(
                a,
                OutputSchedulerAction::RequestFrame { .. }
            )),
            Some(crate::runner::Phase::Present as usize)
        );
        assert_eq!(
            dispatcher.test_queued_phase::<OutputSchedulerAction>(|a| matches!(
                a,
                OutputSchedulerAction::Fired
            )),
            Some(crate::runner::Phase::Present as usize)
        );
        assert_eq!(
            dispatcher.test_queued_phase::<OutputSchedulerAction>(|a| matches!(
                a,
                OutputSchedulerAction::FrameCompleted(_)
            )),
            Some(crate::runner::Phase::EventHandling as usize)
        );
        assert_eq!(
            dispatcher.test_queued_phase::<OutputSchedulerAction>(|a| matches!(
                a,
                OutputSchedulerAction::ScheduleAnimation { .. }
            )),
            Some(crate::runner::Phase::EventHandling as usize)
        );
        assert_eq!(
            dispatcher.test_queued_phase::<OutputSchedulerAction>(|a| matches!(
                a,
                OutputSchedulerAction::RenderAttempted { .. }
            )),
            Some(crate::runner::Phase::EventHandling as usize)
        );
        assert_eq!(
            dispatcher.test_queued_phase::<OutputSchedulerAction>(|a| matches!(
                a,
                OutputSchedulerAction::SessionChanged { .. }
            )),
            Some(crate::runner::Phase::EventHandling as usize)
        );
        assert_eq!(
            dispatcher.test_queued_phase::<OutputSchedulerAction>(|a| matches!(
                a,
                OutputSchedulerAction::Disarm
            )),
            Some(crate::runner::Phase::EventHandling as usize)
        );
        assert_eq!(
            dispatcher.test_queued_phase::<OutputSchedulerAction>(|a| matches!(
                a,
                OutputSchedulerAction::Restored
            )),
            Some(crate::runner::Phase::EventHandling as usize)
        );
        assert_eq!(
            dispatcher.test_queued_phase::<OutputSchedulerAction>(|a| matches!(
                a,
                OutputSchedulerAction::ModeUpdated
            )),
            Some(crate::runner::Phase::EventHandling as usize)
        );
        assert_eq!(
            dispatcher.test_queued_phase::<OutputSchedulerAction>(|a| matches!(
                a,
                OutputSchedulerAction::Arm
            )),
            Some(crate::runner::Phase::EventHandling as usize)
        );
        assert_eq!(
            dispatcher.test_queued_phase::<OutputSchedulerAction>(|a| matches!(
                a,
                OutputSchedulerAction::DrrPolicyChanged
            )),
            Some(crate::runner::Phase::EventHandling as usize)
        );
        assert_eq!(
            dispatcher.test_queued_phase::<OutputSchedulerAction>(|a| matches!(
                a,
                OutputSchedulerAction::NoteActivity
            )),
            Some(crate::runner::Phase::EventHandling as usize)
        );
        assert_eq!(
            dispatcher.test_queued_phase::<OutputSchedulerAction>(|a| matches!(
                a,
                OutputSchedulerAction::ArmUnderlayIdleCollapse { .. }
            )),
            Some(crate::runner::Phase::EventHandling as usize)
        );
        assert_eq!(
            dispatcher.test_queued_phase::<OutputSchedulerAction>(|a| matches!(
                a,
                OutputSchedulerAction::CancelUnderlayIdleCollapse
            )),
            Some(crate::runner::Phase::EventHandling as usize)
        );
        assert_eq!(
            dispatcher.test_queued_phase::<OutputSchedulerAction>(|a| matches!(
                a,
                OutputSchedulerAction::Failed { .. }
            )),
            Some(crate::runner::Phase::EventHandling as usize)
        );
        assert_eq!(
            dispatcher.test_queued_phase::<OutputSchedulerAction>(|a| matches!(
                a,
                OutputSchedulerAction::Stop
            )),
            Some(crate::runner::Phase::EventHandling as usize)
        );
    }

    #[test]
    fn startup_hold_defers_first_render_until_background_mapped_or_deadline() {
        use crate::{
            clients::{Client, ClientId, Resolved},
            protocol_generated::{WlSurfaceId, ZwlrLayerShellV1Id, ZwlrLayerSurfaceV1Id},
            state::ObjectId,
            wayland_objects::{
                wl_surface::WlSurface,
                zwlr_layer_surface_v1::{LayerShellLayer, ZwlrLayerSurfaceV1},
            },
        };

        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "test-output",
        ));

        let mut scheduler = OutputScheduler::new(output_id)
            .with_startup_hold(Some(Instant::now() + Duration::from_secs(5)));
        let mut dispatcher = Dispatcher::default();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::ModeChange },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(render_frames(&dispatcher), 0);
        assert!(scheduler.startup_hold_until.is_some());
        assert!(scheduler.timer_fd.get().ok().flatten().is_some());

        scheduler.startup_hold_until = Some(Instant::now() - Duration::from_millis(1));
        scheduler
            .process(&mut state, OutputSchedulerAction::Fired, &mut dispatcher)
            .unwrap();
        assert!(scheduler.startup_hold_until.is_none());
        assert_eq!(render_frames(&dispatcher), 1);

        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let (surface_resolved, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(10u32), client.client_id(), 6),
        );
        let manager = Resolved::new(
            client.client_id(),
            ZwlrLayerShellV1Id::from(1u32),
            ObjectId::from(1usize),
        );
        let (layer_resolved, _) = client.insert_object(
            &mut state,
            ZwlrLayerSurfaceV1::new(
                ZwlrLayerSurfaceV1Id::from(11u32),
                manager,
                4,
                surface_resolved,
                Some(output_id),
                LayerShellLayer::Background,
                "wallpaper".to_string(),
            ),
        );
        state.register_layer_surface_object(layer_resolved);

        let mut scheduler2 = OutputScheduler::new(output_id)
            .with_startup_hold(Some(Instant::now() + Duration::from_secs(5)));
        let mut dispatcher2 = Dispatcher::default();
        scheduler2
            .process(
                &mut state,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::ModeChange },
                &mut dispatcher2,
            )
            .unwrap();
        assert_eq!(render_frames(&dispatcher2), 0);
        assert!(scheduler2.startup_hold_until.is_some());

        layer_resolved.ref_mut(&mut state).test_set_mapped(true);
        scheduler2
            .process(
                &mut state,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::SurfaceCommit },
                &mut dispatcher2,
            )
            .unwrap();
        assert!(scheduler2.startup_hold_until.is_none());
        assert_eq!(render_frames(&dispatcher2), 1);

        let mut scheduler3 = OutputScheduler::new(output_id)
            .with_startup_hold(Some(Instant::now() + Duration::from_secs(5)));
        let mut dispatcher3 = Dispatcher::default();
        scheduler3
            .process(&mut state, OutputSchedulerAction::Disarm, &mut dispatcher3)
            .unwrap();
        assert!(scheduler3.startup_hold_until.is_none());
    }

    #[test]
    fn drr_arms_idle_deadline_steps_down_once_and_steps_up_on_activity() {
        let mut state = state_for_tests();
        state.on_battery = true;
        state.config.general.drr = crate::config::DrrMode::Battery;
        state.config.general.drr_idle_ms = 500;
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "eDP-1",
        ));
        state
            .outputs
            .try_get_mut(output_id)
            .unwrap()
            .current_mode
            .refresh_millihz = 120_000;

        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();

        // Activity arms the idle deadline and TimerFd while leaving DRR active.
        scheduler
            .process(&mut state, OutputSchedulerAction::NoteActivity, &mut dispatcher)
            .unwrap();
        assert!(scheduler.drr_idle_deadline.is_some());
        assert!(!scheduler.drr_stepped_down);
        assert!(scheduler.timer_fd.get().ok().flatten().is_some());
        assert_eq!(
            dispatcher.test_count_queued_action(|a: &DrmAction| matches!(
                a,
                DrmAction::DrrStepDown | DrmAction::DrrStepUp
            )),
            0
        );

        // When the idle deadline elapses while idle, step down once and disarm TimerFd.
        scheduler.last_output_activity = None;
        scheduler.drr_idle_deadline = Some(Instant::now() - Duration::from_millis(1));
        scheduler
            .process(&mut state, OutputSchedulerAction::Fired, &mut dispatcher)
            .unwrap();
        assert_eq!(
            dispatcher
                .test_count_queued_action(|a: &DrmAction| matches!(a, DrmAction::DrrStepDown)),
            1
        );
        assert!(scheduler.drr_stepped_down);
        assert!(scheduler.drr_idle_deadline.is_none());
        assert!(scheduler.timer_fd.get().ok().flatten().is_none());

        // Fastset flip completion (NoPresent + ScheduleAnimation(None)) and ModeUpdated
        // must keep DRR stepped down, update FrameClock interval, and leave TimerFd disarmed.
        state
            .outputs
            .try_get_mut(output_id)
            .unwrap()
            .drr_refresh_millihz = Some(60_000);
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::PipelineBlocked {
                    watchdog_deadline: Instant::now() + Duration::from_millis(100),
                },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(&mut state, OutputSchedulerAction::ModeUpdated, &mut dispatcher)
            .unwrap();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::NoPresent),
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::ScheduleAnimation { delay_msec: None },
                &mut dispatcher,
            )
            .unwrap();
        assert!(scheduler.drr_stepped_down);
        assert!(scheduler.drr_idle_deadline.is_none());
        assert!(scheduler.timer_fd.get().ok().flatten().is_none());
        assert_eq!(
            scheduler.clock.nominal_interval(),
            Duration::from_nanos(1_000_000_000_000u64 / 60_000)
        );
        assert_eq!(
            dispatcher.test_count_queued_action(|a: &DrmAction| matches!(a, DrmAction::DrrStepUp)),
            0
        );

        // Input activity immediately steps back up and re-arms the idle deadline.
        scheduler
            .process(&mut state, OutputSchedulerAction::NoteActivity, &mut dispatcher)
            .unwrap();
        assert_eq!(
            dispatcher.test_count_queued_action(|a: &DrmAction| matches!(a, DrmAction::DrrStepUp)),
            1
        );
        assert!(!scheduler.drr_stepped_down);
        assert!(scheduler.drr_idle_deadline.is_some());

        // Step down again, then verify immediate-activity RequestFrame also steps back up immediately.
        scheduler.last_output_activity = None;
        scheduler.drr_idle_deadline = Some(Instant::now() - Duration::from_millis(1));
        scheduler
            .process(&mut state, OutputSchedulerAction::Fired, &mut dispatcher)
            .unwrap();
        assert_eq!(
            dispatcher
                .test_count_queued_action(|a: &DrmAction| matches!(a, DrmAction::DrrStepDown)),
            2
        );
        assert!(scheduler.drr_stepped_down);

        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Animation },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(
            dispatcher.test_count_queued_action(|a: &DrmAction| matches!(a, DrmAction::DrrStepUp)),
            2
        );
        assert!(scheduler.clock.pending_work());
        assert!(scheduler.timer_fd.get().ok().flatten().is_some());
        assert!(!scheduler.drr_stepped_down);
        assert!(scheduler.drr_idle_deadline.is_some());
    }

    #[test]
    fn drr_steps_up_immediately_on_ac_power_or_vrr_policy_change() {
        let mut state = state_for_tests();
        state.on_battery = true;
        state.config.general.drr = crate::config::DrrMode::Battery;
        state.config.general.drr_idle_ms = 500;
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "eDP-1",
        ));
        {
            let output = state.outputs.try_get_mut(output_id).unwrap();
            output.current_mode.refresh_millihz = 120_000;
            output.vrr_capable = true;
            output.vrr_policy_enabled = true;
        }

        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();

        // Arm via policy change while eligible and idle, then fire step-down.
        scheduler
            .process(&mut state, OutputSchedulerAction::DrrPolicyChanged, &mut dispatcher)
            .unwrap();
        assert!(scheduler.drr_idle_deadline.is_some());
        scheduler.drr_idle_deadline = Some(Instant::now() - Duration::from_millis(1));
        scheduler
            .process(&mut state, OutputSchedulerAction::Fired, &mut dispatcher)
            .unwrap();
        assert!(scheduler.drr_stepped_down);
        assert_eq!(
            dispatcher
                .test_count_queued_action(|a: &DrmAction| matches!(a, DrmAction::DrrStepDown)),
            1
        );

        // Plugging in AC power immediately triggers step-up and clears the deadline.
        state.on_battery = false;
        scheduler
            .process(&mut state, OutputSchedulerAction::DrrPolicyChanged, &mut dispatcher)
            .unwrap();
        assert!(!scheduler.drr_stepped_down);
        assert!(scheduler.drr_idle_deadline.is_none());
        assert!(scheduler.timer_fd.get().ok().flatten().is_none());
        assert_eq!(
            dispatcher.test_count_queued_action(|a: &DrmAction| matches!(a, DrmAction::DrrStepUp)),
            1
        );

        // Unplugging AC re-arms; after stepping down again, enabling VRR steps back up.
        state.on_battery = true;
        scheduler
            .process(&mut state, OutputSchedulerAction::DrrPolicyChanged, &mut dispatcher)
            .unwrap();
        assert!(scheduler.drr_idle_deadline.is_some());
        scheduler.drr_idle_deadline = Some(Instant::now() - Duration::from_millis(1));
        scheduler
            .process(&mut state, OutputSchedulerAction::Fired, &mut dispatcher)
            .unwrap();
        assert!(scheduler.drr_stepped_down);

        state.config.general.vrr = crate::config::VrrMode::On;
        scheduler
            .process(&mut state, OutputSchedulerAction::DrrPolicyChanged, &mut dispatcher)
            .unwrap();
        assert!(!scheduler.drr_stepped_down);
        assert!(scheduler.drr_idle_deadline.is_none());
        assert_eq!(
            dispatcher.test_count_queued_action(|a: &DrmAction| matches!(a, DrmAction::DrrStepUp)),
            2
        );

        // Disarm clears DRR state and stale drr_refresh_millihz.
        state.config.general.vrr = crate::config::VrrMode::Off;
        state
            .outputs
            .try_get_mut(output_id)
            .unwrap()
            .drr_refresh_millihz = Some(60_000);
        scheduler.drr_idle_deadline = Some(Instant::now() + Duration::from_secs(1));
        scheduler.drr_stepped_down = true;
        scheduler
            .process(&mut state, OutputSchedulerAction::Disarm, &mut dispatcher)
            .unwrap();
        assert!(!scheduler.drr_stepped_down);
        assert!(scheduler.drr_idle_deadline.is_none());
        assert_eq!(
            state
                .outputs
                .try_get(output_id)
                .unwrap()
                .drr_refresh_millihz,
            None
        );
    }

    #[test]
    fn drr_activity_while_active_skips_note_activity_and_defers_step_down_on_expiry() {
        let mut state = state_for_tests();
        state.on_battery = true;
        state.config.general.drr = crate::config::DrrMode::Battery;
        state.config.general.drr_idle_ms = 500;
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "eDP-1",
        ));
        state
            .outputs
            .try_get_mut(output_id)
            .unwrap()
            .current_mode
            .refresh_millihz = 120_000;

        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();

        // First NoteActivity arms the DRR idle deadline once.
        scheduler
            .process(&mut state, OutputSchedulerAction::NoteActivity, &mut dispatcher)
            .unwrap();
        let initial_deadline = scheduler.drr_idle_deadline.unwrap();
        assert_eq!(scheduler.timer_updates, 1);
        assert!(!scheduler.drr_stepped_down);
        assert!(!state.outputs.try_get(output_id).unwrap().drr_stepped_down);

        // Seat activity while active (not stepped down) dispatches zero NoteActivity actions.
        let t_recent = Instant::now();
        crate::seats::note_seat_activity(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            t_recent,
        );
        assert_eq!(
            dispatcher.test_count_queued_action(|a: &OutputSchedulerAction| matches!(
                a,
                OutputSchedulerAction::NoteActivity
            )),
            0
        );

        // Repeated NoteActivity while active does not change drr_idle_deadline or touch timerfd.
        scheduler
            .process(&mut state, OutputSchedulerAction::NoteActivity, &mut dispatcher)
            .unwrap();
        assert_eq!(scheduler.drr_idle_deadline, Some(initial_deadline));
        assert_eq!(scheduler.timer_updates, 1);

        // If the original deadline expires while recent input/output activity is still within
        // drr_idle_ms, Fired lazily defers drr_idle_deadline instead of stepping down.
        let t_fresh = Instant::now();
        state.last_input_activity = Some(t_fresh);
        scheduler.last_output_activity = Some(t_fresh - Duration::from_millis(100));
        scheduler.drr_idle_deadline = Some(t_fresh - Duration::from_millis(1));
        scheduler
            .process(&mut state, OutputSchedulerAction::Fired, &mut dispatcher)
            .unwrap();
        assert!(!scheduler.drr_stepped_down);
        assert!(!state.outputs.try_get(output_id).unwrap().drr_stepped_down);
        assert_eq!(scheduler.drr_idle_deadline, Some(t_fresh + Duration::from_millis(500)));
        assert_eq!(
            dispatcher
                .test_count_queued_action(|a: &DrmAction| matches!(a, DrmAction::DrrStepDown)),
            0
        );

        // Once both input and output activity are older than drr_idle_ms, Fired steps down and
        // mirrors drr_stepped_down onto Output.
        let stale = Instant::now() - Duration::from_secs(1);
        state.last_input_activity = Some(stale);
        scheduler.last_output_activity = Some(stale);
        scheduler.drr_idle_deadline = Some(Instant::now() - Duration::from_millis(1));
        scheduler
            .process(&mut state, OutputSchedulerAction::Fired, &mut dispatcher)
            .unwrap();
        assert!(scheduler.drr_stepped_down);
        assert!(state.outputs.try_get(output_id).unwrap().drr_stepped_down);
        assert_eq!(
            dispatcher
                .test_count_queued_action(|a: &DrmAction| matches!(a, DrmAction::DrrStepDown)),
            1
        );

        // Now that Output::drr_stepped_down is true, note_seat_activity dispatches NoteActivity
        // to wake the output immediately.
        crate::seats::note_seat_activity(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            Instant::now(),
        );
        let note_actions = dispatcher.test_take_queued_actions::<OutputSchedulerAction>();
        assert_eq!(note_actions.len(), 1);
        for action in note_actions {
            scheduler
                .process(&mut state, action, &mut dispatcher)
                .unwrap();
        }
        assert!(!scheduler.drr_stepped_down);
        assert!(!state.outputs.try_get(output_id).unwrap().drr_stepped_down);
        assert_eq!(
            dispatcher.test_count_queued_action(|a: &DrmAction| matches!(a, DrmAction::DrrStepUp)),
            1
        );
    }

    #[test]
    fn drr_ignores_isolated_passive_repaints_while_active_and_stepped_down() {
        let mut state = state_for_tests();
        state.on_battery = true;
        state.config.general.drr = crate::config::DrrMode::Battery;
        state.config.general.drr_idle_ms = 500;
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "eDP-1",
        ));
        state
            .outputs
            .try_get_mut(output_id)
            .unwrap()
            .current_mode
            .refresh_millihz = 120_000;

        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();

        scheduler
            .process(&mut state, OutputSchedulerAction::NoteActivity, &mut dispatcher)
            .unwrap();
        let initial_activity = scheduler.last_output_activity.expect("initial activity");
        let initial_deadline = scheduler.drr_idle_deadline.expect("initial deadline");

        // Isolated 1-2 Hz passive Damage + NoPresent and 600 ms spaced presents while active
        // must not bump last_output_activity or postpone drr_idle_deadline.
        let mut t = initial_activity;
        for _ in 0..3 {
            scheduler
                .process(
                    &mut state,
                    OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage },
                    &mut dispatcher,
                )
                .unwrap();
            scheduler
                .process(
                    &mut state,
                    OutputSchedulerAction::RenderAttempted {
                        outcome: RenderAttemptOutcome::Started,
                    },
                    &mut dispatcher,
                )
                .unwrap();
            scheduler
                .process(
                    &mut state,
                    OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::NoPresent),
                    &mut dispatcher,
                )
                .unwrap();
            t += Duration::from_millis(600);
            scheduler.record_passive_present(&mut state, &mut dispatcher, t);
            assert_eq!(scheduler.last_output_activity, Some(initial_activity));
            assert_eq!(scheduler.drr_idle_deadline, Some(initial_deadline));
            assert!(!scheduler.clock.pending_work());
        }

        // Once drr_idle_ms elapses, Fired steps down normally despite prior passive repaints.
        scheduler.last_output_activity = Some(Instant::now() - Duration::from_secs(1));
        scheduler.drr_idle_deadline = Some(Instant::now() - Duration::from_millis(1));
        scheduler
            .process(&mut state, OutputSchedulerAction::Fired, &mut dispatcher)
            .unwrap();
        assert!(scheduler.drr_stepped_down);
        assert!(scheduler.drr_recent_presents.is_empty());
        assert_eq!(
            dispatcher
                .test_count_queued_action(|a: &DrmAction| matches!(a, DrmAction::DrrStepDown)),
            1
        );
        let stepped_down_activity = scheduler.last_output_activity;

        // Isolated 1-2 Hz passive repaints while stepped down keep DRR stepped down.
        let mut t_after = Instant::now();
        for _ in 0..4 {
            scheduler
                .process(
                    &mut state,
                    OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage },
                    &mut dispatcher,
                )
                .unwrap();
            scheduler
                .process(
                    &mut state,
                    OutputSchedulerAction::RenderAttempted {
                        outcome: RenderAttemptOutcome::Started,
                    },
                    &mut dispatcher,
                )
                .unwrap();
            scheduler
                .process(
                    &mut state,
                    OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::NoPresent),
                    &mut dispatcher,
                )
                .unwrap();
            t_after += Duration::from_millis(600);
            scheduler.record_passive_present(&mut state, &mut dispatcher, t_after);
            assert!(scheduler.drr_stepped_down);
            assert_eq!(scheduler.last_output_activity, stepped_down_activity);
            assert_eq!(
                dispatcher
                    .test_count_queued_action(|a: &DrmAction| matches!(a, DrmAction::DrrStepUp)),
                0
            );
        }
    }

    #[test]
    fn drr_steps_up_immediately_on_sustained_frame_rate_or_ineligible_damage() {
        use crate::wayland_objects::wp_content_type_v1::ContentType;

        let mut state = state_for_tests();
        state.on_battery = true;
        state.config.general.drr = crate::config::DrrMode::Battery;
        state.config.general.drr_idle_ms = 500;
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "eDP-1",
        ));
        state
            .outputs
            .try_get_mut(output_id)
            .unwrap()
            .current_mode
            .refresh_millihz = 120_000;

        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();

        // Step down first.
        scheduler.drr_idle_deadline = Some(Instant::now() - Duration::from_millis(1));
        scheduler
            .process(&mut state, OutputSchedulerAction::Fired, &mut dispatcher)
            .unwrap();
        assert!(scheduler.drr_stepped_down);
        assert_eq!(scheduler.last_output_activity, None);

        // 5 presented frames within 400 ms stay below threshold.
        let base = Instant::now();
        for i in 0..5 {
            let t = base + Duration::from_millis(i * 80);
            scheduler.record_passive_present(&mut state, &mut dispatcher, t);
            assert!(scheduler.drr_stepped_down);
            assert_eq!(
                dispatcher
                    .test_count_queued_action(|a: &DrmAction| matches!(a, DrmAction::DrrStepUp)),
                0
            );
        }

        // 6th presented frame within 500 ms triggers immediate DrrStepUp and updates activity.
        let t6 = base + Duration::from_millis(400);
        scheduler.record_passive_present(&mut state, &mut dispatcher, t6);
        assert!(!scheduler.drr_stepped_down);
        assert_eq!(scheduler.last_output_activity, Some(t6));
        assert!(scheduler.drr_idle_deadline.is_some());
        assert_eq!(
            dispatcher.test_count_queued_action(|a: &DrmAction| matches!(a, DrmAction::DrrStepUp)),
            1
        );

        // Step down again, then make the output DRR-ineligible via fullscreen Video and send
        // passive Damage: must immediately step up without needing Input/Animation.
        scheduler.last_output_activity = None;
        scheduler.drr_idle_deadline = Some(Instant::now() - Duration::from_millis(1));
        scheduler
            .process(&mut state, OutputSchedulerAction::Fired, &mut dispatcher)
            .unwrap();
        assert!(scheduler.drr_stepped_down);
        assert_eq!(
            dispatcher
                .test_count_queued_action(|a: &DrmAction| matches!(a, DrmAction::DrrStepDown)),
            2
        );

        let root_oid = crate::test_support::insert_root_surface(&mut state, 777);
        let root_surface = crate::test_support::resolved_wl_surface(&state, root_oid);
        crate::test_support::make_fullscreen_root(&mut state, root_surface);
        root_surface
            .ref_mut(&mut state)
            .test_set_committed_content_type(ContentType::Video);
        assert!(!state.output_drr_eligible(output_id));

        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage },
                &mut dispatcher,
            )
            .unwrap();
        assert!(!scheduler.drr_stepped_down);
        assert!(scheduler.drr_idle_deadline.is_none());
        assert_eq!(
            dispatcher.test_count_queued_action(|a: &DrmAction| matches!(a, DrmAction::DrrStepUp)),
            2
        );
    }

    #[test]
    fn drr_does_not_drop_idle_deadline_when_passive_damage_is_pending_across_expiry() {
        let mut state = state_for_tests();
        state.on_battery = true;
        state.config.general.drr = crate::config::DrrMode::Battery;
        state.config.general.drr_idle_ms = 500;
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "eDP-1",
        ));
        state
            .outputs
            .try_get_mut(output_id)
            .unwrap()
            .current_mode
            .refresh_millihz = 120_000;

        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();

        scheduler.drr_idle_deadline = Some(Instant::now() - Duration::from_millis(1));
        scheduler.blocked_on_pipeline = true;
        scheduler
            .process(&mut state, OutputSchedulerAction::Fired, &mut dispatcher)
            .unwrap();
        assert!(!scheduler.drr_stepped_down);
        assert!(scheduler.drr_idle_deadline.is_some());
        assert_eq!(
            dispatcher
                .test_count_queued_action(|a: &DrmAction| matches!(a, DrmAction::DrrStepDown)),
            0
        );

        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::NoPresent),
                &mut dispatcher,
            )
            .unwrap();
        assert!(matches!(scheduler.armed_timer, ArmedTimer::Armed(_)));
        let mut polls =
            [nix::poll::PollFd::new(scheduler.timer_fd.as_fd(), nix::poll::PollFlags::POLLIN)];
        assert!(nix::poll::poll(&mut polls, 50u16).expect("poll timerfd") > 0);
        let mut buf = [0u8; 8];
        let bytes = nix::unistd::read(&scheduler.timer_fd, &mut buf).expect("read timerfd");
        assert_eq!(bytes, 8);
        assert!(u64::from_ne_bytes(buf) >= 1);

        scheduler
            .process(&mut state, OutputSchedulerAction::Fired, &mut dispatcher)
            .unwrap();
        assert!(scheduler.drr_stepped_down);
        assert!(scheduler.drr_idle_deadline.is_none());
        assert_eq!(
            dispatcher
                .test_count_queued_action(|a: &DrmAction| matches!(a, DrmAction::DrrStepDown)),
            1
        );
    }

    #[test]
    fn drr_arms_idle_deadline_after_start_and_vt_resume_without_input() {
        let mut state = state_for_tests();
        state.on_battery = true;
        state.config.general.drr = crate::config::DrrMode::Battery;
        state.config.general.drr_idle_ms = 500;
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "eDP-1",
        ));
        state
            .outputs
            .try_get_mut(output_id)
            .unwrap()
            .current_mode
            .refresh_millihz = 120_000;

        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();

        scheduler
            .process(&mut state, OutputSchedulerAction::Start, &mut dispatcher)
            .unwrap();
        assert!(scheduler.drr_idle_deadline.is_some());
        assert!(scheduler.timer_fd.get().ok().flatten().is_some());

        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::SessionChanged { active: false },
                &mut dispatcher,
            )
            .unwrap();
        assert!(!scheduler.session_active);
        assert!(scheduler.drr_idle_deadline.is_none());

        scheduler
            .process(&mut state, OutputSchedulerAction::Restored, &mut dispatcher)
            .unwrap();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::SessionChanged { active: true },
                &mut dispatcher,
            )
            .unwrap();
        assert!(scheduler.session_active);
        assert!(scheduler.drr_idle_deadline.is_some());
        assert!(scheduler.render_dispatched);

        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RenderAttempted { outcome: RenderAttemptOutcome::Started },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::NoPresent),
                &mut dispatcher,
            )
            .unwrap();
        assert!(scheduler.drr_idle_deadline.is_some());
        assert!(scheduler.timer_fd.get().ok().flatten().is_some());
    }

    #[test]
    fn underlay_idle_collapse_multiplexes_with_drr_idle_deadline_and_cancels_cleanly() {
        let mut state = state_for_tests();
        state.on_battery = true;
        state.config.general.drr = crate::config::DrrMode::Battery;
        state.config.general.drr_idle_ms = 500;
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "eDP-1",
        ));
        state
            .outputs
            .try_get_mut(output_id)
            .unwrap()
            .current_mode
            .refresh_millihz = 120_000;

        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();

        // 1. drr < 1.5 s: drr_idle_deadline wins min-folding over underlay_idle_deadline.
        let now = Instant::now();
        let drr_short = now + Duration::from_millis(500);
        let underlay_1500 = now + Duration::from_millis(1500);
        scheduler.drr_idle_deadline = Some(drr_short);
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::ArmUnderlayIdleCollapse { deadline: underlay_1500 },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(scheduler.underlay_idle_deadline, Some(underlay_1500));
        assert_eq!(scheduler.armed_timer, ArmedTimer::Armed(drr_short));

        // 2. drr > 1.5 s: underlay_idle_deadline wins min-folding; Fired dispatches
        // UnderlayCollapse while leaving drr_idle_deadline armed without DrrStepDown.
        let drr_long = now + Duration::from_millis(5000);
        scheduler.drr_idle_deadline = Some(drr_long);
        let underlay_expired = now - Duration::from_millis(1);
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::ArmUnderlayIdleCollapse { deadline: underlay_1500 },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(scheduler.armed_timer, ArmedTimer::Armed(underlay_1500));

        scheduler.underlay_idle_deadline = Some(underlay_expired);
        scheduler
            .process(&mut state, OutputSchedulerAction::Fired, &mut dispatcher)
            .unwrap();
        assert!(scheduler.underlay_idle_deadline.is_none());
        assert_eq!(scheduler.drr_idle_deadline, Some(drr_long));
        assert_eq!(scheduler.armed_timer, ArmedTimer::Armed(drr_long));
        assert!(!scheduler.drr_stepped_down);
        assert_eq!(
            dispatcher
                .test_count_queued_action(|a: &DrmAction| matches!(a, DrmAction::UnderlayCollapse)),
            1
        );
        assert_eq!(
            dispatcher
                .test_count_queued_action(|a: &DrmAction| matches!(a, DrmAction::DrrStepDown)),
            0
        );

        // 3. CancelUnderlayIdleCollapse and Disarm clear underlay_idle_deadline cleanly;
        // late ArmUnderlayIdleCollapse while !session_active is ignored.
        let underlay_next = Instant::now() + Duration::from_millis(1500);
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::ArmUnderlayIdleCollapse { deadline: underlay_next },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(scheduler.armed_timer, ArmedTimer::Armed(underlay_next));

        scheduler
            .process(&mut state, OutputSchedulerAction::CancelUnderlayIdleCollapse, &mut dispatcher)
            .unwrap();
        assert!(scheduler.underlay_idle_deadline.is_none());
        assert_eq!(scheduler.armed_timer, ArmedTimer::Armed(drr_long));

        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::ArmUnderlayIdleCollapse { deadline: underlay_next },
                &mut dispatcher,
            )
            .unwrap();
        assert!(scheduler.underlay_idle_deadline.is_some());
        scheduler
            .process(&mut state, OutputSchedulerAction::Disarm, &mut dispatcher)
            .unwrap();
        assert!(scheduler.underlay_idle_deadline.is_none());
        assert_eq!(scheduler.armed_timer, ArmedTimer::Disarmed);

        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::ArmUnderlayIdleCollapse { deadline: underlay_next },
                &mut dispatcher,
            )
            .unwrap();
        assert!(scheduler.underlay_idle_deadline.is_none());

        // 4. Simultaneous drr_idle_deadline + underlay_idle_deadline expiry on the same
        // Fired tick, followed by RequestFrame { Damage } + Presented keeps drr_stepped_down.
        scheduler
            .process(&mut state, OutputSchedulerAction::Restored, &mut dispatcher)
            .unwrap();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::SessionChanged { active: true },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RenderAttempted { outcome: RenderAttemptOutcome::Started },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::NoPresent),
                &mut dispatcher,
            )
            .unwrap();
        assert!(scheduler.session_active);
        assert!(!scheduler.clock.pending_work());
        assert!(!scheduler.blocked_on_pipeline);
        assert!(scheduler.animation_wakeup.is_none());

        let past = Instant::now() - Duration::from_millis(1);
        scheduler.drr_idle_deadline = Some(past);
        scheduler.underlay_idle_deadline = Some(past);
        scheduler
            .process(&mut state, OutputSchedulerAction::Fired, &mut dispatcher)
            .unwrap();
        assert!(scheduler.drr_stepped_down);
        assert!(scheduler.drr_idle_deadline.is_none());
        assert!(scheduler.underlay_idle_deadline.is_none());
        assert_eq!(
            dispatcher
                .test_count_queued_action(|a: &DrmAction| matches!(a, DrmAction::DrrStepDown)),
            1
        );
        assert_eq!(
            dispatcher
                .test_count_queued_action(|a: &DrmAction| matches!(a, DrmAction::UnderlayCollapse)),
            2
        );

        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage },
                &mut dispatcher,
            )
            .unwrap();
        assert!(scheduler.drr_stepped_down);
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RenderAttempted { outcome: RenderAttemptOutcome::Started },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::Presented(
                    crate::scheduler::frame_clock::PresentSample {
                        present_time: Instant::now(),
                        sequence: 1,
                        flags: crate::scheduler::frame_clock::PresentFlags {
                            zero_copy: false,
                            refresh_is_constant: true,
                            async_flip: false,
                            kernel_timestamp: true,
                        },
                        timing: None,
                    },
                )),
                &mut dispatcher,
            )
            .unwrap();
        assert!(scheduler.drr_stepped_down);
    }

    fn test_constant_present_sample(
        present_time: Instant,
        sequence: u64,
    ) -> crate::scheduler::frame_clock::PresentSample {
        crate::scheduler::frame_clock::PresentSample {
            present_time,
            sequence,
            flags: crate::scheduler::frame_clock::PresentFlags {
                zero_copy: false,
                refresh_is_constant: true,
                async_flip: false,
                kernel_timestamp: true,
            },
            timing: None,
        }
    }

    #[test]
    fn late_paced_present_widens_clock_safety_margin() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "test-output",
        ));
        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();

        scheduler
            .process(&mut state, OutputSchedulerAction::Start, &mut dispatcher)
            .unwrap();

        let base = Instant::now() - Duration::from_micros(12_000);
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RenderAttempted { outcome: RenderAttemptOutcome::Started },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::Presented(
                    test_constant_present_sample(base, 1),
                )),
                &mut dispatcher,
            )
            .unwrap();

        scheduler
            .clock
            .request_frame_at(RequestFrameReason::Damage, base + Duration::from_millis(1));
        scheduler
            .process(&mut state, OutputSchedulerAction::Fired, &mut dispatcher)
            .unwrap();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RenderAttempted { outcome: RenderAttemptOutcome::Started },
                &mut dispatcher,
            )
            .unwrap();

        let predicted = scheduler
            .snapshot()
            .last_predicted_present
            .expect("predicted present");
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::Presented(
                    test_constant_present_sample(predicted + Duration::from_millis(17), 2),
                )),
                &mut dispatcher,
            )
            .unwrap();

        let snap = scheduler.snapshot();
        assert_eq!(snap.clock.safety_margin, Duration::from_micros(1500));
        assert_eq!(snap.clock.missed_frames, 1);
    }

    #[test]
    fn immediate_input_present_does_not_widen_safety_margin() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "test-output",
        ));
        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();

        scheduler
            .process(&mut state, OutputSchedulerAction::Start, &mut dispatcher)
            .unwrap();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RenderAttempted { outcome: RenderAttemptOutcome::Started },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::Presented(
                    test_constant_present_sample(Instant::now(), 1),
                )),
                &mut dispatcher,
            )
            .unwrap();

        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Input },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RenderAttempted { outcome: RenderAttemptOutcome::Started },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::Presented(
                    test_constant_present_sample(Instant::now() + Duration::from_millis(15), 2),
                )),
                &mut dispatcher,
            )
            .unwrap();

        let snap = scheduler.snapshot();
        assert_eq!(snap.clock.safety_margin, Duration::from_millis(1));
        assert_eq!(snap.clock.missed_frames, 0);
    }

    #[test]
    fn pipeline_busy_preserves_in_flight_paced_target() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            1920,
            1080,
            "test-output",
        ));
        let mut scheduler = OutputScheduler::new(output_id);
        let mut dispatcher = Dispatcher::default();

        scheduler
            .process(&mut state, OutputSchedulerAction::Start, &mut dispatcher)
            .unwrap();

        let base = Instant::now() - Duration::from_micros(12_000);
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RenderAttempted { outcome: RenderAttemptOutcome::Started },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::Presented(
                    test_constant_present_sample(base, 1),
                )),
                &mut dispatcher,
            )
            .unwrap();

        scheduler
            .clock
            .request_frame_at(RequestFrameReason::Damage, base + Duration::from_millis(1));
        scheduler
            .process(&mut state, OutputSchedulerAction::Fired, &mut dispatcher)
            .unwrap();
        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RenderAttempted { outcome: RenderAttemptOutcome::Started },
                &mut dispatcher,
            )
            .unwrap();

        let predicted = scheduler
            .snapshot()
            .last_predicted_present
            .expect("predicted present");
        assert_eq!(scheduler.in_flight_paced_target_present, Some(predicted));

        scheduler
            .clock
            .request_frame_at(RequestFrameReason::Damage, base + Duration::from_millis(1));
        scheduler
            .process(&mut state, OutputSchedulerAction::Fired, &mut dispatcher)
            .unwrap();
        assert!(scheduler.pending_paced_target_present.is_some());

        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::RenderAttempted {
                    outcome: RenderAttemptOutcome::PipelineBusy,
                },
                &mut dispatcher,
            )
            .unwrap();
        assert!(scheduler.pending_paced_target_present.is_none());
        assert_eq!(scheduler.in_flight_paced_target_present, Some(predicted));

        scheduler
            .process(
                &mut state,
                OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::Presented(
                    test_constant_present_sample(predicted + Duration::from_millis(17), 2),
                )),
                &mut dispatcher,
            )
            .unwrap();

        assert_eq!(scheduler.snapshot().clock.safety_margin, Duration::from_micros(1500));
    }
}
