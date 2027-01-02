use std::{
    cmp::max,
    time::{Duration, Instant},
};

const DEFAULT_RENDER_BUDGET: Duration = Duration::from_millis(3);
const DEFAULT_SUBMIT_BUDGET: Duration = Duration::from_millis(1);
const DEFAULT_SAFETY_MARGIN: Duration = Duration::from_millis(1);
const SAFETY_MARGIN_BUMP: Duration = Duration::from_micros(500);
const SAFETY_MARGIN_DECAY_STEP: Duration = Duration::from_micros(100);
const SAFETY_MARGIN_DECAY_STREAK: u32 = 300;
const MAX_PACED_DISPATCH_LAG: Duration = Duration::from_millis(1);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameClockMode {
    Fixed,
    Variable,
    Passive,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestFrameReason {
    Damage,
    Animation,
    Input,
    CursorOnly,
    SurfaceCommit,
    ModeChange,
    RetryAfterPresent,
    Explicit,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VrrRange {
    pub min_refresh_millihz: u32,
    pub max_refresh_millihz: u32,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TimingHints {
    pub wants_low_latency: bool,
    pub min_next_present: Option<Instant>,
    pub max_next_present: Option<Instant>,
    pub cadence_hint: Option<Duration>,
    pub allow_immediate: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PresentFlags {
    pub zero_copy: bool,
    pub refresh_is_constant: bool,
    /// The flip was an async (tearing) flip.
    pub async_flip: bool,
    /// The present timestamp came from the kernel's monotonic clock.
    pub kernel_timestamp: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PresentPath {
    Composited,
    DirectScanout,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PresentTiming {
    pub path: PresentPath,
    pub scene_build_duration: Duration,
    pub render_submit_duration: Duration,
    pub commit_duration: Duration,
    pub submit_to_present: Option<Duration>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PresentSample {
    pub present_time: Instant,
    pub sequence: u64,
    pub flags: PresentFlags,
    pub timing: Option<PresentTiming>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClockDecision {
    pub target_present: Option<Instant>,
    pub latest_render_start: Instant,
    pub latest_submit_or_commit: Instant,
    pub mode: FrameClockMode,
    pub disposition: ClockDisposition,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClockDisposition {
    RenderNow,
    WaitUntil(Instant),
    MissedTarget,
    Skip,
}

#[derive(Clone, Debug)]
pub struct FrameClockStateSnapshot {
    pub mode: FrameClockMode,
    pub nominal_refresh_millihz: u32,
    pub vrr: Option<VrrRange>,
    pub vrr_enabled: bool,
    pub tearing: bool,
    pub pending_work: bool,
    pub target_present: Option<Instant>,
    pub latest_render_start: Option<Instant>,
    pub latest_submit_or_commit: Option<Instant>,
    pub last_present: Option<PresentSample>,
    pub render_budget: Duration,
    pub scene_build_budget: Duration,
    pub render_submit_budget: Duration,
    pub submit_budget: Duration,
    pub safety_margin: Duration,
    pub missed_frames: u64,
    pub last_deadline_miss_ns: Option<i128>,
    pub refresh_is_constant: bool,
}

#[derive(Clone, Debug)]
pub struct FrameClock {
    mode: FrameClockMode,
    nominal_refresh_millihz: u32,
    vrr: Option<VrrRange>,
    vrr_enabled: bool,
    tearing: bool,
    last_present: Option<PresentSample>,
    next_target_present: Option<Instant>,
    latest_render_start: Option<Instant>,
    latest_submit_or_commit: Option<Instant>,
    pending_work: bool,
    work_requested_at: Option<Instant>,
    no_present_until: Option<Instant>,
    target_is_ready_now: bool,
    target_is_vblank_paced: bool,
    timing_hints: TimingHints,
    render_budget: Duration,
    scene_build_budget: Duration,
    render_submit_budget: Duration,
    submit_budget: Duration,
    safety_margin: Duration,
    on_time_present_streak: u32,
    missed_frames: u64,
    last_deadline_miss_ns: Option<i128>,
    composited_scene_build_history: RollingDurationHistory,
    direct_scanout_scene_build_history: RollingDurationHistory,
    composited_render_submit_history: RollingDurationHistory,
    direct_scanout_render_submit_history: RollingDurationHistory,
    composited_submit_history: RollingDurationHistory,
    direct_scanout_submit_history: RollingDurationHistory,
}

impl Default for FrameClock {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameClock {
    pub fn new() -> Self {
        Self {
            mode: FrameClockMode::Fixed,
            nominal_refresh_millihz: 60_000,
            vrr: None,
            vrr_enabled: false,
            tearing: false,
            last_present: None,
            next_target_present: None,
            latest_render_start: None,
            latest_submit_or_commit: None,
            pending_work: false,
            work_requested_at: None,
            no_present_until: None,
            target_is_ready_now: false,
            target_is_vblank_paced: false,
            timing_hints: TimingHints::default(),
            render_budget: DEFAULT_RENDER_BUDGET,
            scene_build_budget: Duration::from_millis(1),
            render_submit_budget: Duration::from_millis(2),
            submit_budget: DEFAULT_SUBMIT_BUDGET,
            safety_margin: DEFAULT_SAFETY_MARGIN,
            on_time_present_streak: 0,
            missed_frames: 0,
            last_deadline_miss_ns: None,
            composited_scene_build_history: RollingDurationHistory::new(),
            direct_scanout_scene_build_history: RollingDurationHistory::new(),
            composited_render_submit_history: RollingDurationHistory::new(),
            direct_scanout_render_submit_history: RollingDurationHistory::new(),
            composited_submit_history: RollingDurationHistory::new(),
            direct_scanout_submit_history: RollingDurationHistory::new(),
        }
    }

    pub fn mode(&self) -> FrameClockMode {
        self.mode
    }

    pub fn pending_work(&self) -> bool {
        self.pending_work
    }

    pub fn request_frame(&mut self, reason: RequestFrameReason) {
        self.pending_work = true;
        self.work_requested_at.get_or_insert(Instant::now());
        self.merge_reason(reason);
        self.recompute_targets();
    }

    #[cfg(test)]
    pub(super) fn request_frame_at(&mut self, reason: RequestFrameReason, at: Instant) {
        self.pending_work = true;
        self.work_requested_at.get_or_insert(at);
        self.merge_reason(reason);
        self.recompute_targets_at(at);
    }

    pub fn target_is_vblank_paced(&self) -> bool {
        self.target_is_vblank_paced
    }

    pub fn observe_paced_present(&mut self, target_present: Instant, sample: &PresentSample) {
        if self.mode != FrameClockMode::Fixed
            || self.tearing
            || self.last_present.is_none()
            || !sample.flags.refresh_is_constant
            || sample.flags.async_flip
            || !sample.flags.kernel_timestamp
        {
            return;
        }
        let interval = self.nominal_interval();
        let half_interval = interval / 2;
        let max_margin = max(DEFAULT_SAFETY_MARGIN, half_interval);
        let late_by = sample
            .present_time
            .saturating_duration_since(target_present);
        if late_by >= half_interval {
            self.missed_frames = self.missed_frames.saturating_add(1);
            self.on_time_present_streak = 0;
            self.safety_margin = self
                .safety_margin
                .saturating_add(SAFETY_MARGIN_BUMP)
                .min(max_margin);
            self.recompute_targets();
        } else {
            self.on_time_present_streak = self.on_time_present_streak.saturating_add(1);
            if self.on_time_present_streak >= SAFETY_MARGIN_DECAY_STREAK {
                self.on_time_present_streak = 0;
                if self.safety_margin > DEFAULT_SAFETY_MARGIN {
                    self.safety_margin = self
                        .safety_margin
                        .saturating_sub(SAFETY_MARGIN_DECAY_STEP)
                        .max(DEFAULT_SAFETY_MARGIN);
                    self.recompute_targets();
                }
            }
        }
    }

    pub fn consume_pending_work(&mut self) {
        self.pending_work = false;
        self.work_requested_at = None;
        self.timing_hints = TimingHints::default();
        self.recompute_targets();
    }

    pub fn update_mode(&mut self, mode: FrameClockMode, nominal_refresh_millihz: u32) {
        let refresh_changed =
            nominal_refresh_millihz > 0 && nominal_refresh_millihz != self.nominal_refresh_millihz;
        if mode != self.mode || refresh_changed {
            // A present from the old mode or refresh says nothing about the new one.
            self.last_present = None;
            self.no_present_until = None;
            self.safety_margin = DEFAULT_SAFETY_MARGIN;
            self.on_time_present_streak = 0;
        }
        self.mode = mode;
        if nominal_refresh_millihz > 0 {
            self.nominal_refresh_millihz = nominal_refresh_millihz;
        }
        self.recompute_targets();
    }

    pub fn update_vrr_state(&mut self, vrr: Option<VrrRange>, enabled: bool) {
        self.vrr = vrr;
        self.vrr_enabled = enabled;
        self.recompute_targets();
    }

    /// Present the next frame as soon as the previous flip completes.
    /// The clock mode, including variable refresh, stays as it is.
    pub fn set_tearing(&mut self, tearing: bool) {
        if self.tearing == tearing {
            return;
        }
        self.tearing = tearing;
        self.recompute_targets();
    }

    pub fn update_timing_hints(&mut self, hints: TimingHints) {
        self.timing_hints = self.timing_hints.merge(hints);
        self.recompute_targets();
    }

    pub fn notify_presented(&mut self, sample: PresentSample) {
        if let Some(timing) = sample.timing {
            match timing.path {
                PresentPath::Composited => {
                    self.composited_scene_build_history
                        .push(timing.scene_build_duration);
                    self.composited_render_submit_history
                        .push(timing.render_submit_duration);
                    self.composited_submit_history.push(timing.commit_duration);
                }
                PresentPath::DirectScanout => {
                    self.direct_scanout_scene_build_history
                        .push(timing.scene_build_duration);
                    self.direct_scanout_render_submit_history
                        .push(timing.render_submit_duration);
                    self.direct_scanout_submit_history
                        .push(timing.commit_duration);
                }
            }
            self.refresh_budgets_from_measurements();
        }
        self.no_present_until = None;
        self.last_present = Some(sample);
        self.recompute_targets();
    }

    pub fn notify_no_present(&mut self, now: Instant) {
        let until = match (self.mode, self.last_present) {
            (FrameClockMode::Fixed, Some(last)) => {
                let interval = self.nominal_interval();
                let render_lead = self.clamped_render_lead(interval);
                let next_vblank = if last.present_time > now {
                    last.present_time
                } else {
                    let step_ns = interval.as_nanos().max(1);
                    let elapsed_ns = now.duration_since(last.present_time).as_nanos();
                    let steps = (elapsed_ns / step_ns) + 1;
                    let advance = Duration::from_nanos(
                        u64::try_from(steps.saturating_mul(step_ns)).unwrap_or(u64::MAX),
                    );
                    last.present_time
                        .checked_add(advance)
                        .unwrap_or(now + interval)
                };
                let first_render_start =
                    next_vblank.checked_sub(render_lead).unwrap_or(next_vblank);
                if first_render_start > now {
                    first_render_start
                } else {
                    next_vblank
                        .checked_add(interval)
                        .and_then(|v| v.checked_sub(render_lead))
                        .unwrap_or(now + interval)
                }
            }
            _ => now + self.default_cadence(),
        };
        self.no_present_until = Some(until);
        self.recompute_targets_at(now);
    }

    pub fn note_missed_frame(&mut self) {
        self.missed_frames = self.missed_frames.saturating_add(1);
        self.render_budget = max(self.render_budget, DEFAULT_RENDER_BUDGET + DEFAULT_SAFETY_MARGIN);
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        if !self.pending_work {
            return None;
        }
        self.latest_render_start
    }

    /// Predict the next presentation timestamp at or after `now`, even when `pending_work` is false
    /// (e.g. immediately after `FrameCompleted` when dispatching `KickOutput`).
    pub fn predict_next_present(&self, now: Instant) -> Instant {
        predict_next_present_parts(
            self.next_target_present,
            self.mode,
            self.nominal_refresh_millihz,
            self.last_present,
            now,
        )
    }

    pub fn refresh_is_constant(&self) -> bool {
        !matches!(self.mode, FrameClockMode::Variable) || !self.vrr_enabled
    }

    pub fn snapshot(&self) -> FrameClockStateSnapshot {
        FrameClockStateSnapshot {
            mode: self.mode,
            nominal_refresh_millihz: self.nominal_refresh_millihz,
            vrr: self.vrr,
            vrr_enabled: self.vrr_enabled,
            tearing: self.tearing,
            pending_work: self.pending_work,
            target_present: self.next_target_present,
            latest_render_start: self.latest_render_start,
            latest_submit_or_commit: self.latest_submit_or_commit,
            last_present: self.last_present,
            render_budget: self.render_budget,
            scene_build_budget: self.scene_build_budget,
            render_submit_budget: self.render_submit_budget,
            submit_budget: self.submit_budget,
            safety_margin: self.safety_margin,
            missed_frames: self.missed_frames,
            last_deadline_miss_ns: self.last_deadline_miss_ns,
            refresh_is_constant: self.refresh_is_constant(),
        }
    }

    pub fn decide(&mut self, now: Instant) -> ClockDecision {
        self.recompute_targets_at(now);
        let Some(latest_render_start) = self.latest_render_start else {
            return ClockDecision {
                target_present: self.next_target_present,
                latest_render_start: now,
                latest_submit_or_commit: now,
                mode: self.mode,
                disposition: ClockDisposition::Skip,
            };
        };
        let latest_submit_or_commit = self
            .latest_submit_or_commit
            .unwrap_or(latest_render_start + DEFAULT_SUBMIT_BUDGET);
        let disposition = if !self.pending_work {
            ClockDisposition::Skip
        } else if let Some(cooldown) = self.no_present_until.filter(|cooldown| {
            now < *cooldown
                && !self.timing_hints.allow_immediate
                && !self.timing_hints.wants_low_latency
        }) {
            ClockDisposition::WaitUntil(cooldown)
        } else if self.tearing
            || self.timing_hints.allow_immediate
            || self.timing_hints.wants_low_latency
            || self.target_is_ready_now
        {
            ClockDisposition::RenderNow
        } else if let Some(target_present) = self.next_target_present {
            if now >= target_present {
                self.last_deadline_miss_ns =
                    Some(now.duration_since(target_present).as_nanos() as i128);
                self.note_missed_frame();
                ClockDisposition::MissedTarget
            } else if now >= latest_render_start {
                ClockDisposition::RenderNow
            } else {
                ClockDisposition::WaitUntil(latest_render_start)
            }
        } else {
            ClockDisposition::RenderNow
        };
        ClockDecision {
            target_present: self.next_target_present,
            latest_render_start,
            latest_submit_or_commit,
            mode: self.mode,
            disposition,
        }
    }

    fn merge_reason(&mut self, reason: RequestFrameReason) {
        let hints = match reason {
            RequestFrameReason::Damage | RequestFrameReason::SurfaceCommit => {
                TimingHints::default()
            }
            RequestFrameReason::Animation => TimingHints {
                cadence_hint: Some(self.nominal_interval()),
                ..TimingHints::default()
            },
            RequestFrameReason::Input | RequestFrameReason::CursorOnly => {
                TimingHints { wants_low_latency: true, ..TimingHints::default() }
            }
            RequestFrameReason::ModeChange => {
                TimingHints { allow_immediate: true, ..TimingHints::default() }
            }
            RequestFrameReason::RetryAfterPresent | RequestFrameReason::Explicit => {
                TimingHints { allow_immediate: true, ..TimingHints::default() }
            }
        };
        self.timing_hints = self.timing_hints.merge(hints);
    }

    fn recompute_targets(&mut self) {
        self.recompute_targets_at(Instant::now());
    }

    fn recompute_targets_at(&mut self, now: Instant) {
        self.target_is_ready_now = false;
        self.target_is_vblank_paced = false;
        if !self.pending_work {
            self.next_target_present = None;
            self.latest_render_start = None;
            self.latest_submit_or_commit = None;
            return;
        }
        if let Some(cooldown) = self.no_present_until {
            if now >= cooldown
                || self.timing_hints.allow_immediate
                || self.timing_hints.wants_low_latency
            {
                self.no_present_until = None;
                if now >= cooldown {
                    self.work_requested_at = Some(
                        self.work_requested_at
                            .map_or(now, |req| max_instant(req, cooldown)),
                    );
                }
            } else {
                self.next_target_present = Some(cooldown);
                self.latest_render_start = Some(cooldown);
                self.latest_submit_or_commit = Some(cooldown);
                return;
            }
        }
        let req_now = self.work_requested_at.unwrap_or(now);
        if self.tearing {
            self.next_target_present = Some(now);
            self.latest_render_start = Some(now);
            self.latest_submit_or_commit = Some(now);
            return;
        }
        if matches!(self.mode, FrameClockMode::Passive) {
            if self.timing_hints.allow_immediate || self.timing_hints.wants_low_latency {
                self.next_target_present = None;
                self.latest_render_start = Some(now);
                self.latest_submit_or_commit = Some(now);
            } else {
                self.next_target_present = None;
                self.latest_render_start = None;
                self.latest_submit_or_commit = None;
            }
            return;
        }
        let Some(last_present) = self.last_present else {
            self.target_is_ready_now = true;
            self.next_target_present = Some(req_now);
            self.latest_render_start = Some(req_now);
            self.latest_submit_or_commit = Some(req_now);
            return;
        };
        let earliest_base = last_present.present_time;
        let cadence = self
            .timing_hints
            .cadence_hint
            .unwrap_or_else(|| self.default_cadence());
        let mut target_present =
            if self.timing_hints.allow_immediate || self.timing_hints.wants_low_latency {
                now
            } else if matches!(self.mode, FrameClockMode::Fixed) {
                let raw = earliest_base.checked_add(cadence).unwrap_or(req_now);
                if raw <= req_now {
                    let step_ns = cadence.as_nanos().max(1);
                    let elapsed_ns = req_now.saturating_duration_since(earliest_base).as_nanos();
                    let steps = (elapsed_ns / step_ns) + 1;
                    let advance = Duration::from_nanos(
                        u64::try_from(steps.saturating_mul(step_ns)).unwrap_or(u64::MAX),
                    );
                    earliest_base.checked_add(advance).unwrap_or(req_now)
                } else {
                    raw
                }
            } else {
                earliest_base.checked_add(cadence).unwrap_or(req_now)
            };
        if let Some(min_next_present) = self.timing_hints.min_next_present {
            target_present = max_instant(target_present, min_next_present);
        }
        if let Some(max_next_present) = self.timing_hints.max_next_present {
            target_present = target_present.min(max_next_present);
        }
        if matches!(self.mode, FrameClockMode::Variable) && self.vrr_enabled {
            if let Some(vrr) = self.vrr {
                let min_interval = refresh_interval(vrr.max_refresh_millihz);
                let max_interval = refresh_interval(vrr.min_refresh_millihz);
                let lower_bound = earliest_base
                    .checked_add(min_interval)
                    .unwrap_or(target_present);
                let upper_bound = max_instant(
                    earliest_base
                        .checked_add(max_interval)
                        .unwrap_or(target_present),
                    req_now,
                );
                target_present = max_instant(target_present, lower_bound).min(upper_bound);
                if req_now >= lower_bound
                    && self
                        .timing_hints
                        .min_next_present
                        .is_none_or(|m| req_now >= m)
                {
                    self.target_is_ready_now = true;
                    target_present = req_now;
                }
            }
        }
        let submit_lead = self.clamped_submit_lead(cadence);
        let render_lead = self.clamped_render_lead(cadence);
        let latest_submit_or_commit = target_present.checked_sub(submit_lead).unwrap_or(now);
        let latest_render_start = target_present.checked_sub(render_lead).unwrap_or(now);
        self.next_target_present = Some(target_present);
        self.latest_submit_or_commit = Some(latest_submit_or_commit);
        self.latest_render_start = Some(latest_render_start);
        self.target_is_vblank_paced = matches!(self.mode, FrameClockMode::Fixed)
            && !self.timing_hints.allow_immediate
            && !self.timing_hints.wants_low_latency
            && self.timing_hints.min_next_present.is_none()
            && self.timing_hints.max_next_present.is_none()
            && cadence == self.nominal_interval()
            && last_present.flags.refresh_is_constant
            && !last_present.flags.async_flip
            && last_present.flags.kernel_timestamp
            && req_now <= latest_render_start
            && now.saturating_duration_since(latest_render_start) <= MAX_PACED_DISPATCH_LAG;
    }

    fn max_lead_for_cadence(cadence: Duration) -> Duration {
        if cadence > Duration::from_millis(2) {
            cadence.saturating_sub(Duration::from_millis(1))
        } else {
            Duration::from_nanos((cadence.as_nanos() * 3 / 4) as u64)
        }
    }

    fn clamped_submit_lead(&self, cadence: Duration) -> Duration {
        (self.submit_budget + self.safety_margin).min(Self::max_lead_for_cadence(cadence))
    }

    fn clamped_render_lead(&self, cadence: Duration) -> Duration {
        (self.render_budget + self.submit_budget + self.safety_margin)
            .min(Self::max_lead_for_cadence(cadence))
    }

    pub(super) fn nominal_interval(&self) -> Duration {
        refresh_interval(self.nominal_refresh_millihz)
    }

    fn default_cadence(&self) -> Duration {
        match self.mode {
            FrameClockMode::Fixed => self.nominal_interval(),
            FrameClockMode::Variable => self
                .vrr
                .map(|vrr| refresh_interval(vrr.max_refresh_millihz))
                .unwrap_or_else(|| self.nominal_interval()),
            FrameClockMode::Passive => self.nominal_interval(),
        }
    }

    fn refresh_budgets_from_measurements(&mut self) {
        self.scene_build_budget = self
            .composited_scene_build_history
            .budget(Duration::from_millis(1))
            .max(
                self.direct_scanout_scene_build_history
                    .budget(Duration::from_millis(1)),
            );
        self.render_submit_budget = self
            .composited_render_submit_history
            .budget(Duration::from_millis(2))
            .max(
                self.direct_scanout_render_submit_history
                    .budget(Duration::ZERO),
            );
        self.render_budget = self.scene_build_budget + self.render_submit_budget;
        self.submit_budget = self
            .composited_submit_history
            .budget(DEFAULT_SUBMIT_BUDGET)
            .max(
                self.direct_scanout_submit_history
                    .budget(DEFAULT_SUBMIT_BUDGET),
            );
    }
}

#[derive(Clone, Debug)]
struct RollingDurationHistory {
    envelope: Option<Duration>,
}

impl RollingDurationHistory {
    fn new() -> Self {
        Self { envelope: None }
    }

    fn push(&mut self, duration: Duration) {
        self.envelope = Some(match self.envelope {
            None => duration,
            Some(current) if duration >= current => duration,
            Some(current) => {
                // Slow 1/16th decay toward the lower sample so one-off spikes subside.
                let decayed_ns = (current
                    .as_nanos()
                    .saturating_mul(15)
                    .saturating_add(duration.as_nanos()))
                    / 16;
                Duration::from_nanos(u64::try_from(decayed_ns).unwrap_or(u64::MAX))
            }
        });
    }

    fn budget(&self, default: Duration) -> Duration {
        self.envelope.unwrap_or(default)
    }
}

fn refresh_interval(refresh_millihz: u32) -> Duration {
    if refresh_millihz == 0 {
        return Duration::from_millis(16);
    }
    Duration::from_nanos((1_000_000_000_000u64 / u64::from(refresh_millihz)).max(1))
}

fn predict_next_present_parts(
    target_present: Option<Instant>,
    mode: FrameClockMode,
    nominal_refresh_millihz: u32,
    last_present: Option<PresentSample>,
    now: Instant,
) -> Instant {
    if let Some(target) = target_present.filter(|t| *t >= now) {
        return target;
    }
    if nominal_refresh_millihz > 0 {
        let interval = refresh_interval(nominal_refresh_millihz);
        if mode == FrameClockMode::Fixed {
            if let Some(last) = last_present {
                if last.present_time >= now {
                    return last.present_time.checked_add(interval).unwrap_or(now);
                }
                let elapsed = now.saturating_duration_since(last.present_time);
                let steps = (elapsed.as_nanos() / interval.as_nanos().max(1)) as u64 + 1;
                let advance = Duration::from_nanos(
                    (u128::from(steps) * interval.as_nanos()).min(u128::from(u64::MAX)) as u64,
                );
                return last.present_time.checked_add(advance).unwrap_or(now);
            }
        }
        return now + interval;
    }
    now
}

pub(crate) fn predict_next_present_from_snapshot(
    clock: &FrameClockStateSnapshot,
    now: Instant,
) -> Instant {
    predict_next_present_parts(
        clock.target_present,
        clock.mode,
        clock.nominal_refresh_millihz,
        clock.last_present,
        now,
    )
}

fn max_instant(lhs: Instant, rhs: Instant) -> Instant {
    if lhs >= rhs {
        lhs
    } else {
        rhs
    }
}

impl TimingHints {
    pub fn merge(self, other: Self) -> Self {
        Self {
            wants_low_latency: self.wants_low_latency || other.wants_low_latency,
            min_next_present: merge_min_present(self.min_next_present, other.min_next_present),
            max_next_present: merge_max_present(self.max_next_present, other.max_next_present),
            cadence_hint: other.cadence_hint.or(self.cadence_hint),
            allow_immediate: self.allow_immediate || other.allow_immediate,
        }
    }
}

fn merge_min_present(lhs: Option<Instant>, rhs: Option<Instant>) -> Option<Instant> {
    match (lhs, rhs) {
        (Some(lhs), Some(rhs)) => Some(max_instant(lhs, rhs)),
        (Some(lhs), None) => Some(lhs),
        (None, Some(rhs)) => Some(rhs),
        (None, None) => None,
    }
}

fn merge_max_present(lhs: Option<Instant>, rhs: Option<Instant>) -> Option<Instant> {
    match (lhs, rhs) {
        (Some(lhs), Some(rhs)) => Some(lhs.min(rhs)),
        (Some(lhs), None) => Some(lhs),
        (None, Some(rhs)) => Some(rhs),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_at(present_time: Instant) -> PresentSample {
        PresentSample {
            present_time,
            sequence: 1,
            flags: PresentFlags {
                zero_copy: false,
                refresh_is_constant: true,
                async_flip: false,
                kernel_timestamp: true,
            },
            timing: None,
        }
    }

    #[test]
    fn mode_or_refresh_change_forgets_the_last_present() {
        let mut clock = FrameClock::new();
        clock.update_mode(FrameClockMode::Fixed, 60_000);
        clock.notify_presented(sample_at(Instant::now()));
        assert!(clock.snapshot().last_present.is_some());

        clock.update_mode(FrameClockMode::Passive, 60_000);
        assert!(clock.snapshot().last_present.is_none());

        clock.update_mode(FrameClockMode::Fixed, 60_000);
        clock.notify_presented(sample_at(Instant::now()));
        clock.update_mode(FrameClockMode::Fixed, 144_000);
        assert!(clock.snapshot().last_present.is_none());
    }

    #[test]
    fn same_mode_keeps_the_last_present() {
        let mut clock = FrameClock::new();
        clock.update_mode(FrameClockMode::Fixed, 60_000);
        clock.notify_presented(sample_at(Instant::now()));
        clock.update_mode(FrameClockMode::Fixed, 60_000);
        clock.update_mode(FrameClockMode::Fixed, 0);
        assert!(clock.snapshot().last_present.is_some());
    }

    #[test]
    fn fixed_mode_waits_until_render_deadline() {
        let mut clock = FrameClock::new();
        clock.update_mode(FrameClockMode::Fixed, 60_000);
        let now = Instant::now();
        clock.notify_presented(PresentSample {
            present_time: now,
            sequence: 1,
            flags: PresentFlags {
                zero_copy: false,
                refresh_is_constant: true,
                async_flip: false,
                kernel_timestamp: true,
            },
            timing: None,
        });
        clock.request_frame(RequestFrameReason::Damage);
        let decision = clock.decide(now);
        assert!(matches!(
            decision.disposition,
            ClockDisposition::WaitUntil(_) | ClockDisposition::RenderNow
        ));
        assert!(decision.target_present.is_some());
    }

    #[test]
    fn input_requests_can_render_immediately() {
        let mut clock = FrameClock::new();
        clock.request_frame(RequestFrameReason::Input);
        let decision = clock.decide(Instant::now());
        assert_eq!(decision.disposition, ClockDisposition::RenderNow);
    }

    #[test]
    fn mode_change_renders_immediately_on_a_variable_output() {
        let mut clock = FrameClock::new();
        clock.update_mode(FrameClockMode::Variable, 60_000);
        clock.update_vrr_state(
            Some(VrrRange { min_refresh_millihz: 48_000, max_refresh_millihz: 144_000 }),
            true,
        );
        clock.request_frame(RequestFrameReason::ModeChange);
        assert_eq!(clock.decide(Instant::now()).disposition, ClockDisposition::RenderNow);
    }

    #[test]
    fn first_frame_bootstraps_immediately_without_present_history() {
        let now = Instant::now();
        let mut clock = FrameClock::new();
        clock.update_mode(FrameClockMode::Fixed, 60_000);
        clock.request_frame(RequestFrameReason::Damage);
        let decision = clock.decide(now);
        assert_eq!(decision.disposition, ClockDisposition::RenderNow);
        assert!(decision.target_present.is_some_and(|target| {
            target >= now && target.duration_since(now) < Duration::from_millis(2)
        }));
    }

    #[test]
    fn variable_mode_reports_non_constant_refresh() {
        let mut clock = FrameClock::new();
        clock.update_mode(FrameClockMode::Variable, 144_000);
        clock.update_vrr_state(
            Some(VrrRange { min_refresh_millihz: 48_000, max_refresh_millihz: 144_000 }),
            true,
        );
        assert!(!clock.refresh_is_constant());
    }

    #[test]
    fn measured_histories_raise_budgets() {
        let mut clock = FrameClock::new();
        clock.notify_presented(PresentSample {
            present_time: Instant::now(),
            sequence: 1,
            flags: PresentFlags {
                zero_copy: false,
                refresh_is_constant: true,
                async_flip: false,
                kernel_timestamp: true,
            },
            timing: Some(PresentTiming {
                path: PresentPath::Composited,
                scene_build_duration: Duration::from_millis(2),
                render_submit_duration: Duration::from_millis(5),
                commit_duration: Duration::from_millis(3),
                submit_to_present: Some(Duration::from_millis(15)),
            }),
        });

        assert!(clock.render_budget >= Duration::from_millis(7));
        assert!(clock.scene_build_budget >= Duration::from_millis(2));
        assert!(clock.render_submit_budget >= Duration::from_millis(5));
        assert_eq!(clock.submit_budget, Duration::from_millis(3));
    }

    #[test]
    fn mixed_refresh_outputs_compute_independent_deadlines() {
        let base = Instant::now();
        let mut clock_60 = FrameClock::new();
        let mut clock_144 = FrameClock::new();
        clock_60.update_mode(FrameClockMode::Fixed, 60_000);
        clock_144.update_mode(FrameClockMode::Fixed, 144_000);
        for clock in [&mut clock_60, &mut clock_144] {
            clock.notify_presented(PresentSample {
                present_time: base,
                sequence: 1,
                flags: PresentFlags {
                    zero_copy: false,
                    refresh_is_constant: true,
                    async_flip: false,
                    kernel_timestamp: true,
                },
                timing: None,
            });
            clock.request_frame(RequestFrameReason::Damage);
        }

        let d60 = clock_60.decide(base);
        let d144 = clock_144.decide(base);
        assert!(d60.target_present.is_some() && d144.target_present.is_some());
        assert!(d144.target_present.unwrap() < d60.target_present.unwrap());
        assert!(d144.latest_render_start < d60.latest_render_start);
    }

    #[test]
    fn fixed_mode_ignores_long_present_gap_for_cadence() {
        let base = Instant::now();
        let mut clock = FrameClock::new();
        clock.update_mode(FrameClockMode::Fixed, 60_000);
        clock.notify_presented(PresentSample {
            present_time: base,
            sequence: 1,
            flags: PresentFlags {
                zero_copy: false,
                refresh_is_constant: true,
                async_flip: false,
                kernel_timestamp: true,
            },
            timing: None,
        });
        clock.notify_presented(PresentSample {
            present_time: base + Duration::from_secs(1),
            sequence: 2,
            flags: PresentFlags {
                zero_copy: false,
                refresh_is_constant: true,
                async_flip: false,
                kernel_timestamp: true,
            },
            timing: None,
        });
        clock.request_frame(RequestFrameReason::Damage);

        let decision = clock.decide(base + Duration::from_secs(1));
        let target = decision.target_present.expect("target present");
        assert!(target <= base + Duration::from_secs(1) + refresh_interval(60_000));
    }

    #[test]
    fn variable_mode_clamps_targets_into_vrr_window() {
        let base = Instant::now();
        let mut clock = FrameClock::new();
        clock.update_mode(FrameClockMode::Variable, 144_000);
        clock.update_vrr_state(
            Some(VrrRange { min_refresh_millihz: 48_000, max_refresh_millihz: 144_000 }),
            true,
        );
        clock.notify_presented(PresentSample {
            present_time: base,
            sequence: 1,
            flags: PresentFlags {
                zero_copy: false,
                refresh_is_constant: false,
                async_flip: false,
                kernel_timestamp: true,
            },
            timing: None,
        });
        clock.update_timing_hints(TimingHints {
            cadence_hint: Some(Duration::from_millis(100)),
            ..TimingHints::default()
        });
        clock.request_frame(RequestFrameReason::Animation);

        let decision = clock.decide(base);
        let target = decision.target_present.expect("target present");
        assert!(target >= base + refresh_interval(144_000));
        assert!(target <= base + refresh_interval(48_000));
    }

    fn presented_at(present_time: Instant) -> PresentSample {
        PresentSample {
            present_time,
            sequence: 1,
            flags: PresentFlags {
                zero_copy: false,
                refresh_is_constant: true,
                async_flip: false,
                kernel_timestamp: true,
            },
            timing: None,
        }
    }

    #[test]
    fn tearing_renders_before_the_fixed_deadline_and_clears_back_to_it() {
        let base = Instant::now();
        let mut clock = FrameClock::new();
        clock.update_mode(FrameClockMode::Fixed, 60_000);
        clock.notify_presented(presented_at(base));
        clock.request_frame(RequestFrameReason::Damage);

        let paced = clock.decide(base);
        let ClockDisposition::WaitUntil(deadline) = paced.disposition else {
            panic!("fixed mode waits for the render deadline, got {:?}", paced.disposition);
        };
        assert!(deadline > base);

        clock.set_tearing(true);
        assert_eq!(clock.decide(base).disposition, ClockDisposition::RenderNow);
        assert_eq!(clock.mode(), FrameClockMode::Fixed);
        assert_eq!(
            clock.decide(base + Duration::from_secs(2)).disposition,
            ClockDisposition::RenderNow
        );
        assert_eq!(clock.snapshot().missed_frames, 0);

        clock.set_tearing(false);
        let restored = clock.decide(base);
        assert!(matches!(restored.disposition, ClockDisposition::WaitUntil(when) if when > base));
    }

    #[test]
    fn tearing_skips_the_vrr_minimum_interval() {
        let base = Instant::now();
        let mut clock = FrameClock::new();
        clock.update_mode(FrameClockMode::Variable, 144_000);
        clock.update_vrr_state(
            Some(VrrRange { min_refresh_millihz: 48_000, max_refresh_millihz: 144_000 }),
            true,
        );
        clock.notify_presented(presented_at(base));
        clock.request_frame(RequestFrameReason::Damage);
        clock.update_timing_hints(TimingHints {
            cadence_hint: Some(Duration::from_millis(1)),
            ..TimingHints::default()
        });

        let paced = clock.decide(base);
        let min_interval = refresh_interval(144_000);
        assert!(paced
            .target_present
            .is_some_and(|target| target >= base + min_interval));

        clock.set_tearing(true);
        let tearing = clock.decide(base);
        assert_eq!(tearing.disposition, ClockDisposition::RenderNow);
        assert_eq!(clock.mode(), FrameClockMode::Variable);
        assert!(!clock.refresh_is_constant());
        assert!(tearing
            .target_present
            .is_some_and(|target| target < base + min_interval));
    }

    #[test]
    fn passive_mode_only_renders_for_explicit_immediate_work() {
        let now = Instant::now();
        let mut clock = FrameClock::new();
        clock.update_mode(FrameClockMode::Passive, 60_000);
        clock.request_frame(RequestFrameReason::Damage);
        assert_eq!(clock.decide(now).disposition, ClockDisposition::Skip);

        let mut explicit_clock = FrameClock::new();
        explicit_clock.update_mode(FrameClockMode::Passive, 60_000);
        explicit_clock.request_frame(RequestFrameReason::Explicit);
        assert_eq!(explicit_clock.decide(now).disposition, ClockDisposition::RenderNow);
    }

    #[test]
    fn missed_target_widens_budget_and_reports_miss_amount() {
        let base = Instant::now();
        let mut clock = FrameClock::new();
        clock.update_mode(FrameClockMode::Fixed, 60_000);
        clock.notify_presented(PresentSample {
            present_time: base,
            sequence: 1,
            flags: PresentFlags {
                zero_copy: false,
                refresh_is_constant: true,
                async_flip: false,
                kernel_timestamp: true,
            },
            timing: None,
        });
        let before = clock.snapshot().render_budget;
        clock.request_frame(RequestFrameReason::Damage);
        let decision = clock.decide(base + Duration::from_millis(50));
        assert_eq!(decision.disposition, ClockDisposition::MissedTarget);
        let after = clock.snapshot();
        assert!(after.render_budget >= before);
        assert!(after.last_deadline_miss_ns.is_some());
    }

    #[test]
    fn budget_envelope_decays_after_one_off_spike() {
        let base = Instant::now();
        let mut clock = FrameClock::new();
        let push_sample = |clock: &mut FrameClock, seq: u64, commit_duration: Duration| {
            clock.notify_presented(PresentSample {
                present_time: base + Duration::from_millis(seq * 16),
                sequence: seq,
                flags: PresentFlags {
                    zero_copy: false,
                    refresh_is_constant: true,
                    async_flip: false,
                    kernel_timestamp: true,
                },
                timing: Some(PresentTiming {
                    path: PresentPath::Composited,
                    scene_build_duration: Duration::from_millis(1),
                    render_submit_duration: Duration::from_millis(1),
                    commit_duration,
                    submit_to_present: Some(Duration::from_millis(12)),
                }),
            });
        };

        push_sample(&mut clock, 1, Duration::from_millis(10));
        assert_eq!(clock.snapshot().submit_budget, Duration::from_millis(10));

        for seq in 2..=33 {
            push_sample(&mut clock, seq, Duration::from_millis(1));
        }
        assert!(clock.snapshot().submit_budget < Duration::from_millis(3));
    }

    #[test]
    fn high_refresh_240hz_lead_time_clamps_below_interval() {
        let base = Instant::now();
        let mut clock = FrameClock::new();
        clock.update_mode(FrameClockMode::Fixed, 240_000);
        clock.notify_presented(presented_at(base));
        clock.request_frame(RequestFrameReason::Damage);

        let decision = clock.decide(base);
        assert!(
            matches!(decision.disposition, ClockDisposition::WaitUntil(deadline) if deadline > base),
            "expected WaitUntil(> base) for 240Hz, got {:?}",
            decision.disposition
        );
    }

    #[test]
    fn no_present_paces_next_damage_without_overwriting_last_present() {
        let base = Instant::now();
        let now = base;
        let mut clock = FrameClock::new();
        clock.update_mode(FrameClockMode::Fixed, 60_000);
        clock.notify_presented(presented_at(base));
        clock.notify_no_present(now);
        clock.request_frame(RequestFrameReason::Damage);

        let decision = clock.decide(now);
        let ClockDisposition::WaitUntil(until) = decision.disposition else {
            panic!("expected WaitUntil after NoPresent, got {:?}", decision.disposition);
        };
        assert!(until > now);
        assert_eq!(clock.snapshot().last_present.unwrap().present_time, base);

        let expiry = clock.decide(until);
        assert_eq!(expiry.disposition, ClockDisposition::RenderNow);
        assert_eq!(clock.snapshot().missed_frames, 0);
    }

    #[test]
    fn vrr_uses_min_interval_and_post_idle_wakeup_is_not_missed_target() {
        let base1 = Instant::now();
        let base2 = base1 + Duration::from_millis(20);
        let mut clock = FrameClock::new();
        clock.update_mode(FrameClockMode::Variable, 144_000);
        clock.update_vrr_state(
            Some(VrrRange { min_refresh_millihz: 48_000, max_refresh_millihz: 144_000 }),
            true,
        );
        clock.notify_presented(presented_at(base1));
        clock.notify_presented(presented_at(base2));
        clock.request_frame(RequestFrameReason::Damage);

        let decision = clock.decide(base2);
        assert_eq!(decision.target_present, Some(base2 + refresh_interval(144_000)));

        clock.consume_pending_work();
        let idle_base = Instant::now() - Duration::from_millis(100);
        clock.notify_presented(presented_at(idle_base));
        clock.request_frame(RequestFrameReason::Damage);
        let wakeup = clock.decide(Instant::now());
        assert_eq!(wakeup.disposition, ClockDisposition::RenderNow);
        assert_eq!(clock.snapshot().missed_frames, 0);
    }

    #[test]
    fn fixed_mode_post_idle_wakeup_snaps_forward_without_missed_target() {
        let now = Instant::now();
        let mut clock = FrameClock::new();
        clock.update_mode(FrameClockMode::Fixed, 60_000);
        clock.notify_presented(presented_at(now - Duration::from_millis(200)));
        clock.request_frame(RequestFrameReason::Damage);

        let decision = clock.decide(now);
        assert_eq!(clock.snapshot().missed_frames, 0);
        assert!(decision.target_present > Some(now));
    }

    #[test]
    fn predict_next_present_advances_fixed_vblank_cadence_and_uses_target_when_present() {
        let base = Instant::now();
        let mut clock = FrameClock::new();
        clock.update_mode(FrameClockMode::Fixed, 60_000);
        let interval = refresh_interval(60_000);

        // Without last_present or target_present, returns now + interval.
        assert_eq!(clock.predict_next_present(base), base + interval);

        // With last_present and pending_work == false, steps forward on fixed cadence.
        clock.notify_presented(presented_at(base));
        assert!(!clock.pending_work());
        assert_eq!(clock.predict_next_present(base), base + interval);
        assert_eq!(
            clock.predict_next_present(base + interval + Duration::from_millis(2)),
            base + Duration::from_nanos((2 * interval.as_nanos()) as u64)
        );
        // Snapshot helper matches FrameClock::predict_next_present.
        let snap = clock.snapshot();
        assert_eq!(
            predict_next_present_from_snapshot(&snap, base + interval + Duration::from_millis(2)),
            base + Duration::from_nanos((2 * interval.as_nanos()) as u64)
        );

        // When target_present >= now, target_present wins.
        let explicit_target = base + Duration::from_millis(7);
        clock.request_frame(RequestFrameReason::Damage);
        clock.next_target_present = Some(explicit_target);
        assert_eq!(clock.predict_next_present(base), explicit_target);
        assert_eq!(predict_next_present_from_snapshot(&clock.snapshot(), base), explicit_target);

        // Variable mode without target_present >= now uses now + interval.
        clock.consume_pending_work();
        clock.update_mode(FrameClockMode::Variable, 120_000);
        assert_eq!(clock.predict_next_present(base), base + refresh_interval(120_000));

        // 0 Hz returns now.
        clock.nominal_refresh_millihz = 0;
        assert_eq!(clock.predict_next_present(base), base);
    }

    #[test]
    fn target_is_vblank_paced_only_for_on_time_fixed_grid_requests() {
        let base = Instant::now();
        let interval = refresh_interval(60_000);
        let target_present = base + interval;

        // Bootstrap (last_present == None) -> false.
        let mut clock = FrameClock::new();
        clock.update_mode(FrameClockMode::Fixed, 60_000);
        clock.request_frame_at(RequestFrameReason::Damage, base);
        assert_eq!(clock.decide(base).disposition, ClockDisposition::RenderNow);
        assert!(!clock.target_is_vblank_paced());
        clock.consume_pending_work();

        // Fixed mode after notify_presented(base) with on-time Damage / SurfaceCommit / Animation -> true.
        clock.notify_presented(presented_at(base));
        for reason in [
            RequestFrameReason::Damage,
            RequestFrameReason::SurfaceCommit,
            RequestFrameReason::Animation,
        ] {
            clock.request_frame_at(reason, base + Duration::from_millis(1));
            let expected_start = clock
                .snapshot()
                .latest_render_start
                .expect("latest_render_start");
            assert_eq!(clock.decide(expected_start).disposition, ClockDisposition::RenderNow);
            assert!(clock.target_is_vblank_paced());
            assert_eq!(
                clock
                    .decide(expected_start + Duration::from_micros(500))
                    .disposition,
                ClockDisposition::RenderNow
            );
            assert!(clock.target_is_vblank_paced());
            clock.consume_pending_work();
            assert!(!clock.target_is_vblank_paced());
        }

        // Late-arriving damage (requested after latest_render_start, before target_present) -> false.
        clock.request_frame_at(
            RequestFrameReason::Damage,
            target_present - Duration::from_millis(1),
        );
        assert_eq!(
            clock
                .decide(target_present - Duration::from_millis(1))
                .disposition,
            ClockDisposition::RenderNow
        );
        assert!(!clock.target_is_vblank_paced());
        clock.consume_pending_work();

        // Dispatch/event-loop stall (> MAX_PACED_DISPATCH_LAG past latest_render_start) -> false.
        clock.request_frame_at(RequestFrameReason::Damage, base + Duration::from_millis(1));
        let expected_start = clock
            .snapshot()
            .latest_render_start
            .expect("latest_render_start");
        assert_eq!(
            clock
                .decide(expected_start + Duration::from_millis(2))
                .disposition,
            ClockDisposition::RenderNow
        );
        assert!(!clock.target_is_vblank_paced());
        clock.consume_pending_work();

        // last_present with async_flip: true -> false.
        let mut async_sample = presented_at(base);
        async_sample.flags.async_flip = true;
        clock.notify_presented(async_sample);
        clock.request_frame_at(RequestFrameReason::Damage, base + Duration::from_millis(1));
        let expected_start = clock
            .snapshot()
            .latest_render_start
            .expect("latest_render_start");
        assert_eq!(clock.decide(expected_start).disposition, ClockDisposition::RenderNow);
        assert!(!clock.target_is_vblank_paced());
        clock.consume_pending_work();

        // last_present with kernel_timestamp: false -> false.
        let mut non_kernel_sample = presented_at(base);
        non_kernel_sample.flags.kernel_timestamp = false;
        clock.notify_presented(non_kernel_sample);
        clock.request_frame_at(RequestFrameReason::Damage, base + Duration::from_millis(1));
        let expected_start = clock
            .snapshot()
            .latest_render_start
            .expect("latest_render_start");
        assert_eq!(clock.decide(expected_start).disposition, ClockDisposition::RenderNow);
        assert!(!clock.target_is_vblank_paced());
        clock.consume_pending_work();

        // Restore valid constant-refresh kernel-timestamp last_present.
        clock.notify_presented(presented_at(base));

        // Immediate/low-latency reasons -> false.
        for reason in [
            RequestFrameReason::Input,
            RequestFrameReason::CursorOnly,
            RequestFrameReason::ModeChange,
            RequestFrameReason::RetryAfterPresent,
            RequestFrameReason::Explicit,
        ] {
            clock.request_frame_at(reason, base + Duration::from_millis(1));
            assert_eq!(
                clock.decide(base + Duration::from_millis(1)).disposition,
                ClockDisposition::RenderNow
            );
            assert!(!clock.target_is_vblank_paced());
            clock.consume_pending_work();
        }

        // TimingHints with min_next_present or non-nominal cadence_hint -> false.
        clock.request_frame_at(RequestFrameReason::Damage, base + Duration::from_millis(1));
        clock.update_timing_hints(TimingHints {
            min_next_present: Some(target_present),
            ..TimingHints::default()
        });
        assert_eq!(
            clock
                .decide(target_present - Duration::from_millis(5))
                .disposition,
            ClockDisposition::RenderNow
        );
        assert!(!clock.target_is_vblank_paced());
        clock.consume_pending_work();

        clock.request_frame_at(RequestFrameReason::Damage, base + Duration::from_millis(1));
        clock.update_timing_hints(TimingHints {
            cadence_hint: Some(Duration::from_millis(8)),
            ..TimingHints::default()
        });
        assert_eq!(
            clock.decide(base + Duration::from_millis(4)).disposition,
            ClockDisposition::RenderNow
        );
        assert!(!clock.target_is_vblank_paced());
        clock.consume_pending_work();

        // tearing == true -> false.
        clock.set_tearing(true);
        clock.request_frame_at(RequestFrameReason::Damage, base + Duration::from_millis(1));
        assert_eq!(
            clock.decide(base + Duration::from_millis(1)).disposition,
            ClockDisposition::RenderNow
        );
        assert!(!clock.target_is_vblank_paced());
        clock.consume_pending_work();
        clock.set_tearing(false);

        // Variable mode -> false.
        clock.update_mode(FrameClockMode::Variable, 144_000);
        clock.update_vrr_state(
            Some(VrrRange { min_refresh_millihz: 48_000, max_refresh_millihz: 144_000 }),
            true,
        );
        let mut vrr_sample = presented_at(base);
        vrr_sample.flags.refresh_is_constant = false;
        clock.notify_presented(vrr_sample);
        clock.request_frame_at(RequestFrameReason::Damage, base + Duration::from_millis(1));
        let vrr_start = clock
            .snapshot()
            .latest_render_start
            .expect("latest_render_start");
        assert_eq!(clock.decide(vrr_start).disposition, ClockDisposition::RenderNow);
        assert!(!clock.target_is_vblank_paced());
        clock.consume_pending_work();

        // Passive mode -> false.
        clock.update_mode(FrameClockMode::Passive, 60_000);
        clock.request_frame_at(RequestFrameReason::Damage, base + Duration::from_millis(1));
        assert_eq!(
            clock.decide(base + Duration::from_millis(1)).disposition,
            ClockDisposition::Skip
        );
        assert!(!clock.target_is_vblank_paced());
        clock.consume_pending_work();
    }

    #[test]
    fn observe_paced_present_bumps_safety_margin_on_late_present_and_caps_at_half_interval() {
        let base = Instant::now();
        let interval = refresh_interval(60_000);
        let max_margin = max(DEFAULT_SAFETY_MARGIN, interval / 2);
        let target = base + interval;

        let mut clock = FrameClock::new();
        clock.update_mode(FrameClockMode::Fixed, 60_000);
        clock.notify_presented(presented_at(base));
        clock.request_frame_at(RequestFrameReason::Damage, base + Duration::from_millis(1));
        let initial_start = clock
            .snapshot()
            .latest_render_start
            .expect("initial latest_render_start");
        assert_eq!(clock.snapshot().safety_margin, DEFAULT_SAFETY_MARGIN);

        let late_sample = presented_at(target + interval);
        clock.observe_paced_present(target, &late_sample);
        assert_eq!(clock.snapshot().safety_margin, Duration::from_micros(1500));
        assert_eq!(clock.snapshot().missed_frames, 1);
        let bumped_start = clock
            .snapshot()
            .latest_render_start
            .expect("bumped latest_render_start");
        assert_eq!(initial_start.duration_since(bumped_start), Duration::from_micros(500));

        for _ in 0..30 {
            clock.observe_paced_present(target, &late_sample);
        }
        assert_eq!(clock.snapshot().safety_margin, max_margin);
        assert_eq!(max_margin, Duration::from_nanos(8_333_333));
        let capped_start = clock
            .snapshot()
            .latest_render_start
            .expect("capped latest_render_start");
        assert_eq!(initial_start.duration_since(capped_start), max_margin - DEFAULT_SAFETY_MARGIN);
    }

    #[test]
    fn observe_paced_present_ignores_small_vblank_jitter_and_decays_after_streak() {
        let base = Instant::now();
        let interval = refresh_interval(60_000);
        let target = base + interval;

        let mut clock = FrameClock::new();
        clock.update_mode(FrameClockMode::Fixed, 60_000);
        clock.notify_presented(presented_at(base));

        // Bump once from 1ms to 1.5ms.
        clock.observe_paced_present(target, &presented_at(target + interval));
        assert_eq!(clock.snapshot().safety_margin, Duration::from_micros(1500));

        // 299 on-time presents (including +400µs jitter) keep safety_margin at 1.5ms.
        for i in 0..299 {
            let sample_time = if i % 2 == 0 { target + Duration::from_micros(400) } else { target };
            clock.observe_paced_present(target, &presented_at(sample_time));
            assert_eq!(clock.snapshot().safety_margin, Duration::from_micros(1500));
        }

        // 300th on-time present decays safety_margin by 100µs to 1.4ms.
        clock.observe_paced_present(target, &presented_at(target + Duration::from_micros(400)));
        assert_eq!(clock.snapshot().safety_margin, Duration::from_micros(1400));

        // Feed enough streaks to hit the floor and verify it never goes below DEFAULT_SAFETY_MARGIN.
        for _ in 0..(SAFETY_MARGIN_DECAY_STREAK * 10) {
            clock.observe_paced_present(target, &presented_at(target));
        }
        assert_eq!(clock.snapshot().safety_margin, DEFAULT_SAFETY_MARGIN);
    }

    #[test]
    fn observe_paced_present_ignores_non_kernel_async_vrr_and_mode_change() {
        let base = Instant::now();
        let interval = refresh_interval(60_000);
        let target = base + interval;

        let mut clock = FrameClock::new();
        clock.update_mode(FrameClockMode::Fixed, 60_000);
        clock.notify_presented(presented_at(base));

        let mut non_kernel = presented_at(target + interval);
        non_kernel.flags.kernel_timestamp = false;
        clock.observe_paced_present(target, &non_kernel);
        assert_eq!(clock.snapshot().safety_margin, DEFAULT_SAFETY_MARGIN);
        assert_eq!(clock.snapshot().missed_frames, 0);

        let mut async_flip = presented_at(target + interval);
        async_flip.flags.async_flip = true;
        clock.observe_paced_present(target, &async_flip);
        assert_eq!(clock.snapshot().safety_margin, DEFAULT_SAFETY_MARGIN);
        assert_eq!(clock.snapshot().missed_frames, 0);

        let mut non_constant = presented_at(target + interval);
        non_constant.flags.refresh_is_constant = false;
        clock.observe_paced_present(target, &non_constant);
        assert_eq!(clock.snapshot().safety_margin, DEFAULT_SAFETY_MARGIN);
        assert_eq!(clock.snapshot().missed_frames, 0);

        // Bump once legitimately, then change refresh rate.
        clock.observe_paced_present(target, &presented_at(target + interval));
        assert_eq!(clock.snapshot().safety_margin, Duration::from_micros(1500));
        assert_eq!(clock.snapshot().missed_frames, 1);

        clock.update_mode(FrameClockMode::Fixed, 120_000);
        assert_eq!(clock.snapshot().safety_margin, DEFAULT_SAFETY_MARGIN);
        assert!(clock.snapshot().last_present.is_none());

        // Stale late sample after mode/refresh change is ignored because last_present is None.
        clock.observe_paced_present(target, &presented_at(target + interval));
        assert_eq!(clock.snapshot().safety_margin, DEFAULT_SAFETY_MARGIN);
        assert_eq!(clock.snapshot().missed_frames, 1);
    }
}
