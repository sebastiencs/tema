use std::time::{Duration, Instant};

use crate::{
    config::{LidCloseAction, PowerConfig},
    system::{PowerAction, UpowerRootState},
};

/// Maximum time to wait for `SessionLock { locked: true }` before proceeding with suspend.
pub const LOCK_WAIT_TIMEOUT: Duration = Duration::from_millis(2500);

/// Pure side-effect emitted by [`PowerPolicyEngine`] for the daemon main loop to execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PowerEffect {
    SetLidInhibit(bool),
    SetOutputEnabled { output: String, enabled: bool },
    SetOutputPower { output: Option<String>, on: bool },
    SpawnLockScreen,
    RunPowerAction(PowerAction),
}

/// Returns `true` when `output` represents a physical connector rather than a virtual compositor output.
pub fn is_physical_output(output: &tema_ipc::Output) -> bool {
    !(output.make == "tema" && output.model == "virtual")
}

/// Returns `true` when `name` identifies a built-in laptop panel connector (`eDP-*`, `LVDS-*`, `DSI-*`).
pub fn is_internal_connector(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("edp-") || lower.starts_with("lvds-") || lower.starts_with("dsi-")
}

/// Returns `true` when at least one enabled physical external output is currently active.
pub fn has_enabled_external(outputs: &[tema_ipc::Output]) -> bool {
    outputs
        .iter()
        .any(|o| o.enabled && is_physical_output(o) && !is_internal_connector(&o.name))
}

fn should_inhibit(config: PowerConfig, upower: UpowerRootState) -> bool {
    upower.synced
        && upower.lid_is_present
        && (config.lid_close_ac != LidCloseAction::Ignore
            || config.lid_close_battery != LidCloseAction::Ignore
            || config.ignore_lid_when_docked)
}

/// Pure-logic state machine governing lid-close policies, `logind` lid inhibition,
/// docked internal panel lifecycle, and lock-before-suspend readiness waits.
pub struct PowerPolicyEngine {
    config: PowerConfig,
    inhibit_active: bool,
    prev_lid_closed: Option<bool>,
    prev_has_external: bool,
    disabled_internal_outputs: Vec<String>,
    outputs_powered_off_by_lid: bool,
    pending_action: Option<(PowerAction, Instant)>,
}

impl PowerPolicyEngine {
    /// Create a new [`PowerPolicyEngine`] initialized with `config`.
    pub fn new(config: PowerConfig) -> Self {
        Self {
            config,
            inhibit_active: false,
            prev_lid_closed: None,
            prev_has_external: false,
            disabled_internal_outputs: Vec::new(),
            outputs_powered_off_by_lid: false,
            pending_action: None,
        }
    }

    /// Update configuration (e.g. after config reload) and reconcile the `logind` lid inhibitor.
    pub fn set_config(&mut self, config: PowerConfig, upower: UpowerRootState) -> Vec<PowerEffect> {
        self.config = config;
        let mut effects = Vec::new();
        self.sync_inhibit(&mut effects, upower);
        effects
    }

    /// Process updated UPower root state (`LidIsPresent`, `LidIsClosed`, `OnBattery`).
    pub fn on_upower_update(
        &mut self,
        upower: UpowerRootState,
        outputs: &[tema_ipc::Output],
        session_locked: bool,
        now: Instant,
    ) -> Vec<PowerEffect> {
        let mut effects = Vec::new();
        self.sync_inhibit(&mut effects, upower);

        if !upower.synced {
            return effects;
        }

        if self.prev_lid_closed.is_none() {
            if !outputs.is_empty() {
                self.reconcile_startup(&mut effects, upower, outputs);
            }
            return effects;
        }

        let prev_closed = self.prev_lid_closed.unwrap_or(upower.lid_is_closed);
        if !prev_closed && upower.lid_is_closed {
            self.handle_lid_closed(&mut effects, upower, outputs, session_locked, now);
        } else if prev_closed && !upower.lid_is_closed {
            self.handle_lid_opened(&mut effects);
        }

        self.prev_lid_closed = Some(upower.lid_is_closed);
        self.prev_has_external = has_enabled_external(outputs);
        effects
    }

    /// Process `tema-ipc` output topology changes (initial sync and monitor hotplug).
    pub fn on_outputs_changed(
        &mut self,
        upower: UpowerRootState,
        outputs: &[tema_ipc::Output],
        session_locked: bool,
        now: Instant,
    ) -> Vec<PowerEffect> {
        let mut effects = Vec::new();
        if !upower.synced {
            return effects;
        }

        if self.prev_lid_closed.is_none() {
            if !outputs.is_empty() {
                self.reconcile_startup(&mut effects, upower, outputs);
            }
            return effects;
        }

        let has_external = has_enabled_external(outputs);
        if self.config.ignore_lid_when_docked
            && upower.lid_is_closed
            && self.prev_has_external
            && !has_external
        {
            // Last external monitor unplugged while closed in docked mode: compositor
            // auto-restores internal output, so clear tracked disables and run undocked policy.
            self.disabled_internal_outputs.clear();
            self.execute_undocked_lid_action(&mut effects, upower, session_locked, now);
        }

        self.prev_has_external = has_external;
        effects
    }

    /// Notify the engine that the compositor session lock state changed.
    pub fn on_session_lock_changed(&mut self, session_locked: bool) -> Vec<PowerEffect> {
        let mut effects = Vec::new();
        if session_locked {
            if let Some((action, _)) = self.pending_action.take() {
                effects.push(PowerEffect::RunPowerAction(action));
            }
        }
        effects
    }

    /// Advance timers; executes any pending suspend action whose lock-readiness deadline elapsed.
    pub fn tick(&mut self, now: Instant) -> Vec<PowerEffect> {
        let mut effects = Vec::new();
        if let Some((_, deadline)) = self.pending_action {
            if now >= deadline {
                if let Some((action, _)) = self.pending_action.take() {
                    effects.push(PowerEffect::RunPowerAction(action));
                }
            }
        }
        effects
    }

    /// Next timer deadline needed by the engine (for `poll()` timeout calculation).
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending_action.map(|(_, deadline)| deadline)
    }

    fn sync_inhibit(&mut self, effects: &mut Vec<PowerEffect>, upower: UpowerRootState) {
        let want = should_inhibit(self.config, upower);
        if want != self.inhibit_active {
            self.inhibit_active = want;
            effects.push(PowerEffect::SetLidInhibit(want));
        }
    }

    fn reconcile_startup(
        &mut self,
        effects: &mut Vec<PowerEffect>,
        upower: UpowerRootState,
        outputs: &[tema_ipc::Output],
    ) {
        let has_external = has_enabled_external(outputs);
        self.prev_lid_closed = Some(upower.lid_is_closed);
        self.prev_has_external = has_external;

        if !upower.lid_is_closed {
            for output in outputs {
                if is_physical_output(output)
                    && is_internal_connector(&output.name)
                    && !output.enabled
                {
                    effects.push(PowerEffect::SetOutputEnabled {
                        output: output.name.clone(),
                        enabled: true,
                    });
                }
            }
        } else if self.config.ignore_lid_when_docked && has_external {
            self.disable_internal_outputs(effects, outputs);
        }
    }

    fn handle_lid_closed(
        &mut self,
        effects: &mut Vec<PowerEffect>,
        upower: UpowerRootState,
        outputs: &[tema_ipc::Output],
        session_locked: bool,
        now: Instant,
    ) {
        if self.config.ignore_lid_when_docked && has_enabled_external(outputs) {
            self.disable_internal_outputs(effects, outputs);
        } else {
            self.execute_undocked_lid_action(effects, upower, session_locked, now);
        }
    }

    fn handle_lid_opened(&mut self, effects: &mut Vec<PowerEffect>) {
        self.pending_action = None;

        for output in self.disabled_internal_outputs.drain(..) {
            effects.push(PowerEffect::SetOutputEnabled { output, enabled: true });
        }

        if self.outputs_powered_off_by_lid {
            self.outputs_powered_off_by_lid = false;
            effects.push(PowerEffect::SetOutputPower { output: None, on: true });
        }
    }

    fn disable_internal_outputs(
        &mut self,
        effects: &mut Vec<PowerEffect>,
        outputs: &[tema_ipc::Output],
    ) {
        for output in outputs {
            if output.enabled && is_physical_output(output) && is_internal_connector(&output.name) {
                if !self.disabled_internal_outputs.contains(&output.name) {
                    self.disabled_internal_outputs.push(output.name.clone());
                }
                effects.push(PowerEffect::SetOutputEnabled {
                    output: output.name.clone(),
                    enabled: false,
                });
            }
        }
    }

    fn execute_undocked_lid_action(
        &mut self,
        effects: &mut Vec<PowerEffect>,
        upower: UpowerRootState,
        session_locked: bool,
        now: Instant,
    ) {
        let action = if upower.on_battery {
            self.config.lid_close_battery
        } else {
            self.config.lid_close_ac
        };

        match action {
            LidCloseAction::Ignore => {}
            LidCloseAction::Lock => {
                if !session_locked {
                    effects.push(PowerEffect::SpawnLockScreen);
                }
            }
            LidCloseAction::PowerOffOutputs => {
                self.outputs_powered_off_by_lid = true;
                effects.push(PowerEffect::SetOutputPower { output: None, on: false });
            }
            LidCloseAction::Suspend | LidCloseAction::Hibernate | LidCloseAction::HybridSleep => {
                self.schedule_suspend(effects, session_locked, now);
            }
        }
    }

    fn schedule_suspend(
        &mut self,
        effects: &mut Vec<PowerEffect>,
        session_locked: bool,
        now: Instant,
    ) {
        if self.config.lock_before_suspend && !session_locked {
            effects.push(PowerEffect::SpawnLockScreen);
            self.pending_action = Some((PowerAction::Suspend, now + LOCK_WAIT_TIMEOUT));
        } else {
            effects.push(PowerEffect::RunPowerAction(PowerAction::Suspend));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_output(name: &str, make: &str, model: &str, enabled: bool) -> tema_ipc::Output {
        tema_ipc::Output {
            name: name.to_string(),
            make: make.to_string(),
            model: model.to_string(),
            description: format!("{make} {model}"),
            enabled,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            refresh_mhz: 60_000,
            scale: 1.0,
            active_workspace: None,
            powered: true,
            modes: Vec::new(),
            mirror_of: None,
            supersample: None,
        }
    }

    fn edp(enabled: bool) -> tema_ipc::Output {
        make_output("eDP-1", "BOE", "Panel", enabled)
    }

    fn external(name: &str, enabled: bool) -> tema_ipc::Output {
        make_output(name, "Dell", "U2723QE", enabled)
    }

    fn virtual_out() -> tema_ipc::Output {
        make_output("VIRTUAL-1", "tema", "virtual", true)
    }

    fn lid_state(present: bool, closed: bool, on_battery: bool) -> UpowerRootState {
        UpowerRootState {
            synced: true,
            lid_is_present: present,
            lid_is_closed: closed,
            on_battery,
        }
    }

    #[test]
    fn inhibit_acquired_when_lid_present_and_released_when_all_ignore() {
        let now = Instant::now();
        let mut engine = PowerPolicyEngine::new(PowerConfig::default());

        // Before sync, no inhibitor is acquired.
        assert_eq!(
            engine.on_upower_update(UpowerRootState::default(), &[], false, now),
            Vec::new()
        );

        // Desktop without lid never acquires inhibitor.
        let no_lid = lid_state(false, false, false);
        assert_eq!(engine.on_upower_update(no_lid, &[], false, now), Vec::new());

        // Laptop with lid present acquires inhibitor even before outputs arrive.
        let with_lid = lid_state(true, false, false);
        assert_eq!(
            engine.on_upower_update(with_lid, &[], false, now),
            vec![PowerEffect::SetLidInhibit(true)]
        );

        // Idempotent while state remains the same.
        assert_eq!(engine.on_upower_update(with_lid, &[], false, now), Vec::new());

        // Switching all lid policies to Ignore (and docked ignore off) releases inhibitor.
        let all_ignore = PowerConfig {
            lid_close_ac: LidCloseAction::Ignore,
            lid_close_battery: LidCloseAction::Ignore,
            ignore_lid_when_docked: false,
            lock_before_suspend: true,
            ..PowerConfig::default()
        };
        assert_eq!(
            engine.set_config(all_ignore, with_lid),
            vec![PowerEffect::SetLidInhibit(false)]
        );
        assert_eq!(engine.set_config(all_ignore, with_lid), Vec::new());

        // Re-enabling docked ignore re-acquires inhibitor.
        let docked_only = PowerConfig { ignore_lid_when_docked: true, ..all_ignore };
        assert_eq!(
            engine.set_config(docked_only, with_lid),
            vec![PowerEffect::SetLidInhibit(true)]
        );
    }

    #[test]
    fn docked_lid_close_disables_internal_and_open_reenables() {
        let now = Instant::now();
        let mut engine = PowerPolicyEngine::new(PowerConfig::default());
        let outputs = vec![edp(true), external("DP-1", true)];

        // Startup sync with lid open acquires inhibitor only.
        assert_eq!(
            engine.on_upower_update(lid_state(true, false, false), &outputs, false, now),
            vec![PowerEffect::SetLidInhibit(true)]
        );

        // Closing lid while docked disables only internal eDP-1 (no suspend/lock).
        assert_eq!(
            engine.on_upower_update(lid_state(true, true, false), &outputs, false, now),
            vec![PowerEffect::SetOutputEnabled { output: "eDP-1".to_string(), enabled: false }]
        );

        // Opening lid re-enables eDP-1.
        assert_eq!(
            engine.on_upower_update(lid_state(true, false, false), &outputs, false, now),
            vec![PowerEffect::SetOutputEnabled { output: "eDP-1".to_string(), enabled: true }]
        );
    }

    #[test]
    fn unplugging_last_external_while_closed_triggers_undocked_policy() {
        let t0 = Instant::now();
        let mut engine = PowerPolicyEngine::new(PowerConfig::default());
        let docked = vec![edp(true), external("DP-1", true), external("HDMI-A-1", true)];

        assert_eq!(
            engine.on_upower_update(lid_state(true, false, false), &docked, false, t0),
            vec![PowerEffect::SetLidInhibit(true)]
        );

        // Close lid while docked with two externals.
        assert_eq!(
            engine.on_upower_update(lid_state(true, true, false), &docked, false, t0),
            vec![PowerEffect::SetOutputEnabled { output: "eDP-1".to_string(), enabled: false }]
        );

        // Unplugging one external still leaves HDMI-A-1 active: no undocked action yet.
        let one_ext = vec![edp(false), external("HDMI-A-1", true)];
        assert_eq!(
            engine.on_outputs_changed(lid_state(true, true, false), &one_ext, false, t0),
            Vec::new()
        );

        // Unplugging the last external triggers the undocked suspend-with-lock policy.
        let no_ext = vec![edp(false)];
        assert_eq!(
            engine.on_outputs_changed(lid_state(true, true, false), &no_ext, false, t0),
            vec![PowerEffect::SpawnLockScreen]
        );
        assert_eq!(engine.next_deadline(), Some(t0 + LOCK_WAIT_TIMEOUT));

        // Re-opening lid cancels pending suspend and does not duplicate eDP enable since
        // unplug already cleared tracked docked disables.
        assert_eq!(
            engine.on_upower_update(lid_state(true, false, false), &no_ext, false, t0),
            Vec::new()
        );
        assert_eq!(engine.next_deadline(), None);
    }

    #[test]
    fn startup_recovery_reenables_disabled_edp_when_lid_open() {
        let now = Instant::now();
        let mut engine = PowerPolicyEngine::new(PowerConfig::default());
        let open = lid_state(true, false, false);

        // UPower arrives before IPC connects: acquires inhibitor, defers startup reconciliation.
        assert_eq!(
            engine.on_upower_update(open, &[], false, now),
            vec![PowerEffect::SetLidInhibit(true)]
        );

        // Initial IPC output list arrives with eDP-1 left disabled from a prior docked crash.
        let disabled_edp = vec![edp(false)];
        assert_eq!(
            engine.on_outputs_changed(open, &disabled_edp, false, now),
            vec![PowerEffect::SetOutputEnabled { output: "eDP-1".to_string(), enabled: true }]
        );

        // Startup recovery is one-shot.
        assert_eq!(engine.on_outputs_changed(open, &disabled_edp, false, now), Vec::new());
    }

    #[test]
    fn lock_before_suspend_waits_for_session_lock_and_falls_back_on_timeout() {
        let t0 = Instant::now();
        let outputs = vec![edp(true)];
        let mut engine = PowerPolicyEngine::new(PowerConfig::default());

        assert_eq!(
            engine.on_upower_update(lid_state(true, false, false), &outputs, false, t0),
            vec![PowerEffect::SetLidInhibit(true)]
        );

        // Case 1: SessionLock { locked: true } arrives before timeout -> immediate suspend.
        assert_eq!(
            engine.on_upower_update(lid_state(true, true, false), &outputs, false, t0),
            vec![PowerEffect::SpawnLockScreen]
        );
        assert_eq!(engine.next_deadline(), Some(t0 + LOCK_WAIT_TIMEOUT));
        assert_eq!(engine.tick(t0 + Duration::from_millis(1000)), Vec::new());
        assert_eq!(
            engine.on_session_lock_changed(true),
            vec![PowerEffect::RunPowerAction(PowerAction::Suspend)]
        );
        assert_eq!(engine.next_deadline(), None);
        assert_eq!(engine.tick(t0 + LOCK_WAIT_TIMEOUT), Vec::new());

        // Re-open lid, unlock, then test Case 2: timeout fallback fires suspend.
        assert_eq!(
            engine.on_upower_update(lid_state(true, false, false), &outputs, false, t0),
            Vec::new()
        );
        let t1 = t0 + Duration::from_secs(10);
        assert_eq!(
            engine.on_upower_update(lid_state(true, true, true), &outputs, false, t1),
            vec![PowerEffect::SpawnLockScreen]
        );
        assert_eq!(engine.next_deadline(), Some(t1 + LOCK_WAIT_TIMEOUT));
        assert_eq!(
            engine.tick(t1 + LOCK_WAIT_TIMEOUT),
            vec![PowerEffect::RunPowerAction(PowerAction::Suspend)]
        );
        assert_eq!(engine.next_deadline(), None);

        // Case 3: already locked -> suspends immediately without SpawnLockScreen.
        assert_eq!(
            engine.on_upower_update(lid_state(true, false, false), &outputs, true, t1),
            Vec::new()
        );
        assert_eq!(
            engine.on_upower_update(lid_state(true, true, false), &outputs, true, t1),
            vec![PowerEffect::RunPowerAction(PowerAction::Suspend)]
        );
        assert_eq!(engine.next_deadline(), None);
    }

    #[test]
    fn lid_reopen_cancels_pending_lock_before_suspend() {
        let t0 = Instant::now();
        let outputs = vec![edp(true)];
        let mut engine = PowerPolicyEngine::new(PowerConfig::default());

        assert_eq!(
            engine.on_upower_update(lid_state(true, false, false), &outputs, false, t0),
            vec![PowerEffect::SetLidInhibit(true)]
        );
        assert_eq!(
            engine.on_upower_update(lid_state(true, true, false), &outputs, false, t0),
            vec![PowerEffect::SpawnLockScreen]
        );
        assert_eq!(engine.next_deadline(), Some(t0 + LOCK_WAIT_TIMEOUT));

        // Re-opening lid cancels pending suspend.
        assert_eq!(
            engine.on_upower_update(lid_state(true, false, false), &outputs, false, t0),
            Vec::new()
        );
        assert_eq!(engine.next_deadline(), None);

        // Neither late lock confirmation nor deadline expiration runs suspend.
        assert_eq!(engine.on_session_lock_changed(true), Vec::new());
        assert_eq!(engine.tick(t0 + LOCK_WAIT_TIMEOUT), Vec::new());
    }

    #[test]
    fn power_off_outputs_restores_dpms_on_lid_open() {
        let now = Instant::now();
        let outputs = vec![edp(true)];
        let config = PowerConfig {
            lid_close_ac: LidCloseAction::PowerOffOutputs,
            ..PowerConfig::default()
        };
        let mut engine = PowerPolicyEngine::new(config);

        assert_eq!(
            engine.on_upower_update(lid_state(true, false, false), &outputs, false, now),
            vec![PowerEffect::SetLidInhibit(true)]
        );
        assert_eq!(
            engine.on_upower_update(lid_state(true, true, false), &outputs, false, now),
            vec![PowerEffect::SetOutputPower { output: None, on: false }]
        );
        assert_eq!(
            engine.on_upower_update(lid_state(true, false, false), &outputs, false, now),
            vec![PowerEffect::SetOutputPower { output: None, on: true }]
        );

        // Opening again after an Ignore close does not re-emit SetOutputPower(on: true).
        let ignore_ac = PowerConfig { lid_close_ac: LidCloseAction::Ignore, ..config };
        assert_eq!(engine.set_config(ignore_ac, lid_state(true, false, false)), Vec::new());
        assert_eq!(
            engine.on_upower_update(lid_state(true, true, false), &outputs, false, now),
            Vec::new()
        );
        assert_eq!(
            engine.on_upower_update(lid_state(true, false, false), &outputs, false, now),
            Vec::new()
        );
    }

    #[test]
    fn virtual_outputs_do_not_count_as_docked_external() {
        let now = Instant::now();
        let outputs = vec![edp(true), virtual_out(), external("DP-1", false)];
        assert!(!has_enabled_external(&outputs));

        let config = PowerConfig {
            lid_close_ac: LidCloseAction::Lock,
            ignore_lid_when_docked: true,
            ..PowerConfig::default()
        };
        let mut engine = PowerPolicyEngine::new(config);

        assert_eq!(
            engine.on_upower_update(lid_state(true, false, false), &outputs, false, now),
            vec![PowerEffect::SetLidInhibit(true)]
        );

        // Virtual and disabled external outputs do not count as docked, so lid-close runs Lock.
        assert_eq!(
            engine.on_upower_update(lid_state(true, true, false), &outputs, false, now),
            vec![PowerEffect::SpawnLockScreen]
        );
    }
}
