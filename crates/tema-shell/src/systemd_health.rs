use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SystemdScope {
    System,
    User,
}

impl SystemdScope {
    pub fn label(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SystemdManagerState {
    #[default]
    Unknown,
    Initializing,
    Starting,
    Running,
    Degraded,
    Maintenance,
    Stopping,
    Offline,
}

impl SystemdManagerState {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "initializing" => Self::Initializing,
            "starting" => Self::Starting,
            "running" => Self::Running,
            "degraded" => Self::Degraded,
            "maintenance" => Self::Maintenance,
            "stopping" => Self::Stopping,
            "offline" => Self::Offline,
            _ => Self::Unknown,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Initializing => "initializing",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Degraded => "degraded",
            Self::Maintenance => "maintenance",
            Self::Stopping => "stopping",
            Self::Offline => "offline",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SystemdSeverity {
    Healthy,
    Starting,
    Degraded,
    Critical,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailedSystemdUnit {
    pub scope: SystemdScope,
    pub name: String,
    pub description: String,
    pub sub_state: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SystemdHealthState {
    pub system_initialized: bool,
    pub user_initialized: bool,
    pub system_state: SystemdManagerState,
    pub user_state: SystemdManagerState,
    pub failed_units: Vec<FailedSystemdUnit>,
}

impl SystemdHealthState {
    pub fn failed_count(&self) -> usize {
        self.failed_units.len()
    }

    pub fn failed_count_for(&self, scope: SystemdScope) -> usize {
        self.failed_units
            .iter()
            .filter(|u| u.scope == scope)
            .count()
    }

    pub fn severity(&self) -> SystemdSeverity {
        if matches!(
            self.system_state,
            SystemdManagerState::Maintenance | SystemdManagerState::Stopping
        ) || matches!(
            self.user_state,
            SystemdManagerState::Maintenance | SystemdManagerState::Stopping
        ) {
            return SystemdSeverity::Critical;
        }
        if self.system_state == SystemdManagerState::Degraded
            || self.user_state == SystemdManagerState::Degraded
            || !self.failed_units.is_empty()
        {
            return SystemdSeverity::Degraded;
        }
        if matches!(
            self.system_state,
            SystemdManagerState::Starting | SystemdManagerState::Initializing
        ) || matches!(
            self.user_state,
            SystemdManagerState::Starting | SystemdManagerState::Initializing
        ) {
            return SystemdSeverity::Starting;
        }
        SystemdSeverity::Healthy
    }

    pub fn is_unhealthy(&self) -> bool {
        self.severity() != SystemdSeverity::Healthy
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SystemdHealthCommand {
    RestartUnit { scope: SystemdScope, unit: String },
    ResetFailedUnit { scope: SystemdScope, unit: String },
    ResetAllFailed,
    Refresh,
}

/// Tracks failed `(scope, unit_name)` pairs across snapshots to emit one-shot
/// notifications only for newly failed units (suppressing initial startup seed).
#[derive(Debug, Default)]
pub struct SystemdFailureTracker {
    system_seeded: bool,
    user_seeded: bool,
    seen_failed: HashSet<(SystemdScope, String)>,
}

impl SystemdFailureTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Update tracker from `state` and return any units that newly entered `failed`.
    /// For each scope, the first snapshot where `<scope>_initialized` becomes `true`
    /// seeds `seen_failed` for that scope without emitting alerts.
    pub fn update(&mut self, state: &SystemdHealthState) -> Vec<FailedSystemdUnit> {
        let mut newly_failed = Vec::new();
        for scope in [SystemdScope::System, SystemdScope::User] {
            let initialized = match scope {
                SystemdScope::System => state.system_initialized,
                SystemdScope::User => state.user_initialized,
            };
            if !initialized {
                continue;
            }

            let current_names: HashSet<&str> = state
                .failed_units
                .iter()
                .filter(|u| u.scope == scope)
                .map(|u| u.name.as_str())
                .collect();

            let seeded = match scope {
                SystemdScope::System => &mut self.system_seeded,
                SystemdScope::User => &mut self.user_seeded,
            };

            if !*seeded {
                *seeded = true;
                for name in current_names {
                    self.seen_failed.insert((scope, name.to_string()));
                }
                continue;
            }

            self.seen_failed
                .retain(|(s, name)| *s != scope || current_names.contains(name.as_str()));

            for unit in state.failed_units.iter().filter(|u| u.scope == scope) {
                if self.seen_failed.insert((scope, unit.name.clone())) {
                    newly_failed.push(unit.clone());
                }
            }
        }
        newly_failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(scope: SystemdScope, name: &str) -> FailedSystemdUnit {
        FailedSystemdUnit {
            scope,
            name: name.to_string(),
            description: format!("{name} service"),
            sub_state: "failed".to_string(),
        }
    }

    #[test]
    fn manager_state_parses_all_known_and_unknown_values() {
        let cases = [
            ("initializing", SystemdManagerState::Initializing, "initializing"),
            ("Starting", SystemdManagerState::Starting, "starting"),
            ("  RUNNING  ", SystemdManagerState::Running, "running"),
            ("degraded", SystemdManagerState::Degraded, "degraded"),
            ("MAINTENANCE", SystemdManagerState::Maintenance, "maintenance"),
            ("stopping", SystemdManagerState::Stopping, "stopping"),
            ("offline", SystemdManagerState::Offline, "offline"),
            ("", SystemdManagerState::Unknown, "unknown"),
            ("bogus", SystemdManagerState::Unknown, "unknown"),
        ];
        for (raw, expected, expected_label) in cases {
            let parsed = SystemdManagerState::parse(raw);
            assert_eq!(parsed, expected, "raw={raw:?}");
            assert_eq!(parsed.label(), expected_label);
        }
        assert_eq!(SystemdScope::System.label(), "system");
        assert_eq!(SystemdScope::User.label(), "user");
    }

    #[test]
    fn severity_precedence_and_unhealthy_flag() {
        let mut state = SystemdHealthState::default();
        assert_eq!(state.severity(), SystemdSeverity::Healthy);
        assert!(!state.is_unhealthy());

        state.system_state = SystemdManagerState::Running;
        state.user_state = SystemdManagerState::Offline;
        assert_eq!(state.severity(), SystemdSeverity::Healthy);
        assert!(!state.is_unhealthy());

        // Starting / Initializing -> Starting
        state.system_state = SystemdManagerState::Initializing;
        assert_eq!(state.severity(), SystemdSeverity::Starting);
        assert!(state.is_unhealthy());

        state.system_state = SystemdManagerState::Running;
        state.user_state = SystemdManagerState::Starting;
        assert_eq!(state.severity(), SystemdSeverity::Starting);

        // Degraded state or failed_units non-empty -> Degraded (overrides Starting)
        state.system_state = SystemdManagerState::Degraded;
        assert_eq!(state.severity(), SystemdSeverity::Degraded);

        state.system_state = SystemdManagerState::Running;
        state.user_state = SystemdManagerState::Starting;
        state
            .failed_units
            .push(unit(SystemdScope::User, "foo.service"));
        assert_eq!(state.severity(), SystemdSeverity::Degraded);
        assert_eq!(state.failed_count(), 1);
        assert_eq!(state.failed_count_for(SystemdScope::User), 1);
        assert_eq!(state.failed_count_for(SystemdScope::System), 0);

        // Maintenance / Stopping -> Critical (overrides Degraded)
        state.system_state = SystemdManagerState::Maintenance;
        assert_eq!(state.severity(), SystemdSeverity::Critical);
        assert!(state.is_unhealthy());

        state.system_state = SystemdManagerState::Degraded;
        state.user_state = SystemdManagerState::Stopping;
        assert_eq!(state.severity(), SystemdSeverity::Critical);
    }

    #[test]
    fn failure_tracker_seeds_silently_then_emits_only_newly_failed_and_re_emits_after_recovery() {
        let mut tracker = SystemdFailureTracker::new();

        // Uninitialized snapshots do not seed or emit.
        let uninit = SystemdHealthState {
            system_initialized: false,
            user_initialized: false,
            failed_units: vec![unit(SystemdScope::System, "preexisting.service")],
            ..Default::default()
        };
        assert!(tracker.update(&uninit).is_empty());

        // System initializes first with a pre-existing failed unit; user is still uninitialized.
        let sys_seed = SystemdHealthState {
            system_initialized: true,
            user_initialized: false,
            failed_units: vec![
                unit(SystemdScope::System, "preexisting.service"),
                unit(SystemdScope::User, "user-early.service"),
            ],
            ..Default::default()
        };
        assert!(tracker.update(&sys_seed).is_empty());

        // Second snapshot: system adds a 2nd failed unit, user initializes for the first time.
        // Only the new system unit should be emitted; user-early.service seeds silently.
        let second = SystemdHealthState {
            system_initialized: true,
            user_initialized: true,
            failed_units: vec![
                unit(SystemdScope::System, "preexisting.service"),
                unit(SystemdScope::System, "new-sys.service"),
                unit(SystemdScope::User, "user-early.service"),
            ],
            ..Default::default()
        };
        let emitted = tracker.update(&second);
        assert_eq!(emitted, vec![unit(SystemdScope::System, "new-sys.service")]);

        // Same snapshot again emits nothing.
        assert!(tracker.update(&second).is_empty());

        // Recovery of new-sys.service and user-early.service clears them; adding new-user.service emits it.
        let recovered = SystemdHealthState {
            system_initialized: true,
            user_initialized: true,
            failed_units: vec![
                unit(SystemdScope::System, "preexisting.service"),
                unit(SystemdScope::User, "new-user.service"),
            ],
            ..Default::default()
        };
        let emitted = tracker.update(&recovered);
        assert_eq!(emitted, vec![unit(SystemdScope::User, "new-user.service")]);

        // Re-failing new-sys.service after recovery triggers a fresh emission.
        let refailed = SystemdHealthState {
            system_initialized: true,
            user_initialized: true,
            failed_units: vec![
                unit(SystemdScope::System, "preexisting.service"),
                unit(SystemdScope::System, "new-sys.service"),
                unit(SystemdScope::User, "new-user.service"),
            ],
            ..Default::default()
        };
        let emitted = tracker.update(&refailed);
        assert_eq!(emitted, vec![unit(SystemdScope::System, "new-sys.service")]);
    }
}
