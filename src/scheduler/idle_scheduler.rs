//! One monotonic timer for user-idle deadlines.
//!
//! wlroots, Smithay, and Hyprland each keep a timer per idle notification.
//! Hyprland also tracks elapsed time since the last activity and arms the
//! remainder. This scheduler stores the same absolute deadlines and arms one
//! `CLOCK_MONOTONIC` timerfd at the soonest of them, so a static desktop wakes
//! without a frame. The output frame clock is a separate timer and disarms on
//! session pause. Idle time keeps running across a VT switch: this timer does
//! not.
//!
//! A held key or button does not move a deadline. Weston postpones idle until
//! release; the activity clock follows the last real event instead, matching
//! wlroots, Smithay, and Hyprland. Phase 2 turns elapsed deadlines into
//! `idled`. Nothing here advertises a protocol global.

use std::{
    collections::BTreeMap,
    os::fd::{AsFd, AsRawFd},
    time::Instant,
};

use nix::sys::timerfd::{self, Expiration, TimerFd, TimerFlags, TimerSetTimeFlags};

use crate::{
    io_uring::{model::IoUringAction, ring::RingId},
    runner::{AnyAction, Dispatcher, Model, ModelAction, Redispatcher},
    state::State,
};

/// Identity of one registered deadline across protocol notifications,
/// built-in idle policy stages, and the `before_sleep` safety cap.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IdleDeadlineId {
    ExtNotification(u64),
    PolicyTimeout(usize),
    SleepDelayCap,
    CacheTrim,
}

impl IdleDeadlineId {
    pub const fn from_raw(raw: u64) -> Self {
        Self::ExtNotification(raw)
    }

    pub const fn raw(self) -> u64 {
        match self {
            Self::ExtNotification(raw) => raw,
            Self::PolicyTimeout(idx) => idx as u64,
            Self::SleepDelayCap => u64::MAX,
            Self::CacheTrim => u64::MAX - 1,
        }
    }
}

/// Runtime shell around the idle deadline set.
///
/// Deadlines live here, not on the frame clock. Tests drive [`IdleSchedulerAction::Evaluate`]
/// with a chosen instant, or inject [`IdleSchedulerAction::Fired`], and never sleep.
#[derive(Debug)]
pub struct IdleScheduler {
    timer_fd: TimerFd,
    read_op_id: Option<RingId>,
    deadlines: BTreeMap<IdleDeadlineId, Instant>,
    armed_deadline: Option<Instant>,
    timer_needs_sync: bool,
    #[cfg(test)]
    timer_updates: usize,
    /// Deadlines reported by [`IdleScheduler::expire`], in (time, id) order.
    #[cfg(test)]
    fired: Vec<IdleDeadlineId>,
}

#[derive(Debug)]
pub enum IdleSchedulerAction {
    Start,
    SetDeadline {
        id: IdleDeadlineId,
        at: Instant,
    },
    ClearDeadline {
        id: IdleDeadlineId,
    },
    /// Report deadlines at or before `now`, then rearm to whatever remains.
    Evaluate {
        now: Instant,
    },
    Fired,
    Failed {
        error: std::io::Error,
    },
    Stop,
}

impl ModelAction for IdleSchedulerAction {}

impl IdleScheduler {
    pub fn new() -> Self {
        let timer_fd = TimerFd::new(
            timerfd::ClockId::CLOCK_MONOTONIC,
            TimerFlags::TFD_CLOEXEC | TimerFlags::TFD_NONBLOCK,
        )
        .expect("failed to create idle scheduler timerfd");
        Self {
            timer_fd,
            read_op_id: None,
            deadlines: BTreeMap::new(),
            armed_deadline: None,
            timer_needs_sync: false,
            #[cfg(test)]
            timer_updates: 0,
            #[cfg(test)]
            fired: Vec::new(),
        }
    }

    pub fn armed_deadline(&self) -> Option<Instant> {
        self.armed_deadline
    }

    #[cfg(test)]
    pub fn fired(&self) -> &[IdleDeadlineId] {
        &self.fired
    }

    pub fn deadline(&self, id: IdleDeadlineId) -> Option<Instant> {
        self.deadlines.get(&id).copied()
    }

    pub fn timer_is_armed(&self) -> bool {
        self.timer_fd.get().ok().flatten().is_some()
    }

    fn expire(&mut self, now: Instant, dispatcher: &mut Dispatcher) {
        let sleep_cap_expired = self
            .deadlines
            .get(&IdleDeadlineId::SleepDelayCap)
            .is_some_and(|&at| at <= now);
        #[cfg(test)]
        {
            let mut due: Vec<(Instant, IdleDeadlineId)> = self
                .deadlines
                .iter()
                .filter(|(_, at)| **at <= now)
                .map(|(id, at)| (*at, *id))
                .collect();
            if !due.is_empty() {
                due.sort_unstable();
                for (_, id) in &due {
                    self.deadlines.remove(id);
                }
                self.fired.extend(due.into_iter().map(|(_, id)| id));
            }
        }
        #[cfg(not(test))]
        self.deadlines.retain(|_, at| *at > now);
        if sleep_cap_expired {
            dispatcher.dispatch(crate::dbus::DbusAction::BeforeSleepSafetyTimeout);
        }
    }

    /// Arm the soonest remaining deadline. A zero `it_value` disarms a
    /// timerfd, so a deadline that is already due is reported here instead of
    /// programmed as a zero timeout.
    fn arm(&mut self, dispatcher: &mut Dispatcher) {
        loop {
            let Some(deadline) = self.deadlines.values().copied().min() else {
                if self.timer_needs_sync || self.armed_deadline.is_some() {
                    match self.timer_fd.unset() {
                        Ok(()) => {
                            self.armed_deadline = None;
                            self.timer_needs_sync = false;
                            #[cfg(test)]
                            {
                                self.timer_updates += 1;
                            }
                        }
                        Err(error) => {
                            self.timer_needs_sync = true;
                            log::warn!("failed to disarm idle scheduler timer: {error}");
                        }
                    }
                }
                break;
            };
            let now = Instant::now();
            if deadline <= now {
                self.expire(now, dispatcher);
                continue;
            }
            if !self.timer_needs_sync && self.armed_deadline == Some(deadline) {
                break;
            }
            let expiration = Expiration::OneShot(deadline.duration_since(now).into());
            match self.timer_fd.set(expiration, TimerSetTimeFlags::empty()) {
                Ok(()) => {
                    self.armed_deadline = Some(deadline);
                    self.timer_needs_sync = false;
                    #[cfg(test)]
                    {
                        self.timer_updates += 1;
                    }
                }
                Err(error) => {
                    self.timer_needs_sync = true;
                    log::warn!("failed to arm idle scheduler timer: {error}");
                }
            }
            break;
        }
        self.dispatch_read(dispatcher);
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
            dispatch_to: Redispatcher::to_any(|result| match result {
                Ok(_) => AnyAction::from(IdleSchedulerAction::Fired),
                Err(error) => AnyAction::from(IdleSchedulerAction::Failed { error }),
            }),
        });
    }
}

impl Model for IdleScheduler {
    type State = State;
    type Action = IdleSchedulerAction;

    const START: Option<Self::Action> = Some(IdleSchedulerAction::Start);
    const STOP: Option<Self::Action> = Some(IdleSchedulerAction::Stop);

    fn process(
        &mut self,
        state: &mut State,
        action: Self::Action,
        dispatcher: &mut Dispatcher,
    ) -> std::result::Result<(), crate::runner::ModelFailure> {
        match action {
            IdleSchedulerAction::Start => {
                self.arm(dispatcher);
                crate::idle_policy::sync_config(state, dispatcher, Instant::now());
            }
            IdleSchedulerAction::SetDeadline { id, at } => {
                self.deadlines.insert(id, at);
                self.arm(dispatcher);
                let now = Instant::now();
                crate::wayland_objects::ext_idle_notification_v1::evaluate(state, dispatcher, now);
                crate::idle_policy::evaluate(state, dispatcher, now);
            }
            IdleSchedulerAction::ClearDeadline { id } => {
                self.deadlines.remove(&id);
                self.arm(dispatcher);
            }
            IdleSchedulerAction::Evaluate { now } => {
                self.expire(now, dispatcher);
                self.arm(dispatcher);
                crate::wayland_objects::ext_idle_notification_v1::evaluate(state, dispatcher, now);
                crate::idle_policy::evaluate(state, dispatcher, now);
            }
            IdleSchedulerAction::Fired => {
                self.read_op_id = None;
                self.timer_needs_sync = true;
                let now = Instant::now();
                self.expire(now, dispatcher);
                self.arm(dispatcher);
                crate::wayland_objects::ext_idle_notification_v1::evaluate(state, dispatcher, now);
                crate::idle_policy::evaluate(state, dispatcher, now);
            }
            IdleSchedulerAction::Failed { error } => {
                self.read_op_id = None;
                log::warn!("idle scheduler timer read failed: {error}");
                self.dispatch_read(dispatcher);
            }
            IdleSchedulerAction::Stop => {
                self.armed_deadline = None;
                self.timer_needs_sync = false;
                if self.timer_fd.unset().is_ok() {
                    #[cfg(test)]
                    {
                        self.timer_updates += 1;
                    }
                }
                if let Some(read_op_id) = self.read_op_id.take() {
                    dispatcher.dispatch(IoUringAction::Cancel { target: read_op_id });
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            io_uring::model::IoUringAction, runner::Dispatcher, test_support::state_for_tests,
        },
        std::time::Duration,
    };

    fn id(raw: u64) -> IdleDeadlineId {
        IdleDeadlineId::from_raw(raw)
    }

    fn later(secs: u64) -> Instant {
        Instant::now() + Duration::from_secs(secs)
    }

    #[test]
    fn start_with_no_deadlines_leaves_the_timer_disarmed() {
        let mut state = state_for_tests();
        let mut scheduler = IdleScheduler::new();
        let mut dispatcher = Dispatcher::default();
        scheduler
            .process(&mut state, IdleSchedulerAction::Start, &mut dispatcher)
            .unwrap();
        assert!(scheduler.armed_deadline().is_none());
        assert!(!scheduler.timer_is_armed());
        assert!(dispatcher.test_has_queued_action(|action: &IoUringAction| {
            matches!(action, IoUringAction::Read { length: 8, .. })
        }));
    }

    #[test]
    fn the_timer_arms_to_the_sooner_of_two_deadlines() {
        let mut state = state_for_tests();
        let mut scheduler = IdleScheduler::new();
        let mut dispatcher = Dispatcher::default();
        let sooner = later(3_600);
        let later_deadline = later(7_200);
        scheduler
            .process(
                &mut state,
                IdleSchedulerAction::SetDeadline { id: id(1), at: later_deadline },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(
                &mut state,
                IdleSchedulerAction::SetDeadline { id: id(2), at: sooner },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(scheduler.armed_deadline(), Some(sooner));
        assert!(scheduler.timer_is_armed());
        assert_eq!(
            dispatcher.test_count_queued_action(|action: &IoUringAction| {
                matches!(action, IoUringAction::Read { .. })
            }),
            1
        );
    }

    #[test]
    fn evaluate_reports_only_deadlines_at_or_before_now_and_rearms() {
        let mut state = state_for_tests();
        let mut scheduler = IdleScheduler::new();
        let mut dispatcher = Dispatcher::default();
        let sooner = later(3_600);
        let later_deadline = later(7_200);
        scheduler
            .process(
                &mut state,
                IdleSchedulerAction::SetDeadline { id: id(7), at: later_deadline },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(
                &mut state,
                IdleSchedulerAction::SetDeadline { id: id(3), at: sooner },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(&mut state, IdleSchedulerAction::Evaluate { now: sooner }, &mut dispatcher)
            .unwrap();
        assert_eq!(scheduler.fired(), &[id(3)]);
        assert_eq!(scheduler.deadline(id(3)), None);
        assert_eq!(scheduler.deadline(id(7)), Some(later_deadline));
        assert_eq!(scheduler.armed_deadline(), Some(later_deadline));
        assert!(scheduler.timer_is_armed());
    }

    #[test]
    fn equal_deadlines_fire_in_id_order_and_a_second_pass_does_not_repeat() {
        let mut state = state_for_tests();
        let mut scheduler = IdleScheduler::new();
        let mut dispatcher = Dispatcher::default();
        let at = later(3_600);
        scheduler
            .process(
                &mut state,
                IdleSchedulerAction::SetDeadline { id: id(2), at },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(
                &mut state,
                IdleSchedulerAction::SetDeadline { id: id(1), at },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(&mut state, IdleSchedulerAction::Evaluate { now: at }, &mut dispatcher)
            .unwrap();
        assert_eq!(scheduler.fired(), &[id(1), id(2)]);
        assert!(scheduler.armed_deadline().is_none());
        assert!(!scheduler.timer_is_armed());
        scheduler
            .process(&mut state, IdleSchedulerAction::Evaluate { now: at }, &mut dispatcher)
            .unwrap();
        assert_eq!(scheduler.fired(), &[id(1), id(2)]);
    }

    #[test]
    fn an_already_due_deadline_is_reported_without_arming() {
        let mut state = state_for_tests();
        let mut scheduler = IdleScheduler::new();
        let mut dispatcher = Dispatcher::default();
        let due = Instant::now() - Duration::from_secs(1);
        scheduler
            .process(
                &mut state,
                IdleSchedulerAction::SetDeadline { id: id(4), at: due },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(scheduler.fired(), &[id(4)]);
        assert!(scheduler.armed_deadline().is_none());
        assert!(!scheduler.timer_is_armed());
    }

    #[test]
    fn clearing_the_sooner_deadline_rearms_the_later_one() {
        let mut state = state_for_tests();
        let mut scheduler = IdleScheduler::new();
        let mut dispatcher = Dispatcher::default();
        let sooner = later(3_600);
        let later_deadline = later(7_200);
        scheduler
            .process(
                &mut state,
                IdleSchedulerAction::SetDeadline { id: id(1), at: sooner },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(
                &mut state,
                IdleSchedulerAction::SetDeadline { id: id(2), at: later_deadline },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(&mut state, IdleSchedulerAction::ClearDeadline { id: id(1) }, &mut dispatcher)
            .unwrap();
        assert_eq!(scheduler.armed_deadline(), Some(later_deadline));
        assert!(scheduler.timer_is_armed());
        assert!(scheduler.fired().is_empty());
    }

    #[test]
    fn a_fired_timer_leaves_a_future_deadline_armed() {
        let mut state = state_for_tests();
        let mut scheduler = IdleScheduler::new();
        let mut dispatcher = Dispatcher::default();
        let deadline = later(3_600);
        scheduler
            .process(
                &mut state,
                IdleSchedulerAction::SetDeadline { id: id(1), at: deadline },
                &mut dispatcher,
            )
            .unwrap();
        scheduler
            .process(&mut state, IdleSchedulerAction::Fired, &mut dispatcher)
            .unwrap();
        assert!(scheduler.fired().is_empty());
        assert_eq!(scheduler.deadline(id(1)), Some(deadline));
        assert_eq!(scheduler.armed_deadline(), Some(deadline));
        assert!(scheduler.timer_is_armed());
    }

    #[test]
    fn session_pause_does_not_disarm_the_idle_timer() {
        let mut state = state_for_tests();
        let mut scheduler = IdleScheduler::new();
        let mut dispatcher = Dispatcher::default();
        let deadline = later(3_600);
        scheduler
            .process(
                &mut state,
                IdleSchedulerAction::SetDeadline { id: id(1), at: deadline },
                &mut dispatcher,
            )
            .unwrap();
        state.session_active = false;
        assert_eq!(scheduler.armed_deadline(), Some(deadline));
        assert!(scheduler.timer_is_armed());
        scheduler
            .process(&mut state, IdleSchedulerAction::Evaluate { now: deadline }, &mut dispatcher)
            .unwrap();
        assert_eq!(scheduler.fired(), &[id(1)]);
        assert!(!state.session_active);
    }

    #[test]
    fn stop_cancels_the_pending_timer_read() {
        let mut state = state_for_tests();
        let mut scheduler = IdleScheduler::new();
        let mut dispatcher = Dispatcher::default();
        scheduler
            .process(&mut state, IdleSchedulerAction::Start, &mut dispatcher)
            .unwrap();
        scheduler
            .process(&mut state, IdleSchedulerAction::Stop, &mut dispatcher)
            .unwrap();
        assert!(scheduler.armed_deadline().is_none());
        assert!(!scheduler.timer_is_armed());
        assert!(dispatcher.test_has_queued_action(|action: &IoUringAction| {
            matches!(action, IoUringAction::Cancel { .. })
        }));
    }

    #[test]
    fn ext_idle_notifier_and_idle_inhibit_are_advertised() {
        let state = state_for_tests();
        assert!(state.globals.contains_interface("ext_idle_notifier_v1"));
        assert!(state
            .globals
            .contains_interface("zwp_idle_inhibit_manager_v1"));
    }

    #[test]
    fn sleep_delay_cap_expiry_dispatches_safety_timeout() {
        let mut state = state_for_tests();
        let mut scheduler = IdleScheduler::new();
        let mut dispatcher = Dispatcher::default();

        let cap = later(5);
        scheduler
            .process(
                &mut state,
                IdleSchedulerAction::SetDeadline { id: IdleDeadlineId::SleepDelayCap, at: cap },
                &mut dispatcher,
            )
            .unwrap();
        assert!(!dispatcher.test_has_queued_action(|action: &crate::dbus::DbusAction| {
            matches!(action, crate::dbus::DbusAction::BeforeSleepSafetyTimeout)
        }));

        scheduler
            .process(&mut state, IdleSchedulerAction::Evaluate { now: cap }, &mut dispatcher)
            .unwrap();
        assert_eq!(
            dispatcher.test_count_queued_action(|action: &crate::dbus::DbusAction| {
                matches!(action, crate::dbus::DbusAction::BeforeSleepSafetyTimeout)
            }),
            1
        );
        assert_eq!(scheduler.deadline(IdleDeadlineId::SleepDelayCap), None);
    }

    #[test]
    fn arm_skips_redundant_timerfd_updates_when_earliest_unchanged() {
        let mut state = state_for_tests();
        let mut scheduler = IdleScheduler::new();
        let mut dispatcher = Dispatcher::default();

        // Start with no deadlines performs 0 timerfd updates.
        scheduler
            .process(&mut state, IdleSchedulerAction::Start, &mut dispatcher)
            .unwrap();
        assert_eq!(scheduler.timer_updates, 0);

        // Arming the initial deadline performs 1 timerfd update.
        let earliest = later(3_600);
        scheduler
            .process(
                &mut state,
                IdleSchedulerAction::SetDeadline { id: id(1), at: earliest },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(scheduler.timer_updates, 1);
        assert_eq!(scheduler.armed_deadline(), Some(earliest));

        // Adding, updating, and removing a later deadline must not touch timerfd.
        scheduler
            .process(
                &mut state,
                IdleSchedulerAction::SetDeadline { id: id(2), at: later(7_200) },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(scheduler.timer_updates, 1);
        scheduler
            .process(
                &mut state,
                IdleSchedulerAction::SetDeadline { id: id(2), at: later(10_800) },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(scheduler.timer_updates, 1);
        scheduler
            .process(&mut state, IdleSchedulerAction::ClearDeadline { id: id(2) }, &mut dispatcher)
            .unwrap();
        assert_eq!(scheduler.timer_updates, 1);
        assert_eq!(scheduler.armed_deadline(), Some(earliest));
        assert!(scheduler.timer_is_armed());

        // Synthetic Fired marks timer_needs_sync so arm() re-programs the kernel timerfd.
        scheduler
            .process(&mut state, IdleSchedulerAction::Fired, &mut dispatcher)
            .unwrap();
        assert_eq!(scheduler.timer_updates, 2);
        assert_eq!(scheduler.armed_deadline(), Some(earliest));
        assert!(scheduler.timer_is_armed());

        // Clearing the last deadline unsets once; subsequent ClearDeadline is a no-op.
        scheduler
            .process(&mut state, IdleSchedulerAction::ClearDeadline { id: id(1) }, &mut dispatcher)
            .unwrap();
        assert_eq!(scheduler.timer_updates, 3);
        assert_eq!(scheduler.armed_deadline(), None);
        assert!(!scheduler.timer_is_armed());

        scheduler
            .process(&mut state, IdleSchedulerAction::ClearDeadline { id: id(1) }, &mut dispatcher)
            .unwrap();
        assert_eq!(scheduler.timer_updates, 3);
    }
}
