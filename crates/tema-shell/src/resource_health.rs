use std::time::{Duration, Instant};

use crate::{
    config::ResourceAlertsConfig,
    system::PowerProfileState,
    telemetry::{ProcessSort, TelemetrySnapshot},
};

/// Hysteresis margin (in percentage points) below CPU/RAM thresholds before clearing.
const PCT_HYSTERESIS: f32 = 5.0;

/// Hysteresis margin (in °C) below temperature thresholds before clearing.
const TEMP_HYSTERESIS_C: f32 = 5.0;

/// Safety margin (in °C) subtracted from hardware-reported critical trip points.
const CRIT_MARGIN_C: f32 = 3.0;

/// Severity level for an individual resource or thermal metric.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum ResourceSeverity {
    #[default]
    Normal,
    Warning,
    Critical,
}

/// Resource category associated with an alert summary or event.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum ResourceAlertKind {
    Thermal,
    Memory,
    Cpu,
}

impl ResourceAlertKind {
    fn index(self) -> usize {
        match self {
            Self::Thermal => 0,
            Self::Memory => 1,
            Self::Cpu => 2,
        }
    }
}

/// Highest-priority active condition displayed by the monitor popup alert card.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct ResourceAlertSummary {
    pub kind: ResourceAlertKind,
    pub severity: ResourceSeverity,
    pub title: String,
    pub detail: String,
    pub trigger_summary: String,
    pub sort_target: ProcessSort,
}

/// Current per-metric health severities and highest-priority active alert.
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct ResourceHealthSnapshot {
    pub cpu: ResourceSeverity,
    pub memory: ResourceSeverity,
    pub thermal: ResourceSeverity,
    pub thermal_throttling: bool,
    pub active_alert: Option<ResourceAlertSummary>,
}

/// Rate-limited critical alert event emitted for Toast N2 notification delivery.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResourceAlertEvent {
    pub kind: ResourceAlertKind,
    pub title: String,
    pub trigger_summary: String,
    pub sort_target: ProcessSort,
}

/// Pure-logic state machine evaluating CPU, memory, and thermal health with
/// sustained-duration gating, hysteresis, and per-kind notification cooldowns.
pub struct ResourceHealthEngine {
    config: ResourceAlertsConfig,
    snapshot: ResourceHealthSnapshot,
    cpu_crit_since: Option<Instant>,
    mem_crit_since: Option<Instant>,
    thermal_crit_since: Option<Instant>,
    last_notified: [Option<Instant>; 3],
}

impl ResourceHealthEngine {
    /// Create a new [`ResourceHealthEngine`] with the given configuration.
    pub fn new(config: ResourceAlertsConfig) -> Self {
        Self {
            config,
            snapshot: ResourceHealthSnapshot::default(),
            cpu_crit_since: None,
            mem_crit_since: None,
            thermal_crit_since: None,
            last_notified: [None; 3],
        }
    }

    /// Replace configuration (e.g., on config reload), clearing stale alerts immediately
    /// when `config.enabled` is `false`.
    pub fn set_config(&mut self, config: ResourceAlertsConfig) {
        self.config = config;
        if !self.config.enabled {
            self.reset_state();
        }
    }

    /// Current health snapshot for bar and monitor UI rendering.
    pub fn snapshot(&self) -> &ResourceHealthSnapshot {
        &self.snapshot
    }

    /// Returns `true` while raw CPU or thermal critical conditions are accumulating
    /// toward `sustained_secs`, allowing light-mode process baseline priming before a toast fires.
    pub fn is_accumulating_cpu_or_thermal_critical(&self) -> bool {
        (self.cpu_crit_since.is_some() && self.snapshot.cpu != ResourceSeverity::Critical)
            || (self.thermal_crit_since.is_some()
                && self.snapshot.thermal != ResourceSeverity::Critical)
    }

    /// Evaluate the latest telemetry and PPD snapshots at `now`, updating severities and
    /// returning any rate-limited critical alert events.
    pub fn update(
        &mut self,
        snap: &TelemetrySnapshot,
        ppd: &PowerProfileState,
        now: Instant,
    ) -> Vec<ResourceAlertEvent> {
        if !self.config.enabled {
            self.reset_state();
            return Vec::new();
        }

        let ppd_thermal = ppd.performance_degraded.as_deref() == Some("high-operating-temperature");
        let eff_crit_temp = snap
            .temp_crit_c
            .filter(|&c| c > f32::from(self.config.temp_warn_c) + CRIT_MARGIN_C)
            .map(|c| (c - CRIT_MARGIN_C).min(f32::from(self.config.temp_crit_c)))
            .unwrap_or_else(|| f32::from(self.config.temp_crit_c));

        let thermal_raw_crit =
            snap.hw_thermal_throttling || snap.temp_c.is_some_and(|t| t >= eff_crit_temp);
        let thermal_raw_warn = ppd_thermal
            || snap
                .temp_c
                .is_some_and(|t| t >= f32::from(self.config.temp_warn_c));
        let thermal_drop_warn = !ppd_thermal
            && !snap.hw_thermal_throttling
            && snap.temp_c.is_none_or(|t| {
                !t.is_finite() || t < f32::from(self.config.temp_warn_c) - TEMP_HYSTERESIS_C
            });
        let thermal_drop_crit = !snap.hw_thermal_throttling
            && snap
                .temp_c
                .is_none_or(|t| !t.is_finite() || t < eff_crit_temp - TEMP_HYSTERESIS_C);
        let thermal_sustained = Duration::from_secs(if snap.hw_thermal_throttling {
            self.config.sustained_secs.min(5)
        } else {
            self.config.sustained_secs
        });

        let thermal = advance_metric(
            self.snapshot.thermal,
            &mut self.thermal_crit_since,
            thermal_raw_warn,
            thermal_raw_crit,
            thermal_drop_warn,
            thermal_drop_crit,
            thermal_sustained,
            now,
        );
        let thermal_throttling =
            snap.hw_thermal_throttling || ppd_thermal || thermal == ResourceSeverity::Critical;

        let mem_raw_crit = snap.ram_pct >= f32::from(self.config.ram_crit_pct)
            && (snap
                .psi
                .mem_some_avg10
                .is_none_or(|p| p >= f32::from(self.config.ram_psi_crit_avg10))
                || snap.swap_pct >= f32::from(self.config.ram_swap_crit_pct));
        let mem_raw_warn = snap.ram_pct >= f32::from(self.config.ram_warn_pct);
        let mem_drop_warn = !snap.ram_pct.is_finite()
            || snap.ram_pct < f32::from(self.config.ram_warn_pct) - PCT_HYSTERESIS;
        let mem_drop_crit = !snap.ram_pct.is_finite()
            || snap.ram_pct < f32::from(self.config.ram_crit_pct) - PCT_HYSTERESIS;
        let standard_sustained = Duration::from_secs(self.config.sustained_secs);

        let memory = advance_metric(
            self.snapshot.memory,
            &mut self.mem_crit_since,
            mem_raw_warn,
            mem_raw_crit,
            mem_drop_warn,
            mem_drop_crit,
            standard_sustained,
            now,
        );

        let cpu_raw_crit = snap.cpu_pct >= f32::from(self.config.cpu_crit_pct)
            && snap
                .psi
                .cpu_some_avg10
                .is_none_or(|p| p >= f32::from(self.config.cpu_psi_crit_avg10));
        let cpu_raw_warn = snap.cpu_pct >= f32::from(self.config.cpu_warn_pct);
        let cpu_drop_warn = !snap.cpu_pct.is_finite()
            || snap.cpu_pct < f32::from(self.config.cpu_warn_pct) - PCT_HYSTERESIS;
        let cpu_drop_crit = !snap.cpu_pct.is_finite()
            || snap.cpu_pct < f32::from(self.config.cpu_crit_pct) - PCT_HYSTERESIS;

        let cpu = advance_metric(
            self.snapshot.cpu,
            &mut self.cpu_crit_since,
            cpu_raw_warn,
            cpu_raw_crit,
            cpu_drop_warn,
            cpu_drop_crit,
            standard_sustained,
            now,
        );

        let candidates = [
            (ResourceAlertKind::Thermal, thermal),
            (ResourceAlertKind::Memory, memory),
            (ResourceAlertKind::Cpu, cpu),
        ];

        let active_alert = candidates
            .into_iter()
            .filter(|(_, sev)| *sev != ResourceSeverity::Normal)
            .fold(None, |best: Option<(ResourceAlertKind, ResourceSeverity)>, item| match best {
                Some(cur) if cur.1 >= item.1 => Some(cur),
                _ => Some(item),
            })
            .map(|(kind, sev)| {
                build_alert_summary(kind, sev, snap, thermal_throttling, ppd_thermal)
            });

        self.snapshot =
            ResourceHealthSnapshot { cpu, memory, thermal, thermal_throttling, active_alert };

        let mut events = Vec::new();
        if self.config.notifications {
            let cooldown = Duration::from_secs(self.config.cooldown_secs);
            for (kind, sev) in candidates {
                if sev != ResourceSeverity::Critical {
                    continue;
                }
                let idx = kind.index();
                let cooldown_ready = self.last_notified[idx]
                    .is_none_or(|prev| now.saturating_duration_since(prev) >= cooldown);
                if cooldown_ready {
                    let summary =
                        build_alert_summary(kind, sev, snap, thermal_throttling, ppd_thermal);
                    self.last_notified[idx] = Some(now);
                    events.push(ResourceAlertEvent {
                        kind,
                        title: summary.title,
                        trigger_summary: summary.trigger_summary,
                        sort_target: summary.sort_target,
                    });
                }
            }
        }

        events
    }

    fn reset_state(&mut self) {
        self.snapshot = ResourceHealthSnapshot::default();
        self.cpu_crit_since = None;
        self.mem_crit_since = None;
        self.thermal_crit_since = None;
    }
}

#[allow(clippy::too_many_arguments)]
fn advance_metric(
    prev: ResourceSeverity,
    crit_since: &mut Option<Instant>,
    raw_warn: bool,
    raw_crit: bool,
    drop_below_warn: bool,
    drop_below_crit: bool,
    sustained_dur: Duration,
    now: Instant,
) -> ResourceSeverity {
    match prev {
        ResourceSeverity::Critical => {
            if drop_below_crit {
                *crit_since = None;
                if drop_below_warn {
                    ResourceSeverity::Normal
                } else {
                    ResourceSeverity::Warning
                }
            } else {
                ResourceSeverity::Critical
            }
        }
        ResourceSeverity::Warning | ResourceSeverity::Normal => {
            if raw_crit {
                let since = *crit_since.get_or_insert(now);
                if now.saturating_duration_since(since) >= sustained_dur {
                    ResourceSeverity::Critical
                } else {
                    ResourceSeverity::Warning
                }
            } else {
                *crit_since = None;
                match prev {
                    ResourceSeverity::Warning => {
                        if drop_below_warn {
                            ResourceSeverity::Normal
                        } else {
                            ResourceSeverity::Warning
                        }
                    }
                    ResourceSeverity::Normal => {
                        if raw_warn {
                            ResourceSeverity::Warning
                        } else {
                            ResourceSeverity::Normal
                        }
                    }
                    ResourceSeverity::Critical => unreachable!(),
                }
            }
        }
    }
}

fn build_alert_summary(
    kind: ResourceAlertKind,
    severity: ResourceSeverity,
    snap: &TelemetrySnapshot,
    thermal_throttling: bool,
    ppd_thermal: bool,
) -> ResourceAlertSummary {
    match kind {
        ResourceAlertKind::Thermal => {
            let title = match (thermal_throttling, snap.temp_c) {
                (true, Some(t)) => format!("CPU Thermal Throttling ({t:.0}°C)"),
                (true, None) => "CPU Thermal Throttling".to_string(),
                (false, Some(t)) => format!("High CPU Temperature ({t:.0}°C)"),
                (false, None) => "High CPU Temperature".to_string(),
            };
            let trigger_summary = if snap.hw_thermal_throttling {
                match snap.temp_c {
                    Some(t) => format!("PROCHOT · {t:.0}°C"),
                    None => "PROCHOT".to_string(),
                }
            } else if ppd_thermal {
                match snap.temp_c {
                    Some(t) => format!("PPD degraded · {t:.0}°C"),
                    None => "PPD degraded".to_string(),
                }
            } else {
                match snap.temp_c {
                    Some(t) => format!("CPU {t:.0}°C"),
                    None => "Thermal alert".to_string(),
                }
            };
            let detail = match (snap.temp_c, snap.cpu_freq_ghz) {
                (Some(t), Some(freq)) => format!("Temp {t:.0}°C · Clock {freq:.2} GHz"),
                (Some(t), None) => format!("Temp {t:.0}°C"),
                (None, Some(freq)) => format!("Clock {freq:.2} GHz"),
                (None, None) => {
                    if snap.hw_thermal_throttling {
                        "Hardware thermal throttling".to_string()
                    } else {
                        "PPD thermal throttling".to_string()
                    }
                }
            };
            ResourceAlertSummary {
                kind,
                severity,
                title,
                detail,
                trigger_summary,
                sort_target: ProcessSort::Cpu,
            }
        }
        ResourceAlertKind::Memory => {
            let prefix = if severity == ResourceSeverity::Critical { "Critical" } else { "High" };
            let title = format!("{prefix} Memory Pressure ({:.0}%)", snap.ram_pct);
            let trigger_summary = match snap.psi.mem_some_avg10 {
                Some(psi) => format!("RAM {:.0}% · PSI {psi:.0}%", snap.ram_pct),
                None => format!("RAM {:.0}% · Swap {:.0}%", snap.ram_pct, snap.swap_pct),
            };
            let detail = format!(
                "RAM {:.1}/{:.0} GiB · Swap {:.0}%",
                snap.ram_used_gb, snap.ram_total_gb, snap.swap_pct
            );
            ResourceAlertSummary {
                kind,
                severity,
                title,
                detail,
                trigger_summary,
                sort_target: ProcessSort::Memory,
            }
        }
        ResourceAlertKind::Cpu => {
            let prefix = if severity == ResourceSeverity::Critical { "Critical" } else { "High" };
            let title = format!("{prefix} CPU Load ({:.0}%)", snap.cpu_pct);
            let trigger_summary = format!(
                "CPU {:.0}% · PSI {:.0}%",
                snap.cpu_pct,
                snap.psi.cpu_some_avg10.unwrap_or(0.0)
            );
            let detail =
                format!("Sustained {:.0}% CPU · Load {:.2}", snap.cpu_pct, snap.load_avg[0]);
            ResourceAlertSummary {
                kind,
                severity,
                title,
                detail,
                trigger_summary,
                sort_target: ProcessSort::Cpu,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::telemetry::PsiMetrics};

    fn base_snap() -> TelemetrySnapshot {
        TelemetrySnapshot {
            cpu_pct: 12.0,
            ram_pct: 35.0,
            ram_used_gb: 11.2,
            ram_total_gb: 32.0,
            swap_pct: 0.0,
            temp_c: Some(48.0),
            cpu_freq_ghz: Some(3.60),
            load_avg: [0.85, 0.70, 0.65],
            psi: PsiMetrics {
                cpu_some_avg10: Some(1.0),
                mem_some_avg10: Some(0.5),
                mem_full_avg10: Some(0.0),
                io_some_avg10: Some(0.2),
            },
            ..TelemetrySnapshot::default()
        }
    }

    #[test]
    fn healthy_snapshot_stays_normal_and_emits_no_events() {
        let mut engine = ResourceHealthEngine::new(ResourceAlertsConfig::default());
        let t0 = Instant::now();
        let events = engine.update(&base_snap(), &PowerProfileState::default(), t0);

        assert!(events.is_empty());
        assert_eq!(engine.snapshot(), &ResourceHealthSnapshot::default());
        assert!(!engine.is_accumulating_cpu_or_thermal_critical());
    }

    #[test]
    fn brief_spike_shorter_than_sustained_secs_stays_warning_and_emits_no_event() {
        let mut engine = ResourceHealthEngine::new(ResourceAlertsConfig::default());
        let t0 = Instant::now();
        let ppd = PowerProfileState::default();

        let mut hot = base_snap();
        hot.temp_c = Some(95.0);

        let e0 = engine.update(&hot, &ppd, t0);
        assert!(e0.is_empty());
        assert_eq!(engine.snapshot().thermal, ResourceSeverity::Warning);
        assert!(engine.is_accumulating_cpu_or_thermal_critical());

        let e1 = engine.update(&hot, &ppd, t0 + Duration::from_secs(14));
        assert!(e1.is_empty());
        assert_eq!(engine.snapshot().thermal, ResourceSeverity::Warning);
        assert!(engine.is_accumulating_cpu_or_thermal_critical());

        // Drops back below hysteresis before sustained_secs (15s) elapses.
        let mut cool = base_snap();
        cool.temp_c = Some(70.0);
        let e2 = engine.update(&cool, &ppd, t0 + Duration::from_secs(15));
        assert!(e2.is_empty());
        assert_eq!(engine.snapshot().thermal, ResourceSeverity::Normal);
        assert!(!engine.is_accumulating_cpu_or_thermal_critical());
    }

    #[test]
    fn sustained_thermal_critical_fires_once_and_respects_cooldown() {
        let cfg = ResourceAlertsConfig::default();
        let mut engine = ResourceHealthEngine::new(cfg);
        let t0 = Instant::now();
        let ppd = PowerProfileState::default();

        let mut hot = base_snap();
        hot.temp_c = Some(94.0);

        assert!(engine.update(&hot, &ppd, t0).is_empty());
        assert_eq!(engine.snapshot().thermal, ResourceSeverity::Warning);

        let events = engine.update(&hot, &ppd, t0 + Duration::from_secs(15));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, ResourceAlertKind::Thermal);
        assert_eq!(events[0].title, "CPU Thermal Throttling (94°C)");
        assert_eq!(events[0].trigger_summary, "CPU 94°C");
        assert_eq!(events[0].sort_target, ProcessSort::Cpu);
        assert_eq!(engine.snapshot().thermal, ResourceSeverity::Critical);
        assert!(engine.snapshot().thermal_throttling);
        assert!(!engine.is_accumulating_cpu_or_thermal_critical());

        // Within cooldown window -> no repeat event.
        assert!(engine
            .update(&hot, &ppd, t0 + Duration::from_secs(200))
            .is_empty());

        // At cooldown expiry -> fires again.
        let repeat = engine.update(&hot, &ppd, t0 + Duration::from_secs(15 + 300));
        assert_eq!(repeat.len(), 1);
        assert_eq!(repeat[0].kind, ResourceAlertKind::Thermal);
    }

    #[test]
    fn hysteresis_prevents_flapping_near_threshold_and_clears_when_temp_none() {
        let mut engine = ResourceHealthEngine::new(ResourceAlertsConfig::default());
        let t0 = Instant::now();
        let ppd = PowerProfileState::default();

        // Enter Critical at 93°C (crit=92°C, warn=80°C).
        let mut snap = base_snap();
        snap.temp_c = Some(93.0);
        engine.update(&snap, &ppd, t0);
        engine.update(&snap, &ppd, t0 + Duration::from_secs(15));
        assert_eq!(engine.snapshot().thermal, ResourceSeverity::Critical);

        // 88°C is below 92°C but >= 92 - 5 = 87°C -> stays Critical.
        snap.temp_c = Some(88.0);
        engine.update(&snap, &ppd, t0 + Duration::from_secs(16));
        assert_eq!(engine.snapshot().thermal, ResourceSeverity::Critical);

        // 86°C is < 87°C, but >= 80 - 5 = 75°C -> drops to Warning.
        snap.temp_c = Some(86.0);
        engine.update(&snap, &ppd, t0 + Duration::from_secs(17));
        assert_eq!(engine.snapshot().thermal, ResourceSeverity::Warning);

        // 76°C is < 80°C, but >= 75°C -> stays Warning.
        snap.temp_c = Some(76.0);
        engine.update(&snap, &ppd, t0 + Duration::from_secs(18));
        assert_eq!(engine.snapshot().thermal, ResourceSeverity::Warning);

        // Re-enter Warning/Critical then set temp_c = None -> clears immediately.
        snap.temp_c = None;
        engine.update(&snap, &ppd, t0 + Duration::from_secs(19));
        assert_eq!(engine.snapshot().thermal, ResourceSeverity::Normal);
        assert!(engine.snapshot().active_alert.is_none());
    }

    #[test]
    fn memory_critical_requires_psi_or_swap_when_psi_present() {
        let mut engine = ResourceHealthEngine::new(ResourceAlertsConfig::default());
        let t0 = Instant::now();
        let ppd = PowerProfileState::default();

        // High RAM (95%) with low PSI (2%) and low swap (10%) stays Warning, never Critical.
        let mut snap = base_snap();
        snap.ram_pct = 95.0;
        snap.swap_pct = 10.0;
        snap.psi.mem_some_avg10 = Some(2.0);

        engine.update(&snap, &ppd, t0);
        let events = engine.update(&snap, &ppd, t0 + Duration::from_secs(20));
        assert!(events.is_empty());
        assert_eq!(engine.snapshot().memory, ResourceSeverity::Warning);

        // Once PSI crosses ram_psi_crit_avg10 (20), sustained gating escalates to Critical.
        snap.psi.mem_some_avg10 = Some(25.0);
        engine.update(&snap, &ppd, t0 + Duration::from_secs(21));
        assert_eq!(engine.snapshot().memory, ResourceSeverity::Warning);

        let events = engine.update(&snap, &ppd, t0 + Duration::from_secs(21 + 15));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, ResourceAlertKind::Memory);
        assert_eq!(events[0].title, "Critical Memory Pressure (95%)");
        assert_eq!(events[0].trigger_summary, "RAM 95% · PSI 25%");
        assert_eq!(events[0].sort_target, ProcessSort::Memory);
        assert_eq!(engine.snapshot().memory, ResourceSeverity::Critical);
    }

    #[test]
    fn ppd_high_operating_temperature_triggers_thermal_warning_and_throttling_flag() {
        let mut engine = ResourceHealthEngine::new(ResourceAlertsConfig::default());
        let t0 = Instant::now();
        let mut snap = base_snap();
        snap.temp_c = Some(74.0);
        let ppd = PowerProfileState {
            available: true,
            active: "balanced".to_string(),
            profiles: vec!["balanced".to_string()],
            performance_degraded: Some("high-operating-temperature".to_string()),
        };

        let events = engine.update(&snap, &ppd, t0);
        assert!(events.is_empty());
        assert_eq!(engine.snapshot().thermal, ResourceSeverity::Warning);
        assert!(engine.snapshot().thermal_throttling);
        let alert = engine
            .snapshot()
            .active_alert
            .as_ref()
            .expect("active alert expected");
        assert_eq!(alert.kind, ResourceAlertKind::Thermal);
        assert_eq!(alert.severity, ResourceSeverity::Warning);
        assert_eq!(alert.title, "CPU Thermal Throttling (74°C)");
        assert_eq!(alert.trigger_summary, "PPD degraded · 74°C");
    }

    #[test]
    fn cpu_starvation_requires_high_cpu_and_psi_for_critical_event() {
        let mut engine = ResourceHealthEngine::new(ResourceAlertsConfig::default());
        let t0 = Instant::now();
        let ppd = PowerProfileState::default();

        // 98% CPU with low PSI (5%) stays Warning even after sustained_secs.
        let mut snap = base_snap();
        snap.cpu_pct = 98.0;
        snap.psi.cpu_some_avg10 = Some(5.0);
        engine.update(&snap, &ppd, t0);
        assert!(engine
            .update(&snap, &ppd, t0 + Duration::from_secs(20))
            .is_empty());
        assert_eq!(engine.snapshot().cpu, ResourceSeverity::Warning);
        assert!(!engine.is_accumulating_cpu_or_thermal_critical());

        // High CPU + high PSI (30% >= 25%) accumulates then fires Critical event.
        snap.psi.cpu_some_avg10 = Some(30.0);
        assert!(engine
            .update(&snap, &ppd, t0 + Duration::from_secs(21))
            .is_empty());
        assert!(engine.is_accumulating_cpu_or_thermal_critical());

        let events = engine.update(&snap, &ppd, t0 + Duration::from_secs(21 + 15));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, ResourceAlertKind::Cpu);
        assert_eq!(events[0].title, "Critical CPU Load (98%)");
        assert_eq!(events[0].trigger_summary, "CPU 98% · PSI 30%");
        assert_eq!(events[0].sort_target, ProcessSort::Cpu);
        assert_eq!(engine.snapshot().cpu, ResourceSeverity::Critical);
    }

    #[test]
    fn disabled_config_clears_active_alert_and_emits_nothing() {
        let mut engine = ResourceHealthEngine::new(ResourceAlertsConfig::default());
        let t0 = Instant::now();
        let ppd = PowerProfileState::default();

        let mut snap = base_snap();
        snap.cpu_pct = 97.0;
        snap.psi.cpu_some_avg10 = Some(40.0);
        engine.update(&snap, &ppd, t0);
        assert!(engine.snapshot().active_alert.is_some());
        assert!(engine.is_accumulating_cpu_or_thermal_critical());

        let mut disabled = ResourceAlertsConfig::default();
        disabled.enabled = false;
        engine.set_config(disabled);
        assert_eq!(engine.snapshot(), &ResourceHealthSnapshot::default());
        assert!(!engine.is_accumulating_cpu_or_thermal_critical());

        let events = engine.update(&snap, &ppd, t0 + Duration::from_secs(30));
        assert!(events.is_empty());
        assert_eq!(engine.snapshot(), &ResourceHealthSnapshot::default());
    }

    #[test]
    fn hw_throttle_uses_capped_sustained_window_and_effective_crit_margin() {
        let mut engine = ResourceHealthEngine::new(ResourceAlertsConfig::default());
        let t0 = Instant::now();
        let ppd = PowerProfileState::default();

        let mut snap = base_snap();
        snap.hw_thermal_throttling = true;
        snap.temp_c = Some(89.0);
        snap.temp_crit_c = Some(92.0); // eff_crit = 89.0

        engine.update(&snap, &ppd, t0);
        assert_eq!(engine.snapshot().thermal, ResourceSeverity::Warning);
        assert!(engine.snapshot().thermal_throttling);

        // hw_thermal_throttling caps sustained window at min(15, 5) = 5s.
        let events = engine.update(&snap, &ppd, t0 + Duration::from_secs(5));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].trigger_summary, "PROCHOT · 89°C");
    }

    #[test]
    fn active_alert_prefers_higher_severity_and_thermal_memory_cpu_tiebreak() {
        let mut engine = ResourceHealthEngine::new(ResourceAlertsConfig::default());
        let t0 = Instant::now();
        let ppd = PowerProfileState::default();

        // CPU Warning + Memory Critical -> Memory wins.
        let mut snap = base_snap();
        snap.cpu_pct = 90.0;
        snap.ram_pct = 95.0;
        snap.psi.mem_some_avg10 = None; // None PSI allows critical
        engine.update(&snap, &ppd, t0);
        engine.update(&snap, &ppd, t0 + Duration::from_secs(15));
        assert_eq!(
            engine.snapshot().active_alert.as_ref().map(|a| a.kind),
            Some(ResourceAlertKind::Memory)
        );
        assert_eq!(
            engine
                .snapshot()
                .active_alert
                .as_ref()
                .map(|a| a.trigger_summary.as_str()),
            Some("RAM 95% · Swap 0%")
        );

        // Add Thermal Critical too -> Thermal beats Memory on Critical tie.
        snap.temp_c = Some(94.0);
        engine.update(&snap, &ppd, t0 + Duration::from_secs(16));
        engine.update(&snap, &ppd, t0 + Duration::from_secs(31));
        assert_eq!(
            engine.snapshot().active_alert.as_ref().map(|a| a.kind),
            Some(ResourceAlertKind::Thermal)
        );
    }

    #[test]
    fn nan_readings_clear_critical_alerts_via_hysteresis() {
        let mut engine = ResourceHealthEngine::new(ResourceAlertsConfig::default());
        let t0 = Instant::now();
        let ppd = PowerProfileState::default();

        let mut snap = base_snap();
        snap.temp_c = Some(95.0);
        snap.ram_pct = 95.0;
        snap.psi.mem_some_avg10 = None;
        snap.cpu_pct = 98.0;
        snap.psi.cpu_some_avg10 = Some(30.0);

        engine.update(&snap, &ppd, t0);
        engine.update(&snap, &ppd, t0 + Duration::from_secs(15));
        assert_eq!(engine.snapshot().thermal, ResourceSeverity::Critical);
        assert_eq!(engine.snapshot().memory, ResourceSeverity::Critical);
        assert_eq!(engine.snapshot().cpu, ResourceSeverity::Critical);

        snap.temp_c = Some(f32::NAN);
        snap.ram_pct = f32::NAN;
        snap.cpu_pct = f32::NAN;
        engine.update(&snap, &ppd, t0 + Duration::from_secs(16));
        assert_eq!(engine.snapshot().thermal, ResourceSeverity::Normal);
        assert_eq!(engine.snapshot().memory, ResourceSeverity::Normal);
        assert_eq!(engine.snapshot().cpu, ResourceSeverity::Normal);
        assert!(engine.snapshot().active_alert.is_none());
    }
}
