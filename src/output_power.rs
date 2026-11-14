//! Output power (DPMS). `Output::powered` is the wanted state; the output's
//! DRM model applies it with `DrmAction::SyncPower`. See ARCHITECTURE.md 5.5.

use std::time::{Duration, Instant};

use crate::{
    drm::DrmAction,
    runner::Dispatcher,
    state::{OutputId, State},
};

/// After a failed power on, input this soon does not retry it.
pub(crate) const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(1);

/// Record the wanted power state of one output and let its DRM model apply it.
/// `false` when nothing changed: unknown or disabled output, or already so.
pub(crate) fn set_output_power(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    output_id: OutputId,
    on: bool,
) -> bool {
    let Some(output) = state.outputs.try_get_mut(output_id) else {
        return false;
    };
    if !output.enabled || output.powered == on {
        return false;
    }
    output.powered = on;
    log::info!("output {}: power {}", output.name, if on { "on" } else { "off" });
    dispatcher.dispatch_to(output_id, DrmAction::SyncPower);
    if !on {
        crate::wayland_objects::ext_session_lock_v1::on_output_powered_off(
            state, output_id, dispatcher,
        );
    }
    true
}

/// A power on failed its TEST_ONLY: turn the output back off and hold retries.
pub(crate) fn power_on_failed(state: &mut State, dispatcher: &mut Dispatcher, output_id: OutputId) {
    state.output_power_retry_after = Some(Instant::now() + RETRY_AFTER_FAILURE);
    set_output_power(state, dispatcher, output_id, false);
}

/// What `DrmAction::SyncPower` does for one output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PowerStep {
    /// Paused session, or wanted off and already off.
    Nothing,
    /// Wanted on and the CRTC is on: (re)start the frame clock with the
    /// idempotent `OutputSchedulerAction::Restored`.
    ResumeClock,
    /// A page flip is in flight; `handle_flip_complete` or
    /// `handle_flip_watchdog` dispatches `SyncPower` again.
    WaitForFlip,
    /// Disarm the scheduler and commit `ACTIVE=0`.
    TurnOff,
    /// Arm the CRTC restore and send `Restored`.
    TurnOn,
}

pub(crate) fn power_step(
    session_active: bool,
    want_on: bool,
    crtc_powered: bool,
    waiting: bool,
) -> PowerStep {
    if !session_active {
        return PowerStep::Nothing;
    }
    if want_on == crtc_powered {
        return if want_on { PowerStep::ResumeClock } else { PowerStep::Nothing };
    }
    if waiting {
        return PowerStep::WaitForFlip;
    }
    if want_on {
        PowerStep::TurnOn
    } else {
        PowerStep::TurnOff
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::test_support::{state_for_tests, test_output_drm1},
    };

    #[test]
    fn set_output_power_records_the_state_and_asks_the_drm_model() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let id = state.insert_output(test_output_drm1(0, 0, 800, 600));
        assert!(set_output_power(&mut state, &mut dispatcher, id, false));
        assert!(!state.output_powered(id));
        assert!(dispatcher.test_has_queued_action_for::<DrmAction, OutputId>(id, |action| {
            matches!(action, DrmAction::SyncPower)
        }));
        assert!(!set_output_power(&mut state, &mut dispatcher, id, false));
        assert!(set_output_power(&mut state, &mut dispatcher, id, true));
        assert!(state.output_powered(id));
    }

    #[test]
    fn a_disabled_or_unknown_output_is_not_power_controlled() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let id = state.insert_output(test_output_drm1(0, 0, 800, 600));
        state.outputs.get_mut(id).enabled = false;
        assert!(!set_output_power(&mut state, &mut dispatcher, id, false));
        assert!(state.output_powered(id));
        state.outputs.remove(id);
        assert!(!set_output_power(&mut state, &mut dispatcher, id, false));
    }

    #[test]
    fn a_failed_power_on_turns_the_output_off_and_holds_retries() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let id = state.insert_output(test_output_drm1(0, 0, 800, 600));
        power_on_failed(&mut state, &mut dispatcher, id);
        assert!(!state.output_powered(id));
        assert!(state.output_power_retry_after.is_some());
    }

    #[test]
    fn power_step_does_nothing_while_paused() {
        for want_on in [false, true] {
            for crtc_powered in [false, true] {
                for waiting in [false, true] {
                    assert_eq!(
                        power_step(false, want_on, crtc_powered, waiting),
                        PowerStep::Nothing
                    );
                }
            }
        }
    }

    #[test]
    fn power_step_table() {
        assert_eq!(power_step(true, true, true, false), PowerStep::ResumeClock);
        assert_eq!(power_step(true, true, true, true), PowerStep::ResumeClock);
        assert_eq!(power_step(true, false, false, false), PowerStep::Nothing);
        assert_eq!(power_step(true, false, false, true), PowerStep::Nothing);
        assert_eq!(power_step(true, false, true, true), PowerStep::WaitForFlip);
        assert_eq!(power_step(true, true, false, true), PowerStep::WaitForFlip);
        assert_eq!(power_step(true, false, true, false), PowerStep::TurnOff);
        assert_eq!(power_step(true, true, false, false), PowerStep::TurnOn);
    }

    #[test]
    fn off_then_on_during_a_flip_resumes_the_clock() {
        // Off requested while a flip is in flight: wait for it.
        assert_eq!(power_step(true, false, true, true), PowerStep::WaitForFlip);
        // On requested before that flip completes, KMS never went off.
        assert_eq!(power_step(true, true, true, true), PowerStep::ResumeClock);
    }
}
