//! One timer that wakes the compositor when a window ANR ping expires.
//! Modeled on `ContentTypeTimer`.

use std::{
    os::fd::{AsFd, AsRawFd},
    time::{Duration, Instant},
};

use nix::sys::timerfd::{self, Expiration, TimerFd, TimerFlags, TimerSetTimeFlags};

use crate::{
    io_uring::{model::IoUringAction, ring::RingId},
    runner::{Dispatcher, Model, ModelAction, ModelFailure, Redispatcher},
    state::State,
};

pub struct AnrTimer {
    fd: TimerFd,
    read: Option<RingId>,
    /// Time the fd is set for. `None` when unset or after it fired.
    armed: Option<Instant>,
    stopped: bool,
}

pub enum AnrTimerAction {
    /// Wake at `at` (or sweep at once when it is due).
    Arm {
        at: Instant,
    },
    /// Disarm the timer because no pending ping remains.
    Disarm,
    Fired,
    Stop,
}

impl ModelAction for AnrTimerAction {}

/// What an `Arm { at }` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArmStep {
    /// `at` is due: sweep now.
    Sweep,
    /// The fd is already set to this exact deadline.
    Keep,
    /// Set the fd for this deadline.
    Set(Instant),
}

fn arm_step(armed: Option<Instant>, at: Instant, now: Instant) -> ArmStep {
    if at <= now {
        return ArmStep::Sweep;
    }
    match armed {
        Some(current) if current == at => ArmStep::Keep,
        _ => ArmStep::Set(at),
    }
}

impl AnrTimer {
    pub(crate) fn new() -> Self {
        let fd = TimerFd::new(
            timerfd::ClockId::CLOCK_MONOTONIC,
            TimerFlags::TFD_CLOEXEC | TimerFlags::TFD_NONBLOCK,
        )
        .expect("failed to create ANR timerfd");
        Self { fd, read: None, armed: None, stopped: false }
    }

    fn arm(&mut self, state: &mut State, dispatcher: &mut Dispatcher, at: Instant) {
        let now = Instant::now();
        match arm_step(self.armed, at, now) {
            ArmStep::Keep => {}
            ArmStep::Sweep => {
                self.disarm();
                self.sweep(state, dispatcher, now);
            }
            ArmStep::Set(at) => self.set(dispatcher, at, now),
        }
    }

    fn disarm(&mut self) {
        self.armed = None;
        let _ = self.fd.unset();
    }

    fn sweep(&mut self, state: &mut State, dispatcher: &mut Dispatcher, now: Instant) {
        crate::anr::on_timer_fired(state, now, dispatcher);
    }

    fn set(&mut self, dispatcher: &mut Dispatcher, at: Instant, now: Instant) {
        let wait = at
            .saturating_duration_since(now)
            .max(Duration::from_micros(1));
        if let Err(error) = self
            .fd
            .set(Expiration::OneShot(wait.into()), TimerSetTimeFlags::empty())
        {
            log::warn!("failed to arm ANR timer: {error}");
            self.armed = None;
            return;
        }
        self.armed = Some(at);
        if self.read.is_none() {
            let id = RingId::fresh();
            self.read = Some(id);
            dispatcher.dispatch(IoUringAction::Read {
                id: Some(id),
                fd: self.fd.as_fd().as_raw_fd(),
                offset: 0,
                length: std::mem::size_of::<u64>(),
                dispatch_to: Redispatcher::to::<AnrTimer>(|_| AnrTimerAction::Fired),
            });
        }
    }
}

impl Model for AnrTimer {
    type State = State;
    type Action = AnrTimerAction;

    const STOP: Option<Self::Action> = Some(AnrTimerAction::Stop);

    fn process(
        &mut self,
        state: &mut State,
        action: Self::Action,
        dispatcher: &mut Dispatcher,
    ) -> Result<(), ModelFailure> {
        if self.stopped {
            if matches!(action, AnrTimerAction::Fired) {
                self.read = None;
            }
            return Ok(());
        }
        match action {
            AnrTimerAction::Arm { at } => self.arm(state, dispatcher, at),
            AnrTimerAction::Disarm => self.disarm(),
            AnrTimerAction::Fired => {
                self.read = None;
                self.armed = None;
                self.sweep(state, dispatcher, Instant::now());
            }
            AnrTimerAction::Stop => {
                self.stopped = true;
                self.armed = None;
                let _ = self.fd.unset();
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
    use std::time::{Duration, Instant};

    use {
        super::{arm_step, AnrTimer, AnrTimerAction, ArmStep},
        crate::{
            io_uring::model::IoUringAction,
            runner::{Dispatcher, Model},
            test_support::state_for_tests,
        },
    };

    #[test]
    fn arm_step_updates_when_deadline_changes_and_sweeps_when_due() {
        let now = Instant::now();
        let s = Duration::from_secs(1);
        assert_eq!(arm_step(None, now + s, now), ArmStep::Set(now + s));
        assert_eq!(arm_step(Some(now + s), now + s, now), ArmStep::Keep);
        assert_eq!(arm_step(Some(now + s), now + 2 * s, now), ArmStep::Set(now + 2 * s));
        assert_eq!(arm_step(Some(now + 2 * s), now + s, now), ArmStep::Set(now + s));
        assert_eq!(arm_step(None, now, now), ArmStep::Sweep);
        assert_eq!(arm_step(Some(now + s), now, now), ArmStep::Sweep);
    }

    fn count_reads(dispatcher: &Dispatcher) -> usize {
        let mut reads = 0;
        dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
            if matches!(action, IoUringAction::Read { .. }) {
                reads += 1;
            }
        });
        reads
    }

    #[test]
    fn arm_disarm_and_fired_manage_timerfd_and_single_read() {
        let mut state = state_for_tests();
        let mut timer = AnrTimer::new();
        let mut dispatcher = Dispatcher::default();

        timer
            .process(&mut state, AnrTimerAction::Arm { at: Instant::now() }, &mut dispatcher)
            .unwrap();
        assert_eq!(count_reads(&dispatcher), 0);
        assert!(timer.armed.is_none());

        let first = Instant::now() + Duration::from_secs(5);
        timer
            .process(&mut state, AnrTimerAction::Arm { at: first }, &mut dispatcher)
            .unwrap();
        assert_eq!(count_reads(&dispatcher), 1);
        assert_eq!(timer.armed, Some(first));

        let second = Instant::now() + Duration::from_secs(10);
        timer
            .process(&mut state, AnrTimerAction::Arm { at: second }, &mut dispatcher)
            .unwrap();
        assert_eq!(count_reads(&dispatcher), 1);
        assert_eq!(timer.armed, Some(second));

        timer
            .process(&mut state, AnrTimerAction::Disarm, &mut dispatcher)
            .unwrap();
        assert!(timer.armed.is_none());

        timer
            .process(&mut state, AnrTimerAction::Fired, &mut dispatcher)
            .unwrap();
        assert!(timer.armed.is_none());
        assert!(timer.read.is_none());
    }

    #[test]
    fn stopped_timer_ignores_arm_and_cancels_read() {
        let mut state = state_for_tests();
        let mut timer = AnrTimer::new();
        let mut dispatcher = Dispatcher::default();
        timer
            .process(
                &mut state,
                AnrTimerAction::Arm { at: Instant::now() + Duration::from_secs(5) },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(count_reads(&dispatcher), 1);

        let mut dispatcher = Dispatcher::default();
        timer
            .process(&mut state, AnrTimerAction::Stop, &mut dispatcher)
            .unwrap();
        assert!(dispatcher.test_has_queued_action::<IoUringAction>(|action| {
            matches!(action, IoUringAction::Cancel { .. })
        }));

        timer
            .process(
                &mut state,
                AnrTimerAction::Arm { at: Instant::now() + Duration::from_secs(5) },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(count_reads(&dispatcher), 0);
        assert!(timer.armed.is_none());
    }
}
