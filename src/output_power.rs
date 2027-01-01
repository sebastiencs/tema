//! Output power (DPMS). `Output::powered` is the wanted state; the output's
//! DRM model applies it with `DrmAction::SyncPower`. See ARCHITECTURE.md 5.5.

use std::time::{Duration, Instant};

use crate::{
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
    crate::drm::dispatch_output_sync_power(state, output_id, dispatcher);
    dispatcher.dispatch(crate::clients::ClientManagerAction::OutputPowerChanged {
        output_id,
        powered: on,
    });
    crate::ipc::mark_dirty_topics(state, dispatcher, crate::ipc::TopicMask::OUTPUTS);
    if !on {
        crate::wayland_objects::ext_session_lock_v1::on_output_powered_off(
            state, output_id, dispatcher,
        );
        for mirror_id in state.output_mirrors_of(output_id) {
            crate::drm::request_output(state, mirror_id, dispatcher);
        }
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

/// IPC selector. `None` is every enabled output; a name must match `Output::name`.
pub(crate) fn outputs_by_name(state: &State, name: Option<&str>) -> Result<Vec<OutputId>, String> {
    let output_ids = state
        .outputs
        .iter()
        .filter(|(_, output)| output.enabled && name.is_none_or(|name| output.name == name))
        .map(|(output_id, _)| output_id)
        .collect::<Vec<_>>();
    match name {
        Some(name) if output_ids.is_empty() => Err(format!("no output named `{name}`")),
        _ => Ok(output_ids),
    }
}

pub(crate) fn set_all_outputs_power(state: &mut State, dispatcher: &mut Dispatcher, on: bool) {
    let output_ids = state
        .outputs
        .iter()
        .map(|(output_id, _)| output_id)
        .collect::<Vec<_>>();
    for output_id in output_ids {
        set_output_power(state, dispatcher, output_id, on);
    }
}

/// The single wake function: user input turns every powered-off output back on,
/// and asks `Udev` to reprobe awaiting DRM devices when at least one live DRM
/// device has no connected monitor.
/// Called at press, motion, scroll, gesture, touch-down and tablet sites, never
/// for key or button releases. Called before the event is routed; the event is
/// still delivered. Within `RETRY_AFTER_FAILURE` of a failed power on it does nothing
/// for DPMS power-on.
pub(crate) fn wake_on_input(state: &mut State, dispatcher: &mut Dispatcher) {
    if state.session_active && state.has_awaiting_drm_monitor {
        dispatcher.dispatch(crate::udev::UdevAction::ProbeAwaitingMonitors);
    }
    if state
        .outputs
        .iter()
        .all(|(_, output)| output.powered || !output.enabled)
    {
        return;
    }
    if state
        .output_power_retry_after
        .is_some_and(|retry_after| Instant::now() < retry_after)
    {
        return;
    }
    set_all_outputs_power(state, dispatcher, true);
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            drm::DrmAction,
            test_support::{state_for_tests, test_output_drm1, test_output_drm1_crtc},
        },
    };

    fn power_all_off(state: &mut State, dispatcher: &mut Dispatcher) {
        set_all_outputs_power(state, dispatcher, false);
    }

    #[test]
    fn wake_on_input_turns_every_off_output_on() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let first = state.insert_output(test_output_drm1(0, 0, 800, 600));
        let second = state.insert_output(test_output_drm1_crtc(2, 800, 0, 800, 600));
        power_all_off(&mut state, &mut dispatcher);
        wake_on_input(&mut state, &mut dispatcher);
        assert!(state.output_powered(first));
        assert!(state.output_powered(second));
    }

    #[test]
    fn wake_on_input_waits_after_a_failed_power_on() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let id = state.insert_output(test_output_drm1(0, 0, 800, 600));
        power_all_off(&mut state, &mut dispatcher);
        state.output_power_retry_after = Some(Instant::now() + Duration::from_secs(60));
        wake_on_input(&mut state, &mut dispatcher);
        assert!(!state.output_powered(id));
        state.output_power_retry_after = None;
        wake_on_input(&mut state, &mut dispatcher);
        assert!(state.output_powered(id));
    }

    #[test]
    fn wake_on_input_does_nothing_when_every_output_is_on() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        state.insert_output(test_output_drm1(0, 0, 800, 600));
        wake_on_input(&mut state, &mut dispatcher);
        assert!(!dispatcher.test_has_queued_action(|action: &DrmAction| {
            matches!(action, DrmAction::SyncPower)
        }));
    }

    #[test]
    fn wake_on_input_probes_awaiting_monitors_when_session_active_and_awaiting() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        state.session_active = true;
        state.has_awaiting_drm_monitor = true;
        wake_on_input(&mut state, &mut dispatcher);
        assert!(dispatcher.test_has_queued_action(|action: &crate::udev::UdevAction| {
            matches!(action, crate::udev::UdevAction::ProbeAwaitingMonitors)
        }));
    }

    #[test]
    fn wake_on_input_does_not_probe_when_session_inactive_or_none_awaiting() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        state.session_active = false;
        state.has_awaiting_drm_monitor = true;
        wake_on_input(&mut state, &mut dispatcher);
        assert!(!dispatcher.test_has_queued_action(|action: &crate::udev::UdevAction| {
            matches!(action, crate::udev::UdevAction::ProbeAwaitingMonitors)
        }));

        let mut dispatcher = Dispatcher::default();
        state.session_active = true;
        state.has_awaiting_drm_monitor = false;
        wake_on_input(&mut state, &mut dispatcher);
        assert!(!dispatcher.test_has_queued_action(|action: &crate::udev::UdevAction| {
            matches!(action, crate::udev::UdevAction::ProbeAwaitingMonitors)
        }));
    }

    #[test]
    fn a_bound_power_key_is_ignored_while_the_session_is_locked() {
        use crate::config::{CompositorAction, RuntimeConfig};
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let id = state.insert_output(test_output_drm1(0, 0, 800, 600));
        state.config = RuntimeConfig::parse_for_test(
            r#"
            binds {
                "F1" { power-off-outputs; }
            }
            "#,
            &state.xkb,
        )
        .unwrap();
        state.session_lock.mark_locked_for_tests();
        assert_eq!(
            state
                .config
                .binding_for_key(&state.seats.seat0.keyboard, 59),
            Some(CompositorAction::PowerOffOutputs)
        );
        crate::seat::handle_keyboard_key(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            59,
            1,
            20,
        );
        assert!(state.output_powered(id));
    }

    #[test]
    fn outputs_by_name_matches_names_and_rejects_unknown_ones() {
        let mut state = state_for_tests();
        let first = state.insert_output(test_output_drm1(0, 0, 800, 600));
        let second = state.insert_output(test_output_drm1_crtc(2, 800, 0, 800, 600));
        let name = state.outputs.get(first).name.clone();
        assert_eq!(outputs_by_name(&state, Some(&name)), Ok(vec![first]));
        let all = outputs_by_name(&state, None).unwrap();
        assert!(all.contains(&first) && all.contains(&second));
        assert_eq!(
            outputs_by_name(&state, Some("DP-9")),
            Err("no output named `DP-9`".to_string())
        );
    }

    #[test]
    fn power_bindings_turn_every_output_off_and_on() {
        use crate::config::{execute_action, CompositorAction};
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let first = state.insert_output(test_output_drm1(0, 0, 800, 600));
        let second = state.insert_output(test_output_drm1_crtc(2, 800, 0, 800, 600));
        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::PowerOffOutputs,
        );
        assert!(!state.output_powered(first));
        assert!(!state.output_powered(second));
        execute_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            CompositorAction::PowerOnOutputs,
        );
        assert!(state.output_powered(first));
        assert!(state.output_powered(second));
    }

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
        assert!(dispatcher.test_has_queued_action(|action: &crate::clients::ClientManagerAction| {
            matches!(
                action,
                crate::clients::ClientManagerAction::OutputPowerChanged { output_id, powered: false }
                    if *output_id == id
            )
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
    fn a_layout_disabled_output_is_never_relit_by_the_power_path() {
        let mut state = state_for_tests();
        let output_id = state.outputs.insert(test_output_drm1(0, 0, 1920, 1080));
        state.outputs[output_id].enabled = false;
        state.outputs[output_id].powered = true;
        assert_eq!(
            power_step(true, state.output_wants_crtc(output_id), false, false),
            PowerStep::Nothing
        );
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
