//! Output power (DPMS). `Output::powered` is the wanted state; the output's
//! DRM model applies it with `DrmAction::SyncPower`. See ARCHITECTURE.md 5.5.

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
    use super::*;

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
