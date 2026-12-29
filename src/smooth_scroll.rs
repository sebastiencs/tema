//! 250 Hz exponential ease-out interpolator for discrete mouse wheel scrolling.

use std::{
    collections::BTreeMap,
    os::fd::{AsFd, AsRawFd},
    time::{Duration, Instant},
};

use nix::sys::timerfd::{self, Expiration, TimerFd, TimerFlags, TimerSetTimeFlags};

use crate::{
    io_uring::{model::IoUringAction, ring::RingId},
    runner::{Dispatcher, Model, ModelAction, ModelFailure, Redispatcher},
    seat::{
        InputTime, PointerAxisChange, PointerScrollDirection, PointerScrollFrame,
        PointerScrollSource,
    },
    seats::SeatId,
    state::State,
};

pub(crate) const TICK_INTERVAL: Duration = Duration::from_millis(4);
const SMOOTH_TAU_MS: f64 = 28.0;
const VALUE_SNAP_EPSILON: f64 = 0.05;
const VALUE120_SNAP_EPSILON: f64 = 0.5;

#[derive(Clone, Copy, Debug)]
pub(crate) struct SmoothScrollImpulse {
    pub(crate) value: f64,
    pub(crate) value120: f64,
}

pub(crate) enum SmoothScrollAction {
    Enqueue {
        seat: SeatId,
        time: InputTime,
        natural_scroll: bool,
        vertical: Option<SmoothScrollImpulse>,
        horizontal: Option<SmoothScrollImpulse>,
    },
    Fired,
    ClearSeat(SeatId),
    ClearAll,
    Stop,
}

impl ModelAction for SmoothScrollAction {}

/// Scale wheel `value` and `value120` by `factor`, preserving a minimum
/// magnitude of 1.0 on non-zero `value120` so small factors never drop clicks.
pub(crate) fn scale_wheel_axis(value: f64, value120: f64, factor: f64) -> (f64, f64) {
    let scaled_val = value * factor;
    let scaled_v120 = if value120 == 0.0 {
        0.0
    } else {
        let raw = value120 * factor;
        if raw.abs() < 1.0 {
            raw.signum()
        } else {
            raw
        }
    };
    (scaled_val, scaled_v120)
}

#[derive(Default)]
struct AxisSmoothState {
    rem_value: f64,
    rem_value120: f64,
    frac_value120: f64,
}

impl AxisSmoothState {
    fn is_idle(&self) -> bool {
        self.rem_value == 0.0 && self.rem_value120 == 0.0
    }

    fn clear(&mut self) {
        self.rem_value = 0.0;
        self.rem_value120 = 0.0;
        self.frac_value120 = 0.0;
    }

    fn add(&mut self, impulse: SmoothScrollImpulse) {
        // Strict opposite sign resets pending momentum so direction reversals respond immediately.
        if self.rem_value * impulse.value < 0.0 {
            self.clear();
        }
        self.rem_value += impulse.value;
        self.rem_value120 += impulse.value120;
    }

    fn step(&mut self, dt: Duration) -> Option<(f32, Option<i32>)> {
        if self.is_idle() {
            return None;
        }
        let fraction = (1.0 - (-dt.as_secs_f64() * 1000.0 / SMOOTH_TAU_MS).exp()).clamp(0.0, 1.0);

        let (mut step_val, mut emit_v120) = if self.rem_value.abs() <= VALUE_SNAP_EPSILON
            && self.rem_value120.abs() <= VALUE120_SNAP_EPSILON
        {
            let step_val = self.rem_value;
            let emit_v120 = (self.rem_value120 + self.frac_value120).round() as i32;
            self.clear();
            (step_val, emit_v120)
        } else {
            let step_val = self.rem_value * fraction;
            self.rem_value -= step_val;
            let step_v120_delta = self.rem_value120 * fraction;
            let step_v120_f = step_v120_delta + self.frac_value120;
            self.rem_value120 -= step_v120_delta;
            let emit_v120 = step_v120_f.trunc() as i32;
            self.frac_value120 = step_v120_f - emit_v120 as f64;
            (step_val, emit_v120)
        };

        if !self.is_idle()
            && self.rem_value.abs() <= VALUE_SNAP_EPSILON
            && self.rem_value120.abs() <= VALUE120_SNAP_EPSILON
        {
            step_val += self.rem_value;
            emit_v120 += (self.rem_value120 + self.frac_value120).round() as i32;
            self.clear();
        }

        if step_val == 0.0 && emit_v120 == 0 {
            None
        } else {
            Some((step_val as f32, (emit_v120 != 0).then_some(emit_v120)))
        }
    }
}

#[derive(Default)]
struct SeatSmoothState {
    natural_scroll: bool,
    vertical: AxisSmoothState,
    horizontal: AxisSmoothState,
}

impl SeatSmoothState {
    fn is_idle(&self) -> bool {
        self.vertical.is_idle() && self.horizontal.is_idle()
    }

    fn step(&mut self, dt: Duration, time: InputTime) -> Option<PointerScrollFrame> {
        let relative_direction = Some(if self.natural_scroll {
            PointerScrollDirection::Inverted
        } else {
            PointerScrollDirection::Identical
        });
        let vertical = self
            .vertical
            .step(dt)
            .map(|(value, value120)| PointerAxisChange::Scroll {
                value,
                discrete: None,
                value120,
                relative_direction,
            });
        let horizontal =
            self.horizontal
                .step(dt)
                .map(|(value, value120)| PointerAxisChange::Scroll {
                    value,
                    discrete: None,
                    value120,
                    relative_direction,
                });
        if vertical.is_none() && horizontal.is_none() {
            return None;
        }
        Some(PointerScrollFrame {
            time,
            source: PointerScrollSource::Wheel,
            vertical,
            horizontal,
        })
    }
}

pub(crate) struct SmoothScrollTimer {
    fd: TimerFd,
    read: Option<RingId>,
    armed: bool,
    stopped: bool,
    last_tick: Option<Instant>,
    seats: BTreeMap<SeatId, SeatSmoothState>,
}

impl SmoothScrollTimer {
    pub(crate) fn new() -> Self {
        let fd = TimerFd::new(
            timerfd::ClockId::CLOCK_MONOTONIC,
            TimerFlags::TFD_CLOEXEC | TimerFlags::TFD_NONBLOCK,
        )
        .expect("failed to create smooth scroll timerfd");
        Self {
            fd,
            read: None,
            armed: false,
            stopped: false,
            last_tick: None,
            seats: BTreeMap::new(),
        }
    }

    fn arm(&mut self, dispatcher: &mut Dispatcher, now: Instant) {
        if let Err(error) = self
            .fd
            .set(Expiration::OneShot(TICK_INTERVAL.into()), TimerSetTimeFlags::empty())
        {
            log::warn!("failed to arm smooth scroll timer: {error}");
            self.armed = false;
            self.last_tick = None;
            return;
        }
        self.armed = true;
        self.last_tick = Some(now);
        if self.read.is_none() {
            let id = RingId::fresh();
            self.read = Some(id);
            dispatcher.dispatch(IoUringAction::Read {
                id: Some(id),
                fd: self.fd.as_fd().as_raw_fd(),
                offset: 0,
                length: std::mem::size_of::<u64>(),
                dispatch_to: Redispatcher::to::<SmoothScrollTimer>(|_| SmoothScrollAction::Fired),
            });
        }
    }

    fn clear_all(&mut self) {
        self.seats.clear();
        self.armed = false;
        self.last_tick = None;
        let _ = self.fd.unset();
    }

    fn prune_idle(&mut self, state: &State) {
        self.seats
            .retain(|&seat_id, seat_state| state.seats.contains(seat_id) && !seat_state.is_idle());
    }
}

impl Model for SmoothScrollTimer {
    type State = State;
    type Action = SmoothScrollAction;

    const STOP: Option<Self::Action> = Some(SmoothScrollAction::Stop);

    fn process(
        &mut self,
        state: &mut State,
        action: Self::Action,
        dispatcher: &mut Dispatcher,
    ) -> Result<(), ModelFailure> {
        if self.stopped {
            if matches!(action, SmoothScrollAction::Fired) {
                self.read = None;
            }
            return Ok(());
        }
        match action {
            SmoothScrollAction::Enqueue { seat, time, natural_scroll, vertical, horizontal } => {
                if !state.session_active || dispatcher.shutdown_requested() {
                    self.clear_all();
                    return Ok(());
                }
                {
                    let seat_state = self.seats.entry(seat).or_default();
                    seat_state.natural_scroll = natural_scroll;
                    if let Some(impulse) = vertical {
                        seat_state.vertical.add(impulse);
                    }
                    if let Some(impulse) = horizontal {
                        seat_state.horizontal.add(impulse);
                    }
                }
                if !self.armed {
                    if let Some(frame) = self
                        .seats
                        .get_mut(&seat)
                        .and_then(|s| s.step(TICK_INTERVAL, time))
                    {
                        crate::seat::handle_pointer_scroll(state, dispatcher, seat, frame);
                    }
                    self.prune_idle(state);
                    if !self.seats.is_empty() {
                        self.arm(dispatcher, Instant::now());
                    }
                }
            }
            SmoothScrollAction::Fired => {
                self.read = None;
                self.armed = false;
                if !state.session_active || dispatcher.shutdown_requested() {
                    self.clear_all();
                    return Ok(());
                }
                let now = Instant::now();
                let tick_time = InputTime::now();
                let dt = self
                    .last_tick
                    .map(|prev| now.saturating_duration_since(prev))
                    .unwrap_or(TICK_INTERVAL)
                    .clamp(Duration::from_millis(1), Duration::from_millis(32));
                for (&seat_id, seat_state) in &mut self.seats {
                    if !state.seats.contains(seat_id) {
                        continue;
                    }
                    if let Some(frame) = seat_state.step(dt, tick_time) {
                        crate::seat::handle_pointer_scroll(state, dispatcher, seat_id, frame);
                    }
                }
                self.prune_idle(state);
                if !self.seats.is_empty() {
                    self.arm(dispatcher, now);
                } else {
                    self.last_tick = None;
                }
            }
            SmoothScrollAction::ClearSeat(seat) => {
                self.seats.remove(&seat);
                if self.seats.is_empty() {
                    self.clear_all();
                }
            }
            SmoothScrollAction::ClearAll => {
                self.clear_all();
            }
            SmoothScrollAction::Stop => {
                self.stopped = true;
                self.clear_all();
                if let Some(id) = self.read.take() {
                    dispatcher.dispatch(IoUringAction::Cancel { target: id });
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use {
        super::{
            scale_wheel_axis, AxisSmoothState, SmoothScrollAction, SmoothScrollImpulse,
            SmoothScrollTimer, TICK_INTERVAL,
        },
        crate::{
            io_uring::model::IoUringAction,
            runner::{Dispatcher, Model},
            seat::InputTime,
            seats::SeatId,
            test_support::state_for_tests,
        },
    };

    fn drain_axis(axis: &mut AxisSmoothState) -> (f64, i32, usize) {
        let mut total_val = 0.0_f64;
        let mut total_v120 = 0_i32;
        let mut steps = 0_usize;
        while let Some((val, v120)) = axis.step(TICK_INTERVAL) {
            total_val += val as f64;
            total_v120 += v120.unwrap_or(0);
            steps += 1;
            assert!(steps <= 100, "smooth scroll axis failed to converge");
        }
        (total_val, total_v120, steps)
    }

    #[test]
    fn single_click_conserves_exact_value120_and_finishes() {
        let mut axis = AxisSmoothState::default();
        axis.add(SmoothScrollImpulse { value: 15.0, value120: 120.0 });
        let (total_val, total_v120, steps) = drain_axis(&mut axis);
        assert_eq!(total_v120, 120);
        assert!((total_val - 15.0).abs() < 1e-3, "total_val={total_val}");
        assert!(steps > 1 && steps <= 45, "steps={steps}");
        assert!(axis.is_idle());
        assert!(axis.step(TICK_INTERVAL).is_none());
    }

    #[test]
    fn scaled_click_conserves_exact_value120() {
        let mut pos = AxisSmoothState::default();
        pos.add(SmoothScrollImpulse { value: 7.5, value120: 60.0 });
        let (pos_val, pos_v120, _) = drain_axis(&mut pos);
        assert_eq!(pos_v120, 60);
        assert!((pos_val - 7.5).abs() < 1e-3, "pos_val={pos_val}");

        let mut neg = AxisSmoothState::default();
        neg.add(SmoothScrollImpulse { value: -3.75, value120: -30.0 });
        let (neg_val, neg_v120, _) = drain_axis(&mut neg);
        assert_eq!(neg_v120, -30);
        assert!((neg_val + 3.75).abs() < 1e-3, "neg_val={neg_val}");
    }

    #[test]
    fn opposite_direction_reverses_immediately() {
        let mut axis = AxisSmoothState::default();
        axis.add(SmoothScrollImpulse { value: 15.0, value120: 120.0 });
        let first = axis.step(TICK_INTERVAL).unwrap();
        assert!(first.0 > 0.0);
        let second = axis.step(TICK_INTERVAL).unwrap();
        assert!(second.0 > 0.0);

        axis.add(SmoothScrollImpulse { value: -15.0, value120: -120.0 });
        let reversed = axis.step(TICK_INTERVAL).unwrap();
        assert!(reversed.0 < 0.0, "expected negative step, got {}", reversed.0);

        let (rest_val, rest_v120, _) = drain_axis(&mut axis);
        let total_val = reversed.0 as f64 + rest_val;
        let total_v120 = reversed.1.unwrap_or(0) + rest_v120;
        assert_eq!(total_v120, -120);
        assert!((total_val + 15.0).abs() < 1e-3, "total_val={total_val}");
    }

    #[test]
    fn scale_wheel_axis_preserves_nonzero_sign_for_small_factors() {
        assert_eq!(scale_wheel_axis(15.0, 120.0, 0.5), (7.5, 60.0));
        assert_eq!(scale_wheel_axis(1.0, 1.0, 0.05), (0.05, 1.0));
        assert_eq!(scale_wheel_axis(-1.0, -1.0, 0.05), (-0.05, -1.0));
        assert_eq!(scale_wheel_axis(0.0, 0.0, 0.5), (0.0, 0.0));
    }

    #[test]
    fn clear_seat_clear_all_and_stop_drop_pending_scroll() {
        let mut state = state_for_tests();
        let mut timer = SmoothScrollTimer::new();
        let mut dispatcher = Dispatcher::default();

        let enqueue = |seat| SmoothScrollAction::Enqueue {
            seat,
            time: InputTime::from_msec(10),
            natural_scroll: false,
            vertical: Some(SmoothScrollImpulse { value: 15.0, value120: 120.0 }),
            horizontal: None,
        };

        timer
            .process(&mut state, enqueue(SeatId::SEAT0), &mut dispatcher)
            .unwrap();
        assert!(!timer.seats.is_empty());
        assert!(timer.armed);
        assert!(timer.last_tick.is_some());
        assert!(timer.read.is_some());

        // ClearSeat removes the seat and disarms when no seats remain.
        timer
            .process(&mut state, SmoothScrollAction::ClearSeat(SeatId::SEAT0), &mut dispatcher)
            .unwrap();
        assert!(timer.seats.is_empty());
        assert!(!timer.armed);
        assert!(timer.last_tick.is_none());

        // ClearAll drops pending scroll.
        timer
            .process(&mut state, enqueue(SeatId::SEAT0), &mut dispatcher)
            .unwrap();
        assert!(!timer.seats.is_empty());
        timer
            .process(&mut state, SmoothScrollAction::ClearAll, &mut dispatcher)
            .unwrap();
        assert!(timer.seats.is_empty());
        assert!(!timer.armed);
        assert!(timer.last_tick.is_none());

        // Fired while !state.session_active drops pending scroll and clears last_tick.
        timer
            .process(&mut state, enqueue(SeatId::SEAT0), &mut dispatcher)
            .unwrap();
        assert!(!timer.seats.is_empty());
        state.session_active = false;
        timer
            .process(&mut state, SmoothScrollAction::Fired, &mut dispatcher)
            .unwrap();
        assert!(timer.seats.is_empty());
        assert!(!timer.armed);
        assert!(timer.last_tick.is_none());
        assert!(timer.read.is_none());
        state.session_active = true;

        // Stop cancels pending read and guards against further actions.
        let mut dispatcher = Dispatcher::default();
        timer
            .process(&mut state, enqueue(SeatId::SEAT0), &mut dispatcher)
            .unwrap();
        assert!(timer.read.is_some());
        let mut cancel_dispatcher = Dispatcher::default();
        timer
            .process(&mut state, SmoothScrollAction::Stop, &mut cancel_dispatcher)
            .unwrap();
        assert!(timer.seats.is_empty());
        assert!(!timer.armed);
        assert!(timer.last_tick.is_none());
        assert!(timer.read.is_none());
        assert!(timer.stopped);
        assert!(cancel_dispatcher.test_has_queued_action::<IoUringAction>(|action| {
            matches!(action, IoUringAction::Cancel { .. })
        }));

        // Subsequent Enqueue after Stop is ignored and does not arm or read.
        let mut post_stop_dispatcher = Dispatcher::default();
        timer
            .process(&mut state, enqueue(SeatId::SEAT0), &mut post_stop_dispatcher)
            .unwrap();
        assert!(timer.seats.is_empty());
        assert!(!timer.armed);
        assert!(timer.last_tick.is_none());
        assert!(timer.read.is_none());
        assert!(!post_stop_dispatcher.test_has_queued_action::<IoUringAction>(|_| true));

        // Keep TICK_INTERVAL referenced cleanly.
        assert_eq!(TICK_INTERVAL, Duration::from_millis(4));
    }
}
