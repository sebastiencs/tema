use std::time::{Duration, Instant};

use crate::state::WorkspaceId;

use super::track::{Easing, RetargetableTrack, TrackStatus, UnitValue};

/// Fixed matte-black gap between adjacent workspaces during a horizontal slide (logical px).
pub const WORKSPACE_DIVIDER_LOGICAL_PX: i32 = 16;
/// macOS-style logarithmic rubberband stiffness constant `c` in `f(x, d) = (x * d * c) / (d + c * x)`.
pub const RUBBERBAND_STIFFNESS: f64 = 0.55;
/// Normalized offset epsilon below which tracking smoothing or rebound spring settles.
pub const TRACKING_SETTLE_EPSILON: f64 = 0.0005;

/// Asymptotic rubberband curve: maps positive overscroll `x >= 0` with slide distance `d > 0`
/// into `[0, d)` via `(x * d * c) / (d + c * x)`. Returns `0.0` for `x <= 0` or `d <= 0`.
pub fn rubberband_distance(overscroll: f64, distance: f64) -> f64 {
    if !overscroll.is_finite() || !distance.is_finite() || overscroll <= 0.0 || distance <= 0.0 {
        return 0.0;
    }
    (overscroll * distance * RUBBERBAND_STIFFNESS) / (distance + RUBBERBAND_STIFFNESS * overscroll)
}

/// Velocity-adaptive exponential smoothing factor `1 - exp(-dt_s / tau(speed))`
/// where `speed_px_per_ms = velocity.abs()`.
/// Fast flicks (`>= 2.0 px/ms`) use `tau = 0.008 s` (low latency);
/// slow precision drags (`<= 0.1 px/ms`) use `tau = 0.022 s` (smooths 90 Hz input at 120-240 Hz),
/// linearly interpolated in between.
pub fn adaptive_tracking_alpha(dt_seconds: f64, speed_px_per_ms: f64) -> f64 {
    if !dt_seconds.is_finite() || !speed_px_per_ms.is_finite() || dt_seconds <= 0.0 {
        return 0.0;
    }
    let speed = speed_px_per_ms.abs();
    let t = ((speed - 0.1) / (2.0 - 0.1)).clamp(0.0, 1.0);
    let tau = 0.022 + (0.008 - 0.022) * t;
    (1.0 - (-dt_seconds / tau).exp()).clamp(0.0, 1.0)
}

/// Direction of a group-scoped workspace switch.
///
/// `Next` moves toward a later workspace in the group: the incoming workspace enters from the
/// right and the outgoing workspace leaves to the left. `Previous` mirrors that.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkspaceTransitionDirection {
    Next,
    Previous,
}

/// Output-local slide and fade for one workspace. Logical layout is unchanged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WorkspaceMotion {
    pub translation_x: i32,
    pub alpha: u8,
}

impl WorkspaceMotion {
    pub const IDENTITY: Self = Self { translation_x: 0, alpha: u8::MAX };

    pub fn is_identity(self) -> bool {
        self.translation_x == 0 && self.alpha == u8::MAX
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TransitionPhase {
    Pending {
        goal: UnitValue,
    },
    Running,
    Paused {
        goal: UnitValue,
    },
    /// Progress follows a touchpad swipe. The clocks do not run until `request_goal`.
    Tracking,
    /// Damped spring returning an edge-rubberbanded workspace back to normalized offset `0.0`.
    Rebounding,
    /// Preserves `Rebounding` across `pause()` / `resume()`.
    PausedRebounding,
}

/// One live slide shared by every output in a workspace group.
///
/// The outgoing workspace and the incoming workspace each keep a progress value. Progress `0`
/// leaves `from` in place and `to` offscreen. Progress `1` leaves `to` in place and `from`
/// offscreen. The two values share a direction, and each one is sampled on its own clock. The
/// animation pump is the only caller that starts or samples those clocks.
#[derive(Clone, Copy, Debug)]
pub struct WorkspaceGroupTransition {
    from: WorkspaceId,
    to: WorkspaceId,
    direction: WorkspaceTransitionDirection,
    outgoing: UnitValue,
    incoming: UnitValue,
    from_offset_at_zero: f64,
    from_offset_at_one: f64,
    from_alpha_at_zero: f64,
    from_alpha_at_one: f64,
    from_swipe: bool,
    rubberband: bool,
    tracked_target: f64,
    tracked_current: f64,
    tracked_velocity_px_ms: f64,
    last_sample_time: Option<Instant>,
    rebound_velocity: f64,
    outgoing_track: RetargetableTrack,
    incoming_track: RetargetableTrack,
    outgoing_duration: Duration,
    incoming_duration: Duration,
    goal: UnitValue,
    phase: TransitionPhase,
}

fn direction_sign(direction: WorkspaceTransitionDirection) -> f64 {
    match direction {
        WorkspaceTransitionDirection::Next => 1.0,
        WorkspaceTransitionDirection::Previous => -1.0,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkspaceTransitionAdvance {
    Unchanged,
    Started,
    Progressed,
    Finished,
}

impl WorkspaceGroupTransition {
    pub fn pending(
        from: WorkspaceId,
        to: WorkspaceId,
        direction: WorkspaceTransitionDirection,
    ) -> Self {
        Self {
            from,
            to,
            direction,
            outgoing: UnitValue::ZERO,
            incoming: UnitValue::ZERO,
            from_offset_at_zero: 0.0,
            from_offset_at_one: -direction_sign(direction),
            from_alpha_at_zero: 1.0,
            from_alpha_at_one: 0.0,
            from_swipe: false,
            rubberband: false,
            tracked_target: 0.0,
            tracked_current: 0.0,
            tracked_velocity_px_ms: 0.0,
            last_sample_time: None,
            rebound_velocity: 0.0,
            outgoing_track: RetargetableTrack::settled(UnitValue::ZERO),
            incoming_track: RetargetableTrack::settled(UnitValue::ZERO),
            outgoing_duration: Duration::ZERO,
            incoming_duration: Duration::ZERO,
            goal: UnitValue::ONE,
            phase: TransitionPhase::Pending { goal: UnitValue::ONE },
        }
    }

    pub fn from_swipe(self) -> bool {
        self.from_swipe
    }

    pub fn interrupted(
        from: WorkspaceId,
        to: WorkspaceId,
        direction: WorkspaceTransitionDirection,
        from_start_offset: f64,
        from_start_alpha: UnitValue,
    ) -> Self {
        let mut transition = Self::pending(from, to, direction);
        transition.from_offset_at_zero = from_start_offset.clamp(-1.0, 1.0);
        transition.from_alpha_at_zero = from_start_alpha.as_f64();
        transition
    }

    pub fn tracking_interrupted(
        from: WorkspaceId,
        to: WorkspaceId,
        direction: WorkspaceTransitionDirection,
        from_start_offset: f64,
        from_start_alpha: UnitValue,
    ) -> Self {
        let mut transition =
            Self::interrupted(from, to, direction, from_start_offset, from_start_alpha);
        transition.from_swipe = true;
        transition.phase = TransitionPhase::Tracking;
        transition
    }

    /// Current signed normalized horizontal offset in `[-1.0, 1.0]` and alpha in `[0.0, 1.0]`.
    pub fn normalized_offset_and_alpha(self, workspace_id: WorkspaceId) -> (f64, UnitValue) {
        if self.rubberband {
            if workspace_id == self.from {
                let offset =
                    (-direction_sign(self.direction) * self.tracked_current).clamp(-1.0, 1.0);
                return (offset, UnitValue::ONE);
            }
            return (0.0, UnitValue::ONE);
        }
        if workspace_id == self.from {
            let t = self.outgoing.as_f64();
            let offset = (self.from_offset_at_zero
                + (self.from_offset_at_one - self.from_offset_at_zero) * t)
                .clamp(-1.0, 1.0);
            let alpha = UnitValue::saturating_from_f64(
                self.from_alpha_at_zero + (self.from_alpha_at_one - self.from_alpha_at_zero) * t,
            );
            (offset, alpha)
        } else if workspace_id == self.to {
            let sign = direction_sign(self.direction);
            let offset = (sign * (1.0 - self.incoming.as_f64())).clamp(-1.0, 1.0);
            (offset, self.incoming)
        } else {
            (0.0, UnitValue::ONE)
        }
    }

    pub fn from_workspace(self) -> WorkspaceId {
        self.from
    }

    pub fn to_workspace(self) -> WorkspaceId {
        self.to
    }

    pub fn direction(self) -> WorkspaceTransitionDirection {
        self.direction
    }

    /// Outgoing progress. It matches the incoming progress while both clocks use the same timing.
    pub fn progress(self) -> UnitValue {
        self.outgoing
    }

    pub fn incoming_progress(self) -> UnitValue {
        self.incoming
    }

    pub fn goal(self) -> UnitValue {
        self.goal
    }

    pub fn involves(self, workspace_id: WorkspaceId) -> bool {
        workspace_id == self.from || workspace_id == self.to
    }

    pub fn needs_frames(self) -> bool {
        match self.phase {
            TransitionPhase::Paused { .. } | TransitionPhase::PausedRebounding => false,
            TransitionPhase::Tracking => {
                (self.tracked_current - self.tracked_target).abs() > TRACKING_SETTLE_EPSILON
            }
            TransitionPhase::Pending { .. }
            | TransitionPhase::Running
            | TransitionPhase::Rebounding => true,
        }
    }

    /// A slide held by a touchpad swipe at progress 0, aimed at `to`.
    pub fn tracking(
        from: WorkspaceId,
        to: WorkspaceId,
        direction: WorkspaceTransitionDirection,
    ) -> Self {
        let mut transition = Self::pending(from, to, direction);
        transition.from_swipe = true;
        transition.phase = TransitionPhase::Tracking;
        transition
    }

    /// An edge-rubberbanded swipe held on `workspace` with no neighbor in `direction`.
    pub fn tracking_rubberband(
        workspace: WorkspaceId,
        direction: WorkspaceTransitionDirection,
    ) -> Self {
        let mut transition = Self::tracking(workspace, workspace, direction);
        transition.rubberband = true;
        transition
    }

    pub fn is_tracking(self) -> bool {
        self.phase == TransitionPhase::Tracking
    }

    pub fn is_rubberband(self) -> bool {
        self.rubberband
    }

    /// Place both workspaces at `progress`. Only a tracking transition moves;
    /// returns whether the sampled progress changed.
    pub fn set_tracked_progress(&mut self, progress: UnitValue) -> bool {
        if self.phase != TransitionPhase::Tracking {
            return false;
        }
        let value = progress.as_f64();
        self.tracked_target = value;
        self.tracked_current = value;
        let changed = self.outgoing != progress || self.incoming != progress;
        self.outgoing = progress;
        self.incoming = progress;
        self.outgoing_track = RetargetableTrack::settled(progress);
        self.incoming_track = RetargetableTrack::settled(progress);
        changed
    }

    /// Update the smoothed tracking target in `[0.0, 1.0]` and current finger speed in px/ms.
    /// Returns whether the target moved or `tracked_current` still needs smoothing frames.
    pub fn set_tracked_target(&mut self, target: f64, velocity_px_ms: f64) -> bool {
        if self.phase != TransitionPhase::Tracking {
            return false;
        }
        let target = if target.is_nan() { 0.0 } else { target.clamp(0.0, 1.0) };
        let target_changed = (self.tracked_target - target).abs() > 1e-6;
        self.tracked_target = target;
        self.tracked_velocity_px_ms = if velocity_px_ms.is_finite() { velocity_px_ms } else { 0.0 };
        target_changed
            || (self.tracked_current - self.tracked_target).abs() > TRACKING_SETTLE_EPSILON
    }

    /// Switch an edge-rubberbanded transition into its damped rebound spring back to `0.0`.
    /// Returns `true` if already settled, in which case the caller can drop the transition.
    pub fn begin_rebound(&mut self, initial_velocity_norm_per_s: f64) -> bool {
        let velocity =
            if initial_velocity_norm_per_s.is_finite() { initial_velocity_norm_per_s } else { 0.0 };
        self.phase = TransitionPhase::Rebounding;
        self.last_sample_time = None;
        self.rebound_velocity = velocity;
        self.tracked_target = 0.0;
        if self.tracked_current.abs() <= TRACKING_SETTLE_EPSILON && velocity.abs() <= 0.01 {
            self.tracked_current = 0.0;
            self.rebound_velocity = 0.0;
            return true;
        }
        false
    }

    /// Retarget an active tracking swipe when crossing `0.0` onto the opposite neighbor or edge.
    pub fn retarget_tracking(
        &mut self,
        to: WorkspaceId,
        direction: WorkspaceTransitionDirection,
        rubberband: bool,
    ) {
        self.to = to;
        self.direction = direction;
        self.rubberband = rubberband;
        self.from_offset_at_zero = 0.0;
        self.from_offset_at_one = -direction_sign(direction);
        self.from_alpha_at_zero = 1.0;
        self.from_alpha_at_one = 0.0;
        self.tracked_current = 0.0;
        self.tracked_target = 0.0;
        self.outgoing = UnitValue::ZERO;
        self.incoming = UnitValue::ZERO;
        self.outgoing_track = RetargetableTrack::settled(UnitValue::ZERO);
        self.incoming_track = RetargetableTrack::settled(UnitValue::ZERO);
        self.last_sample_time = None;
        self.rebound_velocity = 0.0;
    }

    /// Aim both workspaces at `goal` without moving the sampled progress.
    ///
    /// `true` means both workspaces already show that goal and the caller can drop the transition.
    pub fn request_goal(&mut self, goal: UnitValue) -> bool {
        if goal == UnitValue::ZERO
            && (self.from_offset_at_zero != 0.0 || self.from_alpha_at_zero != 1.0)
        {
            let (cur_offset, cur_alpha) = self.normalized_offset_and_alpha(self.from);
            self.from_offset_at_zero = 0.0;
            self.from_offset_at_one = cur_offset;
            self.from_alpha_at_zero = 1.0;
            self.from_alpha_at_one = cur_alpha.as_f64();
            self.outgoing = UnitValue::ONE;
            self.outgoing_track = RetargetableTrack::settled(UnitValue::ONE);
        } else if goal == UnitValue::ONE {
            let sign = direction_sign(self.direction);
            if self.from_offset_at_one != -sign || self.from_alpha_at_one != 0.0 {
                let (cur_offset, cur_alpha) = self.normalized_offset_and_alpha(self.from);
                self.from_offset_at_zero = cur_offset;
                self.from_offset_at_one = -sign;
                self.from_alpha_at_zero = cur_alpha.as_f64();
                self.from_alpha_at_one = 0.0;
                self.outgoing = UnitValue::ZERO;
                self.outgoing_track = RetargetableTrack::settled(UnitValue::ZERO);
            }
        }
        self.goal = goal;
        self.phase = TransitionPhase::Pending { goal };
        self.outgoing == goal && self.incoming == goal
    }

    pub fn pause(&mut self) {
        match self.phase {
            TransitionPhase::Paused { .. }
            | TransitionPhase::PausedRebounding
            | TransitionPhase::Tracking => return,
            TransitionPhase::Rebounding => {
                self.last_sample_time = None;
                self.phase = TransitionPhase::PausedRebounding;
            }
            TransitionPhase::Pending { .. } | TransitionPhase::Running => {
                self.phase = TransitionPhase::Paused { goal: self.goal };
            }
        }
    }

    pub fn resume(&mut self) {
        match self.phase {
            TransitionPhase::Paused { goal } => {
                self.phase = TransitionPhase::Pending { goal };
            }
            TransitionPhase::PausedRebounding => {
                self.phase = TransitionPhase::Rebounding;
            }
            _ => {}
        }
    }

    pub fn motion_for(self, workspace_id: WorkspaceId, output_width: i32) -> WorkspaceMotion {
        self.motion_for_with_divider(workspace_id, output_width, 0)
    }

    pub fn motion_for_with_divider(
        self,
        workspace_id: WorkspaceId,
        output_width: i32,
        divider_px: i32,
    ) -> WorkspaceMotion {
        let width = output_width.max(0);
        if self.rubberband {
            if workspace_id == self.from {
                return WorkspaceMotion {
                    translation_x: (-direction_sign(self.direction)
                        * self.tracked_current
                        * f64::from(width))
                    .round() as i32,
                    alpha: u8::MAX,
                };
            }
            return WorkspaceMotion::IDENTITY;
        }
        let stride = width.saturating_add(divider_px.max(0));
        if workspace_id == self.from {
            let (offset, alpha) = self.normalized_offset_and_alpha(self.from);
            return WorkspaceMotion {
                translation_x: (offset * f64::from(stride)).round() as i32,
                alpha: alpha.lerp_u8(0, u8::MAX),
            };
        }
        if workspace_id == self.to {
            return WorkspaceMotion {
                translation_x: (direction_sign(self.direction)
                    * (1.0 - self.incoming.as_f64())
                    * f64::from(stride))
                .round() as i32,
                alpha: self.incoming.lerp_u8(0, u8::MAX),
            };
        }
        WorkspaceMotion::IDENTITY
    }

    /// Output-local X coordinate of the `divider_px`-wide matte-black gap strictly between
    /// `from` and `to`, or `None` when not visible or during edge rubberbanding.
    pub fn divider_x(self, output_width: i32, divider_px: i32) -> Option<i32> {
        if self.rubberband || self.from == self.to || output_width <= 0 || divider_px <= 0 {
            return None;
        }
        let x = match self.direction {
            WorkspaceTransitionDirection::Next => {
                let from_x = self
                    .motion_for_with_divider(self.from, output_width, divider_px)
                    .translation_x;
                from_x + output_width
            }
            WorkspaceTransitionDirection::Previous => {
                let to_x = self
                    .motion_for_with_divider(self.to, output_width, divider_px)
                    .translation_x;
                to_x + output_width
            }
        };
        (x < output_width && x + divider_px > 0).then_some(x)
    }

    pub fn advance(&mut self, now: Instant, full_duration: Duration) -> WorkspaceTransitionAdvance {
        self.advance_with_easing(now, full_duration, Easing::Linear)
    }

    pub fn advance_with_easing(
        &mut self,
        now: Instant,
        full_duration: Duration,
        easing: Easing,
    ) -> WorkspaceTransitionAdvance {
        self.advance_sides(now, full_duration, easing, full_duration, easing)
    }

    /// Sample the outgoing workspace on `(from_duration, from_easing)` and the incoming workspace
    /// on `(to_duration, to_easing)`.
    pub fn advance_sides(
        &mut self,
        now: Instant,
        from_duration: Duration,
        from_easing: Easing,
        to_duration: Duration,
        to_easing: Easing,
    ) -> WorkspaceTransitionAdvance {
        match self.phase {
            TransitionPhase::Paused { .. } | TransitionPhase::PausedRebounding => {
                return WorkspaceTransitionAdvance::Unchanged;
            }
            TransitionPhase::Tracking => {
                if !self.needs_frames() {
                    return WorkspaceTransitionAdvance::Unchanged;
                }
                let dt = if let Some(prev) = self.last_sample_time {
                    if now <= prev {
                        return WorkspaceTransitionAdvance::Unchanged;
                    }
                    now.duration_since(prev).as_secs_f64().clamp(0.001, 0.05)
                } else {
                    1.0 / 120.0
                };
                self.last_sample_time = Some(now);
                let alpha = adaptive_tracking_alpha(dt, self.tracked_velocity_px_ms);
                self.tracked_current += (self.tracked_target - self.tracked_current) * alpha;
                if (self.tracked_current - self.tracked_target).abs() <= TRACKING_SETTLE_EPSILON {
                    self.tracked_current = self.tracked_target;
                    self.last_sample_time = None;
                }
                if !self.rubberband {
                    let u = UnitValue::saturating_from_f64(self.tracked_current);
                    self.outgoing = u;
                    self.incoming = u;
                    self.outgoing_track = RetargetableTrack::settled(u);
                    self.incoming_track = RetargetableTrack::settled(u);
                }
                return WorkspaceTransitionAdvance::Progressed;
            }
            TransitionPhase::Rebounding => {
                let dt = if let Some(prev) = self.last_sample_time {
                    if now <= prev {
                        return WorkspaceTransitionAdvance::Unchanged;
                    }
                    now.duration_since(prev).as_secs_f64().clamp(0.001, 0.033)
                } else {
                    1.0 / 120.0
                };
                self.last_sample_time = Some(now);
                let stiffness: f64 = 280.0;
                let damping = 2.0 * stiffness.sqrt();
                let accel = -stiffness * self.tracked_current - damping * self.rebound_velocity;
                self.rebound_velocity += accel * dt;
                self.tracked_current += self.rebound_velocity * dt;
                if self.tracked_current.abs() <= TRACKING_SETTLE_EPSILON
                    && self.rebound_velocity.abs() <= 0.01
                {
                    self.tracked_current = 0.0;
                    self.rebound_velocity = 0.0;
                    return WorkspaceTransitionAdvance::Finished;
                }
                return WorkspaceTransitionAdvance::Progressed;
            }
            TransitionPhase::Pending { .. } | TransitionPhase::Running => {}
        }
        let goal = match self.phase {
            TransitionPhase::Pending { goal } => goal,
            TransitionPhase::Running => self.goal,
            _ => unreachable!(),
        };
        self.goal = goal;
        if matches!(self.phase, TransitionPhase::Pending { .. }) {
            let outgoing_done = start_side(
                &mut self.outgoing,
                &mut self.outgoing_track,
                &mut self.outgoing_duration,
                goal,
                now,
                from_duration,
                from_easing,
            );
            let incoming_done = start_side(
                &mut self.incoming,
                &mut self.incoming_track,
                &mut self.incoming_duration,
                goal,
                now,
                to_duration,
                to_easing,
            );
            if outgoing_done && incoming_done {
                return WorkspaceTransitionAdvance::Finished;
            }
            self.phase = TransitionPhase::Running;
            return WorkspaceTransitionAdvance::Started;
        }
        let outgoing = sample_side(
            &mut self.outgoing,
            &mut self.outgoing_track,
            &mut self.outgoing_duration,
            goal,
            now,
            from_duration,
            from_easing,
        );
        let incoming = sample_side(
            &mut self.incoming,
            &mut self.incoming_track,
            &mut self.incoming_duration,
            goal,
            now,
            to_duration,
            to_easing,
        );
        if self.outgoing == goal && self.incoming == goal {
            return WorkspaceTransitionAdvance::Finished;
        }
        if outgoing || incoming {
            WorkspaceTransitionAdvance::Progressed
        } else {
            WorkspaceTransitionAdvance::Unchanged
        }
    }
}

fn start_side(
    progress: &mut UnitValue,
    track: &mut RetargetableTrack,
    applied_duration: &mut Duration,
    goal: UnitValue,
    now: Instant,
    full_duration: Duration,
    easing: Easing,
) -> bool {
    *applied_duration = full_duration;
    if *progress == goal || full_duration.is_zero() {
        *progress = goal;
        return true;
    }
    let duration = remaining_duration(*progress, goal, full_duration);
    if duration.is_zero() {
        *progress = goal;
        return true;
    }
    *track = RetargetableTrack::start_timed(*progress, goal, now, duration, easing);
    false
}

fn sample_side(
    progress: &mut UnitValue,
    track: &mut RetargetableTrack,
    applied_duration: &mut Duration,
    goal: UnitValue,
    now: Instant,
    full_duration: Duration,
    easing: Easing,
) -> bool {
    if *progress == goal {
        return false;
    }
    if full_duration.is_zero() {
        *progress = goal;
        *applied_duration = full_duration;
        return true;
    }
    if *applied_duration != full_duration || track.goal() != goal || track.easing() != easing {
        *applied_duration = full_duration;
        let duration = remaining_duration(*progress, goal, full_duration);
        track.retarget_timed(goal, now, duration, easing);
    }
    let sample = track.sample_mut(now);
    let changed = sample.value != *progress;
    *progress = if sample.status == TrackStatus::Settled { goal } else { sample.value };
    changed || *progress == goal
}

fn remaining_duration(progress: UnitValue, goal: UnitValue, full_duration: Duration) -> Duration {
    let distance = if goal >= progress {
        goal.saturating_sub(progress)
    } else {
        progress.saturating_sub(goal)
    };
    distance.scale_duration(full_duration)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use {
        super::{
            adaptive_tracking_alpha, rubberband_distance, WorkspaceGroupTransition,
            WorkspaceMotion, WorkspaceTransitionAdvance, WorkspaceTransitionDirection,
            WORKSPACE_DIVIDER_LOGICAL_PX,
        },
        crate::{state::WorkspaceId, visual_animation::UnitValue},
    };

    fn pair() -> (WorkspaceId, WorkspaceId) {
        (WorkspaceId::from(1usize), WorkspaceId::from(2usize))
    }

    fn pending(direction: WorkspaceTransitionDirection) -> WorkspaceGroupTransition {
        let (from, to) = pair();
        WorkspaceGroupTransition::pending(from, to, direction)
    }

    #[test]
    fn pending_transition_is_fully_outgoing_before_the_clock_starts() {
        let (from, to) = pair();
        let transition = pending(WorkspaceTransitionDirection::Next);
        assert_eq!(transition.progress(), UnitValue::ZERO);
        assert_eq!(
            transition.motion_for(from, 800),
            WorkspaceMotion { translation_x: 0, alpha: 255 }
        );
        assert_eq!(
            transition.motion_for(to, 800),
            WorkspaceMotion { translation_x: 800, alpha: 0 }
        );
        assert!(transition.needs_frames());
    }

    #[test]
    fn previous_direction_enters_from_the_left() {
        let (from, to) = pair();
        let transition = pending(WorkspaceTransitionDirection::Previous);
        assert_eq!(transition.motion_for(to, 500).translation_x, -500);
        assert_eq!(transition.motion_for(from, 500).translation_x, 0);
    }

    #[test]
    fn midpoint_slides_and_fades_both_workspaces() {
        let (from, to) = pair();
        let mut transition = pending(WorkspaceTransitionDirection::Next);
        let now = Instant::now();
        assert_eq!(
            transition.advance(now, Duration::from_millis(200)),
            WorkspaceTransitionAdvance::Started
        );
        assert_eq!(transition.progress(), UnitValue::ZERO);
        assert_eq!(
            transition.advance(now + Duration::from_millis(100), Duration::from_millis(200)),
            WorkspaceTransitionAdvance::Progressed
        );
        let outgoing = transition.motion_for(from, 200);
        let incoming = transition.motion_for(to, 200);
        assert!(outgoing.translation_x < 0 && outgoing.translation_x > -200);
        assert!(incoming.translation_x > 0 && incoming.translation_x < 200);
        assert!(outgoing.alpha > 0 && outgoing.alpha < 255);
        assert!(incoming.alpha > 0 && incoming.alpha < 255);
        assert_eq!(outgoing.translation_x, -incoming.translation_x);
    }

    #[test]
    fn completion_settles_on_the_incoming_workspace() {
        let (from, to) = pair();
        let mut transition = pending(WorkspaceTransitionDirection::Next);
        let now = Instant::now();
        assert_eq!(
            transition.advance(now, Duration::from_millis(200)),
            WorkspaceTransitionAdvance::Started
        );
        assert_eq!(
            transition.advance(now + Duration::from_millis(200), Duration::from_millis(200)),
            WorkspaceTransitionAdvance::Finished
        );
        assert_eq!(transition.progress(), UnitValue::ONE);
        assert_eq!(transition.motion_for(from, 100).alpha, 0);
        assert_eq!(
            transition.motion_for(to, 100),
            WorkspaceMotion { translation_x: 0, alpha: 255 }
        );
    }

    #[test]
    fn reverse_keeps_the_current_progress_and_uses_the_remaining_distance() {
        let (from, to) = pair();
        let mut transition = pending(WorkspaceTransitionDirection::Next);
        let now = Instant::now();
        let duration = Duration::from_millis(200);
        transition.advance(now, duration);
        transition.advance(now + Duration::from_millis(100), duration);
        let mid = transition.progress();
        assert!(!transition.request_goal(UnitValue::ZERO));
        assert_eq!(transition.progress(), mid);
        assert_eq!(
            transition.advance(now + Duration::from_millis(100), duration),
            WorkspaceTransitionAdvance::Started
        );
        assert_eq!(transition.progress(), mid);
        assert_eq!(
            transition.advance(now + Duration::from_millis(200), duration),
            WorkspaceTransitionAdvance::Finished
        );
        assert_eq!(transition.progress(), UnitValue::ZERO);
        assert_eq!(transition.motion_for(from, 80).translation_x, 0);
        assert_eq!(transition.motion_for(to, 80).alpha, 0);
    }

    #[test]
    fn forward_retarget_continues_toward_the_incoming_workspace() {
        let mut transition = pending(WorkspaceTransitionDirection::Next);
        let now = Instant::now();
        let duration = Duration::from_millis(100);
        transition.advance(now, duration);
        transition.advance(now + Duration::from_millis(40), duration);
        transition.request_goal(UnitValue::ZERO);
        transition.advance(now + Duration::from_millis(40), duration);
        transition.advance(now + Duration::from_millis(60), duration);
        let reversed = transition.progress();
        assert!(reversed < UnitValue::ONE);
        assert!(!transition.request_goal(UnitValue::ONE));
        assert_eq!(transition.progress(), reversed);
        transition.advance(now + Duration::from_millis(60), duration);
        assert_eq!(
            transition.advance(now + duration + Duration::from_millis(60), duration),
            WorkspaceTransitionAdvance::Finished
        );
        assert_eq!(transition.progress(), UnitValue::ONE);
    }

    #[test]
    fn zero_duration_finishes_on_the_current_goal() {
        let mut transition = pending(WorkspaceTransitionDirection::Next);
        assert_eq!(
            transition.advance(Instant::now(), Duration::ZERO),
            WorkspaceTransitionAdvance::Finished
        );
        assert_eq!(transition.progress(), UnitValue::ONE);
    }

    #[test]
    fn pause_and_resume_do_not_consume_inactive_time() {
        let mut transition = pending(WorkspaceTransitionDirection::Next);
        let now = Instant::now();
        let duration = Duration::from_millis(200);
        transition.advance(now, duration);
        transition.advance(now + Duration::from_millis(50), duration);
        let paused = transition.progress();
        transition.pause();
        assert!(!transition.needs_frames());
        assert_eq!(
            transition.advance(now + Duration::from_millis(10_000), duration),
            WorkspaceTransitionAdvance::Unchanged
        );
        assert_eq!(transition.progress(), paused);
        transition.resume();
        assert_eq!(
            transition.advance(now + Duration::from_millis(10_000), duration),
            WorkspaceTransitionAdvance::Started
        );
        assert_eq!(transition.progress(), paused);
        assert_eq!(
            transition.advance(now + Duration::from_millis(10_100), duration),
            WorkspaceTransitionAdvance::Progressed
        );
        assert!(transition.progress() > paused);
        assert!(transition.progress() < UnitValue::ONE);
    }

    #[test]
    fn incoming_clock_finishes_before_the_outgoing_clock() {
        let (from, to) = pair();
        let mut transition = pending(WorkspaceTransitionDirection::Next);
        let now = Instant::now();
        let linear = crate::visual_animation::Easing::Linear;
        assert_eq!(
            transition.advance_sides(
                now,
                Duration::from_millis(200),
                linear,
                Duration::from_millis(100),
                linear,
            ),
            WorkspaceTransitionAdvance::Started
        );
        assert_eq!(
            transition.advance_sides(
                now + Duration::from_millis(100),
                Duration::from_millis(200),
                linear,
                Duration::from_millis(100),
                linear,
            ),
            WorkspaceTransitionAdvance::Progressed
        );
        assert_eq!(transition.incoming_progress(), UnitValue::ONE);
        assert!(transition.progress() > UnitValue::ZERO && transition.progress() < UnitValue::ONE);
        assert_eq!(transition.motion_for(to, 200).translation_x, 0);
        assert_eq!(transition.motion_for(to, 200).alpha, 255);
        assert!(transition.motion_for(from, 200).translation_x < 0);
        assert_eq!(
            transition.advance_sides(
                now + Duration::from_millis(200),
                Duration::from_millis(200),
                linear,
                Duration::from_millis(100),
                linear,
            ),
            WorkspaceTransitionAdvance::Finished
        );
    }

    #[test]
    fn tracking_holds_progress_until_a_goal_is_requested() {
        let (from, to) = pair();
        let mut transition =
            WorkspaceGroupTransition::tracking(from, to, WorkspaceTransitionDirection::Next);
        let now = Instant::now();
        assert!(!transition.needs_frames());
        let half = UnitValue::saturating_from_ratio(1, 2);
        assert!(transition.set_tracked_progress(half));
        assert_eq!(transition.progress(), half);
        assert_eq!(transition.motion_for(to, 200).translation_x, 100);
        assert_eq!(
            transition.advance(now + Duration::from_secs(10), Duration::from_millis(200)),
            WorkspaceTransitionAdvance::Unchanged
        );
        transition.pause();
        assert!(transition.is_tracking());
        transition.resume();
        assert!(transition.is_tracking());
    }

    #[test]
    fn release_from_tracking_continues_from_the_finger_position() {
        let (_, to) = pair();
        let mut transition =
            WorkspaceGroupTransition::tracking(pair().0, to, WorkspaceTransitionDirection::Next);
        let half = UnitValue::saturating_from_ratio(1, 2);
        let now = Instant::now();
        transition.set_tracked_progress(half);
        assert!(!transition.request_goal(UnitValue::ONE));
        assert_eq!(
            transition.advance(now, Duration::from_millis(200)),
            WorkspaceTransitionAdvance::Started
        );
        assert_eq!(transition.progress(), half);
        assert_eq!(
            transition.advance(now + Duration::from_millis(100), Duration::from_millis(200)),
            WorkspaceTransitionAdvance::Finished
        );
        assert_eq!(transition.progress(), UnitValue::ONE);
    }

    #[test]
    fn set_tracked_progress_ignores_a_running_transition() {
        let mut transition = pending(WorkspaceTransitionDirection::Next);
        assert!(!transition.set_tracked_progress(UnitValue::saturating_from_ratio(1, 2)));
        assert_eq!(transition.progress(), UnitValue::ZERO);
    }

    #[test]
    fn interrupted_transition_preserves_outgoing_offset_and_reverses_without_jump() {
        let a = WorkspaceId::from(1usize);
        let b = WorkspaceId::from(2usize);
        let c = WorkspaceId::from(3usize);
        let duration = Duration::from_millis(200);
        let now = Instant::now();

        let mut first = WorkspaceGroupTransition::pending(a, b, WorkspaceTransitionDirection::Next);
        assert_eq!(first.advance(now, duration), WorkspaceTransitionAdvance::Started);
        assert_eq!(
            first.advance(now + Duration::from_millis(100), duration),
            WorkspaceTransitionAdvance::Progressed
        );
        let (b_start_offset, b_start_alpha) = first.normalized_offset_and_alpha(b);
        assert!((b_start_offset - 0.5).abs() < 1e-4);
        assert!((b_start_alpha.as_f64() - 0.5).abs() < 1e-4);

        let mut second = WorkspaceGroupTransition::interrupted(
            b,
            c,
            WorkspaceTransitionDirection::Next,
            b_start_offset,
            b_start_alpha,
        );
        let (offset0, alpha0) = second.normalized_offset_and_alpha(b);
        assert!((offset0 - 0.5).abs() < 1e-4);
        assert!((alpha0.as_f64() - 0.5).abs() < 1e-4);

        let t1 = now + Duration::from_millis(100);
        assert_eq!(second.advance(t1, duration), WorkspaceTransitionAdvance::Started);
        assert_eq!(
            second.advance(t1 + Duration::from_millis(100), duration),
            WorkspaceTransitionAdvance::Progressed
        );
        let (mid_offset, mid_alpha) = second.normalized_offset_and_alpha(b);
        assert!((mid_offset - (-0.25)).abs() < 1e-4);
        assert!((mid_alpha.as_f64() - 0.25).abs() < 1e-4);

        // Reverse B -> C -> B: zero jump from (mid_offset, mid_alpha) back to (0.0, 1.0).
        assert!(!second.request_goal(UnitValue::ZERO));
        let (rev_start_offset, rev_start_alpha) = second.normalized_offset_and_alpha(b);
        assert!((rev_start_offset - mid_offset).abs() < 1e-4);
        assert_eq!(rev_start_alpha, mid_alpha);

        let t2 = t1 + Duration::from_millis(100);
        assert_eq!(second.advance(t2, duration), WorkspaceTransitionAdvance::Started);
        assert_eq!(
            second.advance(t2 + Duration::from_millis(100), duration),
            WorkspaceTransitionAdvance::Progressed
        );
        let (rev_mid_offset, rev_mid_alpha) = second.normalized_offset_and_alpha(b);
        assert!(rev_mid_offset > mid_offset && rev_mid_offset < 0.0);
        assert!(rev_mid_alpha > mid_alpha && rev_mid_alpha < UnitValue::ONE);

        // Double reverse B -> C: zero jump from (rev_mid_offset, rev_mid_alpha) to (-1.0, 0.0).
        assert!(!second.request_goal(UnitValue::ONE));
        let (dbl_start_offset, dbl_start_alpha) = second.normalized_offset_and_alpha(b);
        assert!((dbl_start_offset - rev_mid_offset).abs() < 1e-4);
        assert_eq!(dbl_start_alpha, rev_mid_alpha);

        let t3 = t2 + Duration::from_millis(100);
        assert_eq!(second.advance(t3, duration), WorkspaceTransitionAdvance::Started);
        assert_eq!(second.advance(t3 + duration, duration), WorkspaceTransitionAdvance::Finished);
        let (end_offset, end_alpha) = second.normalized_offset_and_alpha(b);
        assert!((end_offset - (-1.0)).abs() < 1e-6);
        assert_eq!(end_alpha, UnitValue::ZERO);
        assert_eq!(second.motion_for(c, 800), WorkspaceMotion { translation_x: 0, alpha: 255 });
    }

    #[test]
    fn rubberband_distance_is_monotonic_and_bounded_by_distance() {
        let distance = 400.0;
        assert_eq!(rubberband_distance(0.0, distance), 0.0);
        assert_eq!(rubberband_distance(-25.0, distance), 0.0);
        assert_eq!(rubberband_distance(50.0, 0.0), 0.0);
        assert_eq!(rubberband_distance(50.0, -10.0), 0.0);
        assert_eq!(rubberband_distance(f64::NAN, distance), 0.0);
        assert_eq!(rubberband_distance(f64::INFINITY, distance), 0.0);
        assert_eq!(rubberband_distance(50.0, f64::NAN), 0.0);
        assert_eq!(rubberband_distance(50.0, f64::INFINITY), 0.0);

        let a = rubberband_distance(20.0, distance);
        let b = rubberband_distance(100.0, distance);
        let c = rubberband_distance(500.0, distance);
        let huge = rubberband_distance(1_000_000_000.0, distance);
        assert!(0.0 < a && a < b && b < c && c < huge);
        assert!(huge < distance);
    }

    #[test]
    fn adaptive_tracking_alpha_faster_at_high_speed_than_slow_drag() {
        assert_eq!(adaptive_tracking_alpha(0.0, 1.0), 0.0);
        assert_eq!(adaptive_tracking_alpha(-0.01, 1.0), 0.0);
        assert_eq!(adaptive_tracking_alpha(f64::NAN, 1.0), 0.0);
        assert_eq!(adaptive_tracking_alpha(f64::INFINITY, 1.0), 0.0);
        assert_eq!(adaptive_tracking_alpha(0.008, f64::NAN), 0.0);
        assert_eq!(adaptive_tracking_alpha(0.008, f64::INFINITY), 0.0);

        let dt = 1.0 / 120.0;
        let slow = adaptive_tracking_alpha(dt, 0.05);
        let slow_clamped = adaptive_tracking_alpha(dt, 0.1);
        let mid = adaptive_tracking_alpha(dt, 1.0);
        let fast_clamped = adaptive_tracking_alpha(dt, 2.0);
        let fast = adaptive_tracking_alpha(dt, 5.0);

        assert!((slow - slow_clamped).abs() < 1e-12);
        assert!((fast - fast_clamped).abs() < 1e-12);
        assert!(slow > 0.0 && slow < mid && mid < fast && fast < 1.0);
        assert!((adaptive_tracking_alpha(dt, -2.0) - fast).abs() < 1e-12);
    }

    #[test]
    fn tracking_smoothing_converges_to_target_across_vblanks() {
        let (from, to) = pair();
        let mut transition =
            WorkspaceGroupTransition::tracking(from, to, WorkspaceTransitionDirection::Next);
        assert!(!transition.needs_frames());
        assert!(transition.set_tracked_target(0.6, 0.5));
        assert!(transition.needs_frames());

        let mut now = Instant::now();
        let step = Duration::from_micros(8333);
        let mut prev = transition.progress();
        assert_eq!(
            transition.advance(now, Duration::from_millis(200)),
            WorkspaceTransitionAdvance::Progressed
        );
        // Same timestamp must be idempotent.
        assert_eq!(
            transition.advance(now, Duration::from_millis(200)),
            WorkspaceTransitionAdvance::Unchanged
        );
        assert!(transition.progress() > prev);
        prev = transition.progress();

        for _ in 0..40 {
            if !transition.needs_frames() {
                break;
            }
            now += step;
            let status = transition.advance(now, Duration::from_millis(200));
            assert_eq!(status, WorkspaceTransitionAdvance::Progressed);
            assert!(transition.progress() >= prev);
            assert_eq!(transition.progress(), transition.incoming_progress());
            prev = transition.progress();
        }
        assert!(!transition.needs_frames());
        assert!((transition.progress().as_f64() - 0.6).abs() < 1e-3);
        assert_eq!(
            transition.advance(now + step, Duration::from_millis(200)),
            WorkspaceTransitionAdvance::Unchanged
        );
    }

    #[test]
    fn rebound_spring_returns_rubberband_offset_to_zero_and_finishes() {
        let (from, _) = pair();
        let mut unmoved =
            WorkspaceGroupTransition::tracking_rubberband(from, WorkspaceTransitionDirection::Next);
        assert!(unmoved.begin_rebound(0.0));

        let mut unmoved_with_vel =
            WorkspaceGroupTransition::tracking_rubberband(from, WorkspaceTransitionDirection::Next);
        assert!(!unmoved_with_vel.begin_rebound(0.5));

        let mut transition =
            WorkspaceGroupTransition::tracking_rubberband(from, WorkspaceTransitionDirection::Next);
        assert!(transition.is_rubberband());
        assert!(transition.set_tracked_target(0.4, 1.0));
        let mut now = Instant::now();
        let step = Duration::from_micros(8333);
        for _ in 0..10 {
            now += step;
            transition.advance(now, Duration::from_millis(200));
        }
        assert!(transition.motion_for(from, 1000).translation_x < -100);

        assert!(!transition.begin_rebound(0.0));
        assert!(transition.needs_frames());

        transition.pause();
        assert!(!transition.needs_frames());
        assert_eq!(
            transition.advance(now + Duration::from_secs(5), Duration::from_millis(200)),
            WorkspaceTransitionAdvance::Unchanged
        );
        transition.resume();
        assert!(transition.needs_frames());

        let mut finished = false;
        for _ in 0..240 {
            now += step;
            match transition.advance(now, Duration::from_millis(200)) {
                WorkspaceTransitionAdvance::Progressed => {}
                WorkspaceTransitionAdvance::Finished => {
                    finished = true;
                    break;
                }
                other => panic!("unexpected rebound advance: {other:?}"),
            }
        }
        assert!(finished);
        assert_eq!(transition.motion_for(from, 1000).translation_x, 0);
        assert_eq!(transition.normalized_offset_and_alpha(from), (0.0, UnitValue::ONE));
    }

    #[test]
    fn retarget_tracking_switches_neighbor_cleanly_at_zero() {
        let a = WorkspaceId::from(1usize);
        let b = WorkspaceId::from(2usize);
        let c = WorkspaceId::from(3usize);
        let mut transition =
            WorkspaceGroupTransition::tracking(b, c, WorkspaceTransitionDirection::Next);
        assert!(transition.set_tracked_target(0.3, 1.0));
        let now = Instant::now();
        assert_eq!(
            transition.advance(now, Duration::from_millis(200)),
            WorkspaceTransitionAdvance::Progressed
        );
        assert!(transition.progress() > UnitValue::ZERO);

        transition.retarget_tracking(a, WorkspaceTransitionDirection::Previous, false);
        assert_eq!(transition.from_workspace(), b);
        assert_eq!(transition.to_workspace(), a);
        assert_eq!(transition.direction(), WorkspaceTransitionDirection::Previous);
        assert!(!transition.is_rubberband());
        assert_eq!(transition.progress(), UnitValue::ZERO);
        assert_eq!(transition.incoming_progress(), UnitValue::ZERO);
        assert!(!transition.needs_frames());
        assert_eq!(transition.motion_for(b, 1000).translation_x, 0);
        assert_eq!(transition.motion_for(a, 1000).translation_x, -1000);

        transition.retarget_tracking(b, WorkspaceTransitionDirection::Next, true);
        assert!(transition.is_rubberband());
        assert_eq!(transition.to_workspace(), b);
    }

    #[test]
    fn divider_x_sits_strictly_between_outgoing_and_incoming_for_next_and_previous() {
        let (from, to) = pair();
        let width = 1000;
        let div = WORKSPACE_DIVIDER_LOGICAL_PX;

        for direction in
            [WorkspaceTransitionDirection::Next, WorkspaceTransitionDirection::Previous]
        {
            let mut transition = WorkspaceGroupTransition::tracking(from, to, direction);
            assert_eq!(transition.divider_x(width, div), None);
            assert_eq!(transition.divider_x(0, div), None);
            assert_eq!(transition.divider_x(width, 0), None);

            transition.set_tracked_progress(UnitValue::saturating_from_ratio(1, 2));
            let x = transition
                .divider_x(width, div)
                .expect("divider must be visible at midpoint");
            assert!(x < width && x + div > 0);
            let from_x = transition
                .motion_for_with_divider(from, width, div)
                .translation_x;
            let to_x = transition
                .motion_for_with_divider(to, width, div)
                .translation_x;
            match direction {
                WorkspaceTransitionDirection::Next => {
                    assert_eq!(from_x + width, x);
                    assert_eq!(to_x, x + div);
                }
                WorkspaceTransitionDirection::Previous => {
                    assert_eq!(to_x + width, x);
                    assert_eq!(from_x, x + div);
                }
            }

            transition.set_tracked_progress(UnitValue::ONE);
            assert_eq!(transition.divider_x(width, div), None);
        }
    }

    #[test]
    fn divider_x_is_none_during_rubberband() {
        let (from, _) = pair();
        let mut transition =
            WorkspaceGroupTransition::tracking_rubberband(from, WorkspaceTransitionDirection::Next);
        assert!(transition.set_tracked_target(0.4, 1.0));
        let now = Instant::now();
        transition.advance(now, Duration::from_millis(200));
        assert_eq!(transition.divider_x(1000, WORKSPACE_DIVIDER_LOGICAL_PX), None);
        let motion = transition.motion_for_with_divider(from, 1000, WORKSPACE_DIVIDER_LOGICAL_PX);
        assert!(motion.translation_x < 0);
        assert_eq!(motion.alpha, u8::MAX);

        assert!(!transition.begin_rebound(0.0));
        transition.advance(now + Duration::from_millis(8), Duration::from_millis(200));
        assert_eq!(transition.divider_x(1000, WORKSPACE_DIVIDER_LOGICAL_PX), None);
    }
}
