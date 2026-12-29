//! One timer that wakes rate-limited connector `content type` writes. Same shape as
//! `CommitGateModel`. See `CONTENT_TYPE_PLAN.md`.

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

pub(crate) struct ContentTypeTimer {
    fd: TimerFd,
    read: Option<RingId>,
    /// Time the fd is set for. `None` when unset or after it fired.
    armed: Option<Instant>,
    stopped: bool,
}

pub(crate) enum ContentTypeTimerAction {
    /// Wake at `at` (or sweep at once when it is due).
    Arm {
        at: Instant,
    },
    Fired,
    Stop,
}

impl ModelAction for ContentTypeTimerAction {}

/// What an `Arm { at }` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArmStep {
    /// `at` is due: sweep now.
    Sweep,
    /// The fd already fires at or before `at`; the sweep then re-arms for `at`.
    Keep,
    /// Set the fd for this time.
    Set(Instant),
}

/// The armed time only moves earlier, so it is always `min(armed, at)`.
fn arm_step(armed: Option<Instant>, at: Instant, now: Instant) -> ArmStep {
    if at <= now {
        return ArmStep::Sweep;
    }
    match armed {
        Some(current) if current <= at => ArmStep::Keep,
        _ => ArmStep::Set(at),
    }
}

impl ContentTypeTimer {
    pub(crate) fn new() -> Self {
        let fd = TimerFd::new(
            timerfd::ClockId::CLOCK_MONOTONIC,
            TimerFlags::TFD_CLOEXEC | TimerFlags::TFD_NONBLOCK,
        )
        .expect("failed to create content type timerfd");
        Self { fd, read: None, armed: None, stopped: false }
    }

    fn arm(&mut self, state: &mut State, dispatcher: &mut Dispatcher, at: Instant) {
        let now = Instant::now();
        match arm_step(self.armed, at, now) {
            ArmStep::Keep => {}
            ArmStep::Sweep => self.sweep(state, dispatcher),
            ArmStep::Set(at) => self.set(dispatcher, at, now),
        }
    }

    /// Requests the due outputs and arms for the earliest write still deferred.
    fn sweep(&mut self, state: &mut State, dispatcher: &mut Dispatcher) {
        if let Some(next) =
            crate::drm::flush_deferred_content_types(state, dispatcher, Instant::now())
        {
            self.arm(state, dispatcher, next);
        }
    }

    fn set(&mut self, dispatcher: &mut Dispatcher, at: Instant, now: Instant) {
        let wait = at
            .saturating_duration_since(now)
            .max(Duration::from_micros(1));
        if let Err(error) = self
            .fd
            .set(Expiration::OneShot(wait.into()), TimerSetTimeFlags::empty())
        {
            log::warn!("failed to arm content type timer: {error}");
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
                dispatch_to: Redispatcher::to::<ContentTypeTimer>(|_| {
                    ContentTypeTimerAction::Fired
                }),
            });
        }
    }
}

impl Model for ContentTypeTimer {
    type State = State;
    type Action = ContentTypeTimerAction;

    const STOP: Option<Self::Action> = Some(ContentTypeTimerAction::Stop);

    fn process(
        &mut self,
        state: &mut State,
        action: Self::Action,
        dispatcher: &mut Dispatcher,
    ) -> Result<(), ModelFailure> {
        if self.stopped {
            if matches!(action, ContentTypeTimerAction::Fired) {
                self.read = None;
            }
            return Ok(());
        }
        match action {
            ContentTypeTimerAction::Arm { at } => self.arm(state, dispatcher, at),
            ContentTypeTimerAction::Fired => {
                self.read = None;
                self.armed = None;
                self.sweep(state, dispatcher);
            }
            ContentTypeTimerAction::Stop => {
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
        super::{arm_step, ArmStep, ContentTypeTimer, ContentTypeTimerAction},
        crate::{
            io_uring::model::IoUringAction,
            runner::{Dispatcher, Model},
            test_support::state_for_tests,
        },
    };

    #[test]
    fn arm_moves_only_earlier_and_sweeps_when_due() {
        let now = Instant::now();
        let s = Duration::from_secs(1);
        assert_eq!(arm_step(None, now + s, now), ArmStep::Set(now + s));
        assert_eq!(arm_step(Some(now + s), now + 2 * s, now), ArmStep::Keep);
        assert_eq!(arm_step(Some(now + 2 * s), now + s, now), ArmStep::Set(now + s));
        assert_eq!(arm_step(Some(now + s), now + s, now), ArmStep::Keep);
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
    fn a_future_arm_reads_once_and_a_due_arm_does_not_read() {
        let mut state = state_for_tests();
        let mut timer = ContentTypeTimer::new();
        let mut dispatcher = Dispatcher::default();

        timer
            .process(
                &mut state,
                ContentTypeTimerAction::Arm { at: Instant::now() },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(count_reads(&dispatcher), 0);
        assert!(timer.armed.is_none());

        let first = Instant::now() + Duration::from_secs(5);
        timer
            .process(&mut state, ContentTypeTimerAction::Arm { at: first }, &mut dispatcher)
            .unwrap();
        assert_eq!(count_reads(&dispatcher), 1);
        assert_eq!(timer.armed, Some(first));

        timer
            .process(
                &mut state,
                ContentTypeTimerAction::Arm { at: Instant::now() + Duration::from_secs(10) },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(count_reads(&dispatcher), 1);
        assert_eq!(timer.armed, Some(first));

        timer
            .process(&mut state, ContentTypeTimerAction::Fired, &mut dispatcher)
            .unwrap();
        assert!(timer.armed.is_none());
    }

    #[test]
    fn a_stopped_timer_ignores_arm_and_cancels_its_read() {
        let mut state = state_for_tests();
        let mut timer = ContentTypeTimer::new();
        let mut dispatcher = Dispatcher::default();
        timer
            .process(
                &mut state,
                ContentTypeTimerAction::Arm { at: Instant::now() + Duration::from_secs(5) },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(count_reads(&dispatcher), 1);

        let mut dispatcher = Dispatcher::default();
        timer
            .process(&mut state, ContentTypeTimerAction::Stop, &mut dispatcher)
            .unwrap();
        assert!(dispatcher.test_has_queued_action::<IoUringAction>(|action| {
            matches!(action, IoUringAction::Cancel { .. })
        }));

        timer
            .process(
                &mut state,
                ContentTypeTimerAction::Arm { at: Instant::now() + Duration::from_secs(5) },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(count_reads(&dispatcher), 0);
        assert!(timer.armed.is_none());
    }
}
