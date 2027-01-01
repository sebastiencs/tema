use std::time::{Duration, Instant};

use crate::{
    battery::{BatteryState, BatteryStatus},
    config::{CriticalBatteryAction, LidCloseAction, PowerConfig},
    system::{PowerAction, PowerCapabilities, UpowerRootState},
};

/// Maximum time to wait for `SessionLock { locked: true }` before proceeding with suspend.
pub const LOCK_WAIT_TIMEOUT: Duration = Duration::from_millis(2500);

/// Hysteresis margin (in percentage points) above a battery threshold before it can re-arm.
pub const BATTERY_HYSTERESIS_PCT: f64 = 3.0;

/// Duration (in seconds) of the cancellable countdown before executing critical battery action.
pub const CRITICAL_COUNTDOWN_SECS: u64 = 30;

/// Battery alert notification kinds emitted by [`PowerPolicyEngine`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatteryAlertKind {
    Low { percent: u8 },
    Critical { percent: u8 },
    CriticalCountdown { percent: u8, seconds_remaining: u8, action: PowerAction },
    CriticalBlocked { action: PowerAction },
}

/// Pure side-effect emitted by [`PowerPolicyEngine`] for the daemon main loop to execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PowerEffect {
    SetLidInhibit(bool),
    SetOutputEnabled { output: String, enabled: bool },
    SetOutputPower { output: Option<String>, on: bool },
    SpawnLockScreen,
    RunPowerAction(PowerAction),
    RunPowerActionWithFlags { action: PowerAction, skip_inhibitors: bool },
    ShowBatteryAlert(BatteryAlertKind),
    DismissBatteryAlert,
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

/// Resolve `requested` sleep action against `caps`, falling back to `Suspend` if unsupported.
pub fn resolve_power_action(requested: PowerAction, caps: PowerCapabilities) -> PowerAction {
    match requested {
        PowerAction::Hibernate if !caps.can_hibernate => PowerAction::Suspend,
        PowerAction::HybridSleep if !caps.can_hybrid_sleep => PowerAction::Suspend,
        other => other,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingOrigin {
    Lid,
    CriticalBattery,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingPowerAction {
    action: PowerAction,
    deadline: Instant,
    skip_inhibitors: bool,
    origin: PendingOrigin,
}

/// Pure-logic state machine governing lid-close policies, `logind` lid inhibition,
/// docked internal panel lifecycle, lock-before-suspend readiness waits, and hysteresis
/// low/critical battery policies.
pub struct PowerPolicyEngine {
    config: PowerConfig,
    capabilities: PowerCapabilities,
    session_locked: bool,
    inhibit_active: bool,
    prev_lid_closed: Option<bool>,
    prev_has_external: bool,
    disabled_internal_outputs: Vec<String>,
    outputs_powered_off_by_lid: bool,
    pending_action: Option<PendingPowerAction>,
    low_fired: bool,
    critical_fired: bool,
    action_fired: bool,
    countdown_cancelled: bool,
    battery_alert_active: bool,
    critical_countdown: Option<(Instant, u8, PowerAction, u8)>,
}

impl PowerPolicyEngine {
    /// Create a new [`PowerPolicyEngine`] initialized with `config`.
    pub fn new(config: PowerConfig) -> Self {
        Self {
            config,
            capabilities: PowerCapabilities::default(),
            session_locked: false,
            inhibit_active: false,
            prev_lid_closed: None,
            prev_has_external: false,
            disabled_internal_outputs: Vec::new(),
            outputs_powered_off_by_lid: false,
            pending_action: None,
            low_fired: false,
            critical_fired: false,
            action_fired: false,
            countdown_cancelled: false,
            battery_alert_active: false,
            critical_countdown: None,
        }
    }

    /// Update probed `logind` sleep capabilities (`CanSuspend`/`CanHibernate`/`CanHybridSleep`).
    pub fn set_capabilities(&mut self, caps: PowerCapabilities) {
        self.capabilities = caps;
    }

    /// Update configuration (e.g. after config reload) and reconcile the `logind` lid inhibitor
    /// and any active critical-battery countdown or pending critical action.
    pub fn set_config(&mut self, config: PowerConfig, upower: UpowerRootState) -> Vec<PowerEffect> {
        self.config = config;
        let mut effects = Vec::new();
        self.sync_inhibit(&mut effects, upower);
        match self.resolve_critical_action() {
            None => {
                self.critical_countdown = None;
                if self
                    .pending_action
                    .is_some_and(|p| p.origin == PendingOrigin::CriticalBattery)
                {
                    self.pending_action = None;
                }
                if self.battery_alert_active {
                    self.battery_alert_active = false;
                    effects.push(PowerEffect::DismissBatteryAlert);
                }
            }
            Some(new_action) => {
                if let Some(ref mut cd) = self.critical_countdown {
                    if cd.2 != new_action {
                        cd.2 = new_action;
                        effects.push(PowerEffect::ShowBatteryAlert(
                            BatteryAlertKind::CriticalCountdown {
                                percent: cd.3,
                                seconds_remaining: cd.1,
                                action: new_action,
                            },
                        ));
                    }
                }
                if let Some(ref mut p) = self.pending_action {
                    if p.origin == PendingOrigin::CriticalBattery {
                        p.action = new_action;
                    }
                }
            }
        }
        effects
    }

    fn resolve_critical_action(&self) -> Option<PowerAction> {
        let requested = match self.config.critical_battery_action {
            CriticalBatteryAction::Ignore => return None,
            CriticalBatteryAction::Suspend => PowerAction::Suspend,
            CriticalBatteryAction::Hibernate => PowerAction::Hibernate,
            CriticalBatteryAction::HybridSleep => PowerAction::HybridSleep,
            CriticalBatteryAction::PowerOff => PowerAction::PowerOff,
        };
        Some(resolve_power_action(requested, self.capabilities))
    }

    /// Process updated UPower root state (`LidIsPresent`, `LidIsClosed`, `OnBattery`).
    pub fn on_upower_update(
        &mut self,
        upower: UpowerRootState,
        outputs: &[tema_ipc::Output],
        session_locked: bool,
        now: Instant,
    ) -> Vec<PowerEffect> {
        self.session_locked = session_locked;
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
        self.session_locked = session_locked;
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

    /// Process updated UPower `DisplayDevice` battery state with hysteresis threshold tracking.
    pub fn on_battery_update(
        &mut self,
        battery: &BatteryState,
        session_locked: bool,
        now: Instant,
    ) -> Vec<PowerEffect> {
        self.session_locked = session_locked;
        let mut effects = Vec::new();

        if !battery.is_present
            || matches!(
                battery.status,
                BatteryStatus::Charging | BatteryStatus::Full | BatteryStatus::PendingCharge
            )
        {
            self.low_fired = false;
            self.critical_fired = false;
            self.action_fired = false;
            self.countdown_cancelled = false;
            self.critical_countdown = None;
            if self
                .pending_action
                .is_some_and(|p| p.origin == PendingOrigin::CriticalBattery)
            {
                self.pending_action = None;
            }
            if self.battery_alert_active {
                self.battery_alert_active = false;
                effects.push(PowerEffect::DismissBatteryAlert);
            }
            return effects;
        }

        if !matches!(
            battery.status,
            BatteryStatus::Discharging | BatteryStatus::PendingDischarge | BatteryStatus::Empty
        ) || !battery.percentage.is_finite()
        {
            return effects;
        }

        let pct = battery.percentage;
        let low_thresh = f64::from(self.config.low_battery_percent);
        let crit_thresh = f64::from(self.config.critical_battery_percent);
        let action_thresh = f64::from(self.config.critical_action_percent);

        if pct >= low_thresh + BATTERY_HYSTERESIS_PCT {
            self.low_fired = false;
        }
        if pct >= crit_thresh + BATTERY_HYSTERESIS_PCT {
            self.critical_fired = false;
        }
        if pct >= action_thresh + BATTERY_HYSTERESIS_PCT {
            self.action_fired = false;
            self.countdown_cancelled = false;
            if self.critical_countdown.take().is_some() {
                self.battery_alert_active = false;
                effects.push(PowerEffect::DismissBatteryAlert);
            }
        }

        let percent_u8 = pct.round().clamp(0.0, 100.0) as u8;
        if pct <= action_thresh && !self.action_fired && !self.countdown_cancelled {
            if let Some(action) = self.resolve_critical_action() {
                self.low_fired = true;
                self.critical_fired = true;
                self.action_fired = true;
                self.battery_alert_active = true;
                let deadline = now + Duration::from_secs(CRITICAL_COUNTDOWN_SECS);
                let secs = CRITICAL_COUNTDOWN_SECS as u8;
                self.critical_countdown = Some((deadline, secs, action, percent_u8));
                effects.push(PowerEffect::ShowBatteryAlert(BatteryAlertKind::CriticalCountdown {
                    percent: percent_u8,
                    seconds_remaining: secs,
                    action,
                }));
                return effects;
            }
        }

        if pct <= crit_thresh && !self.critical_fired {
            self.low_fired = true;
            self.critical_fired = true;
            self.battery_alert_active = true;
            effects.push(PowerEffect::ShowBatteryAlert(BatteryAlertKind::Critical {
                percent: percent_u8,
            }));
        } else if pct <= low_thresh && !self.low_fired {
            self.low_fired = true;
            self.battery_alert_active = true;
            effects
                .push(PowerEffect::ShowBatteryAlert(BatteryAlertKind::Low { percent: percent_u8 }));
        }

        effects
    }

    /// Cancel an active critical-battery countdown (e.g. from the toast's `"Cancel"` button).
    pub fn cancel_critical_countdown(&mut self) -> Vec<PowerEffect> {
        let mut effects = Vec::new();
        if self.critical_countdown.take().is_some() {
            self.countdown_cancelled = true;
            self.battery_alert_active = false;
            effects.push(PowerEffect::DismissBatteryAlert);
        }
        effects
    }

    /// Surface a persistent warning if the critical-battery power action failed/was inhibited.
    pub fn on_power_action_error(&mut self, action: PowerAction) -> Vec<PowerEffect> {
        if self.action_fired {
            self.battery_alert_active = true;
            vec![PowerEffect::ShowBatteryAlert(BatteryAlertKind::CriticalBlocked { action })]
        } else {
            Vec::new()
        }
    }

    /// Notify the engine that the compositor session lock state changed.
    pub fn on_session_lock_changed(&mut self, session_locked: bool) -> Vec<PowerEffect> {
        self.session_locked = session_locked;
        let mut effects = Vec::new();
        if session_locked {
            if let Some(pending) = self.pending_action.take() {
                effects.push(Self::emit_pending_action(pending));
            }
        }
        effects
    }

    /// Advance timers; executes pending lock-readiness actions and ticks the critical countdown.
    pub fn tick(&mut self, now: Instant) -> Vec<PowerEffect> {
        let mut effects = Vec::new();
        if let Some(pending) = self.pending_action {
            if now >= pending.deadline {
                self.pending_action = None;
                effects.push(Self::emit_pending_action(pending));
            }
        }

        if let Some((deadline, last_emitted, action, pct)) = self.critical_countdown {
            if now >= deadline {
                self.critical_countdown = None;
                self.battery_alert_active = false;
                effects.push(PowerEffect::DismissBatteryAlert);
                self.schedule_power_action(
                    &mut effects,
                    action,
                    self.session_locked,
                    now,
                    true,
                    PendingOrigin::CriticalBattery,
                );
            } else {
                let remaining_secs =
                    ((deadline.saturating_duration_since(now).as_millis() + 999) / 1000)
                        .clamp(1, CRITICAL_COUNTDOWN_SECS as u128) as u8;
                if remaining_secs < last_emitted {
                    self.critical_countdown = Some((deadline, remaining_secs, action, pct));
                    effects.push(PowerEffect::ShowBatteryAlert(
                        BatteryAlertKind::CriticalCountdown {
                            percent: pct,
                            seconds_remaining: remaining_secs,
                            action,
                        },
                    ));
                }
            }
        }

        effects
    }

    /// Next timer deadline needed by the engine (for `poll()` timeout calculation).
    pub fn next_deadline(&self) -> Option<Instant> {
        let pending_dl = self.pending_action.map(|p| p.deadline);
        let countdown_dl = self.critical_countdown.map(|(deadline, last_emitted, ..)| {
            deadline
                .checked_sub(Duration::from_secs(u64::from(last_emitted.saturating_sub(1))))
                .unwrap_or(deadline)
        });
        match (pending_dl, countdown_dl) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn emit_pending_action(pending: PendingPowerAction) -> PowerEffect {
        if pending.skip_inhibitors {
            PowerEffect::RunPowerActionWithFlags { action: pending.action, skip_inhibitors: true }
        } else {
            PowerEffect::RunPowerAction(pending.action)
        }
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
        if self
            .pending_action
            .is_some_and(|p| p.origin == PendingOrigin::Lid)
        {
            self.pending_action = None;
        }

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
                let requested = match action {
                    LidCloseAction::Hibernate => PowerAction::Hibernate,
                    LidCloseAction::HybridSleep => PowerAction::HybridSleep,
                    _ => PowerAction::Suspend,
                };
                let resolved = resolve_power_action(requested, self.capabilities);
                self.schedule_power_action(
                    effects,
                    resolved,
                    session_locked,
                    now,
                    false,
                    PendingOrigin::Lid,
                );
            }
        }
    }

    fn schedule_power_action(
        &mut self,
        effects: &mut Vec<PowerEffect>,
        action: PowerAction,
        session_locked: bool,
        now: Instant,
        skip_inhibitors: bool,
        origin: PendingOrigin,
    ) {
        let should_lock = self.config.lock_before_suspend
            && !session_locked
            && matches!(
                action,
                PowerAction::Suspend | PowerAction::Hibernate | PowerAction::HybridSleep
            );
        if should_lock {
            effects.push(PowerEffect::SpawnLockScreen);
            self.pending_action = Some(PendingPowerAction {
                action,
                deadline: now + LOCK_WAIT_TIMEOUT,
                skip_inhibitors,
                origin,
            });
        } else {
            effects.push(Self::emit_pending_action(PendingPowerAction {
                action,
                deadline: now,
                skip_inhibitors,
                origin,
            }));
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

    fn battery(present: bool, status: BatteryStatus, percentage: f64) -> BatteryState {
        BatteryState {
            is_present: present,
            percentage,
            status,
            time_to_empty_secs: 0,
            time_to_full_secs: 0,
            energy_rate_watts: None,
        }
    }

    #[test]
    fn battery_thresholds_fire_once_and_reset_with_hysteresis_and_charging() {
        let t0 = Instant::now();
        let mut engine = PowerPolicyEngine::new(PowerConfig::default());

        // Not present or Charging/Full never fires thresholds.
        assert_eq!(
            engine.on_battery_update(&battery(false, BatteryStatus::Discharging, 5.0), false, t0),
            Vec::new()
        );
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Charging, 15.0), false, t0),
            Vec::new()
        );
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Full, 100.0), false, t0),
            Vec::new()
        );

        // Discharging crosses low (20%) once; does not repeat at 19%.
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Discharging, 20.0), false, t0),
            vec![PowerEffect::ShowBatteryAlert(BatteryAlertKind::Low { percent: 20 })]
        );
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Discharging, 19.0), false, t0),
            Vec::new()
        );

        // Unknown status must NOT reset latches or dismiss active alerts.
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Unknown, 0.0), false, t0),
            Vec::new()
        );
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Discharging, 19.0), false, t0),
            Vec::new()
        );

        // Hysteresis: rising to 22.9% (< 20 + 3) keeps latch armed; rising to 23.0% resets it.
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Discharging, 22.9), false, t0),
            Vec::new()
        );
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Discharging, 20.0), false, t0),
            Vec::new()
        );
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Discharging, 23.0), false, t0),
            Vec::new()
        );
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Discharging, 20.0), false, t0),
            vec![PowerEffect::ShowBatteryAlert(BatteryAlertKind::Low { percent: 20 })]
        );

        // Crossing critical (10%) fires Critical once; hysteresis resets at 13.0%.
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Discharging, 10.0), false, t0),
            vec![PowerEffect::ShowBatteryAlert(BatteryAlertKind::Critical { percent: 10 })]
        );
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Discharging, 12.9), false, t0),
            Vec::new()
        );
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Discharging, 9.0), false, t0),
            Vec::new()
        );
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Discharging, 13.0), false, t0),
            Vec::new()
        );
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Discharging, 10.0), false, t0),
            vec![PowerEffect::ShowBatteryAlert(BatteryAlertKind::Critical { percent: 10 })]
        );

        // Charging resets latches and dismisses active battery alert once.
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Charging, 10.0), false, t0),
            vec![PowerEffect::DismissBatteryAlert]
        );
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Charging, 11.0), false, t0),
            Vec::new()
        );

        // After charging, jumping straight to <= 10% fires only Critical (suppresses Low).
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Discharging, 8.0), false, t0),
            vec![PowerEffect::ShowBatteryAlert(BatteryAlertKind::Critical { percent: 8 })]
        );
    }

    #[test]
    fn critical_battery_countdown_ticks_cancels_and_executes_with_skip_inhibitors() {
        let t0 = Instant::now();
        let outputs = vec![edp(true)];
        let mut engine = PowerPolicyEngine::new(PowerConfig::default());

        // Reaching action threshold (5%) starts 30s countdown.
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Discharging, 5.0), false, t0),
            vec![PowerEffect::ShowBatteryAlert(BatteryAlertKind::CriticalCountdown {
                percent: 5,
                seconds_remaining: 30,
                action: PowerAction::Suspend,
            })]
        );
        assert_eq!(engine.next_deadline(), Some(t0 + Duration::from_secs(1)));

        // Ticking at +1s decrements to 29s; ticking again in the same second emits nothing.
        assert_eq!(
            engine.tick(t0 + Duration::from_secs(1)),
            vec![PowerEffect::ShowBatteryAlert(BatteryAlertKind::CriticalCountdown {
                percent: 5,
                seconds_remaining: 29,
                action: PowerAction::Suspend,
            })]
        );
        assert_eq!(engine.next_deadline(), Some(t0 + Duration::from_secs(2)));
        assert_eq!(engine.tick(t0 + Duration::from_millis(1200)), Vec::new());

        // Cancelling dismisses the alert and suppresses re-trigger on further discharge updates.
        assert_eq!(engine.cancel_critical_countdown(), vec![PowerEffect::DismissBatteryAlert]);
        assert_eq!(engine.next_deadline(), None);
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Discharging, 4.0), false, t0),
            Vec::new()
        );

        // Rising >= action + 3% (8.0%) resets action/cancelled latches and re-arms countdown.
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Discharging, 8.0), false, t0),
            Vec::new()
        );
        let t1 = t0 + Duration::from_secs(5);
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Discharging, 5.0), false, t1),
            vec![PowerEffect::ShowBatteryAlert(BatteryAlertKind::CriticalCountdown {
                percent: 5,
                seconds_remaining: 30,
                action: PowerAction::Suspend,
            })]
        );

        // Countdown expiry dismisses toast, locks screen first, and survives lid-open!
        assert_eq!(
            engine.tick(t1 + Duration::from_secs(CRITICAL_COUNTDOWN_SECS)),
            vec![PowerEffect::DismissBatteryAlert, PowerEffect::SpawnLockScreen]
        );
        assert_eq!(
            engine.next_deadline(),
            Some(t1 + Duration::from_secs(CRITICAL_COUNTDOWN_SECS) + LOCK_WAIT_TIMEOUT)
        );
        // Sync lid closed then open: must NOT cancel PendingOrigin::CriticalBattery.
        assert_eq!(
            engine.on_upower_update(lid_state(true, true, true), &outputs, false, t1),
            vec![PowerEffect::SetLidInhibit(true)]
        );
        assert_eq!(
            engine.on_upower_update(lid_state(true, false, true), &outputs, false, t1),
            Vec::new()
        );
        assert_eq!(
            engine.on_session_lock_changed(true),
            vec![PowerEffect::RunPowerActionWithFlags {
                action: PowerAction::Suspend,
                skip_inhibitors: true,
            }]
        );
        assert_eq!(engine.next_deadline(), None);

        // Power action error emits CriticalBlocked and re-arms battery_alert_active so charging dismisses it.
        assert_eq!(
            engine.on_power_action_error(PowerAction::Suspend),
            vec![PowerEffect::ShowBatteryAlert(BatteryAlertKind::CriticalBlocked {
                action: PowerAction::Suspend,
            })]
        );
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Charging, 5.0), true, t1),
            vec![PowerEffect::DismissBatteryAlert]
        );

        // CriticalBatteryAction::PowerOff executes directly with skip_inhibitors without spawning lock screen.
        let poweroff_cfg = PowerConfig {
            critical_battery_action: CriticalBatteryAction::PowerOff,
            lock_before_suspend: true,
            ..PowerConfig::default()
        };
        let mut po_engine = PowerPolicyEngine::new(poweroff_cfg);
        let t2 = t0 + Duration::from_secs(100);
        assert_eq!(
            po_engine.on_battery_update(&battery(true, BatteryStatus::Discharging, 4.0), false, t2),
            vec![PowerEffect::ShowBatteryAlert(BatteryAlertKind::CriticalCountdown {
                percent: 4,
                seconds_remaining: 30,
                action: PowerAction::PowerOff,
            })]
        );
        assert_eq!(
            po_engine.tick(t2 + Duration::from_secs(CRITICAL_COUNTDOWN_SECS)),
            vec![
                PowerEffect::DismissBatteryAlert,
                PowerEffect::RunPowerActionWithFlags {
                    action: PowerAction::PowerOff,
                    skip_inhibitors: true,
                },
            ]
        );
    }

    #[test]
    fn hibernate_falls_back_to_suspend_when_unsupported() {
        let t0 = Instant::now();
        let outputs = vec![edp(true)];
        let cfg = PowerConfig {
            lid_close_battery: LidCloseAction::Hibernate,
            lock_before_suspend: false,
            critical_battery_action: CriticalBatteryAction::HybridSleep,
            ..PowerConfig::default()
        };
        let mut engine = PowerPolicyEngine::new(cfg);

        // Without capabilities, lid Hibernate and battery HybridSleep fall back to Suspend.
        assert_eq!(
            engine.on_upower_update(lid_state(true, false, true), &outputs, false, t0),
            vec![PowerEffect::SetLidInhibit(true)]
        );
        assert_eq!(
            engine.on_upower_update(lid_state(true, true, true), &outputs, false, t0),
            vec![PowerEffect::RunPowerAction(PowerAction::Suspend)]
        );
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Discharging, 5.0), false, t0),
            vec![PowerEffect::ShowBatteryAlert(BatteryAlertKind::CriticalCountdown {
                percent: 5,
                seconds_remaining: 30,
                action: PowerAction::Suspend,
            })]
        );
        assert_eq!(
            engine.tick(t0 + Duration::from_secs(CRITICAL_COUNTDOWN_SECS)),
            vec![
                PowerEffect::DismissBatteryAlert,
                PowerEffect::RunPowerActionWithFlags {
                    action: PowerAction::Suspend,
                    skip_inhibitors: true,
                },
            ]
        );

        // Reset via charging, then enable capabilities: Hibernate & HybridSleep dispatch directly.
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Charging, 50.0), false, t0),
            Vec::new()
        );
        engine.set_capabilities(PowerCapabilities {
            can_suspend: true,
            can_hibernate: true,
            can_hybrid_sleep: true,
        });
        assert_eq!(
            engine.on_upower_update(lid_state(true, false, true), &outputs, false, t0),
            Vec::new()
        );
        assert_eq!(
            engine.on_upower_update(lid_state(true, true, true), &outputs, false, t0),
            vec![PowerEffect::RunPowerAction(PowerAction::Hibernate)]
        );
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Discharging, 5.0), false, t0),
            vec![PowerEffect::ShowBatteryAlert(BatteryAlertKind::CriticalCountdown {
                percent: 5,
                seconds_remaining: 30,
                action: PowerAction::HybridSleep,
            })]
        );
        assert_eq!(
            engine.tick(t0 + Duration::from_secs(CRITICAL_COUNTDOWN_SECS)),
            vec![
                PowerEffect::DismissBatteryAlert,
                PowerEffect::RunPowerActionWithFlags {
                    action: PowerAction::HybridSleep,
                    skip_inhibitors: true,
                },
            ]
        );
    }

    #[test]
    fn pending_charge_cancels_critical_countdown_and_empty_triggers_action() {
        let t0 = Instant::now();
        let mut engine = PowerPolicyEngine::new(PowerConfig::default());

        // Reaching action threshold while discharging starts countdown.
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Discharging, 5.0), false, t0),
            vec![PowerEffect::ShowBatteryAlert(BatteryAlertKind::CriticalCountdown {
                percent: 5,
                seconds_remaining: 30,
                action: PowerAction::Suspend,
            })]
        );
        assert!(engine.next_deadline().is_some());

        // Plugging in AC with charge threshold (PendingCharge) cancels countdown and clears latches.
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::PendingCharge, 5.0), false, t0),
            vec![PowerEffect::DismissBatteryAlert]
        );
        assert_eq!(engine.next_deadline(), None);
        assert_eq!(engine.tick(t0 + Duration::from_secs(CRITICAL_COUNTDOWN_SECS)), Vec::new());

        // PendingDischarge also evaluates low/critical thresholds normally.
        assert_eq!(
            engine.on_battery_update(
                &battery(true, BatteryStatus::PendingDischarge, 15.0),
                false,
                t0,
            ),
            vec![PowerEffect::ShowBatteryAlert(BatteryAlertKind::Low { percent: 15 })]
        );

        // Reset via PendingCharge, then UPower Empty triggers critical countdown immediately.
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::PendingCharge, 15.0), false, t0),
            vec![PowerEffect::DismissBatteryAlert]
        );
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Empty, 2.0), false, t0),
            vec![PowerEffect::ShowBatteryAlert(BatteryAlertKind::CriticalCountdown {
                percent: 2,
                seconds_remaining: 30,
                action: PowerAction::Suspend,
            })]
        );
    }

    #[test]
    fn set_config_ignore_cancels_active_critical_countdown() {
        let t0 = Instant::now();
        let upower = UpowerRootState::default();
        let mut engine = PowerPolicyEngine::new(PowerConfig::default());
        engine.set_capabilities(PowerCapabilities {
            can_suspend: true,
            can_hibernate: true,
            can_hybrid_sleep: true,
        });

        // Start a critical countdown for Suspend.
        assert_eq!(
            engine.on_battery_update(&battery(true, BatteryStatus::Discharging, 5.0), false, t0),
            vec![PowerEffect::ShowBatteryAlert(BatteryAlertKind::CriticalCountdown {
                percent: 5,
                seconds_remaining: 30,
                action: PowerAction::Suspend,
            })]
        );

        // Changing critical_battery_action to PowerOff updates the active countdown toast in place.
        let poweroff_cfg = PowerConfig {
            critical_battery_action: CriticalBatteryAction::PowerOff,
            ..PowerConfig::default()
        };
        assert_eq!(
            engine.set_config(poweroff_cfg, upower),
            vec![PowerEffect::ShowBatteryAlert(BatteryAlertKind::CriticalCountdown {
                percent: 5,
                seconds_remaining: 30,
                action: PowerAction::PowerOff,
            })]
        );

        // Changing critical_battery_action to Ignore cancels the active countdown and dismisses alert.
        let ignore_cfg = PowerConfig {
            critical_battery_action: CriticalBatteryAction::Ignore,
            ..PowerConfig::default()
        };
        assert_eq!(engine.set_config(ignore_cfg, upower), vec![PowerEffect::DismissBatteryAlert]);
        assert_eq!(engine.next_deadline(), None);
        assert_eq!(engine.tick(t0 + Duration::from_secs(CRITICAL_COUNTDOWN_SECS)), Vec::new());

        // Pending critical action waiting for session lock is also updated/cancelled by set_config.
        let mut pending_engine = PowerPolicyEngine::new(PowerConfig::default());
        pending_engine.set_capabilities(PowerCapabilities {
            can_suspend: true,
            can_hibernate: true,
            can_hybrid_sleep: true,
        });
        assert_eq!(
            pending_engine.on_battery_update(
                &battery(true, BatteryStatus::Discharging, 5.0),
                false,
                t0,
            ),
            vec![PowerEffect::ShowBatteryAlert(BatteryAlertKind::CriticalCountdown {
                percent: 5,
                seconds_remaining: 30,
                action: PowerAction::Suspend,
            })]
        );
        assert_eq!(
            pending_engine.tick(t0 + Duration::from_secs(CRITICAL_COUNTDOWN_SECS)),
            vec![PowerEffect::DismissBatteryAlert, PowerEffect::SpawnLockScreen]
        );
        // Switching to Hibernate updates pending_action; switching to Ignore clears it.
        let hibernate_cfg = PowerConfig {
            critical_battery_action: CriticalBatteryAction::Hibernate,
            ..PowerConfig::default()
        };
        assert_eq!(pending_engine.set_config(hibernate_cfg, upower), Vec::new());
        assert_eq!(pending_engine.set_config(ignore_cfg, upower), Vec::new());
        assert_eq!(pending_engine.next_deadline(), None);
        assert_eq!(pending_engine.on_session_lock_changed(true), Vec::new());
    }
}
