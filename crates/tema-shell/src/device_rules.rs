use {
    crate::config::{DeviceRule, DeviceRuleCategory, DeviceRuleEvent},
    std::{
        collections::HashMap,
        process::{Command, Stdio},
        time::{Duration, Instant},
    },
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DeviceEventContext {
    pub event: Option<DeviceRuleEvent>,
    pub category: Option<DeviceRuleCategory>,
    pub name: String,
    pub vid: Option<String>,
    pub pid: Option<String>,
    pub label: Option<String>,
    pub uuid: Option<String>,
    pub mount_point: Option<String>,
}

#[derive(Debug, Default)]
pub struct DeviceRuleEngine {
    last_fired: HashMap<usize, Instant>,
}

impl DeviceRuleEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clear recorded cooldown timestamps (called on config reload so edited/reordered rules
    /// do not inherit stale index-keyed cooldowns).
    pub fn clear(&mut self) {
        self.last_fired.clear();
    }

    /// Evaluate `rules` against `ctx`, respecting `session_locked` and per-rule `cooldown_ms`.
    /// Records fire timestamps for matched rules and returns the indices of rules to execute.
    pub fn evaluate(
        &mut self,
        rules: &[DeviceRule],
        ctx: &DeviceEventContext,
        session_locked: bool,
        now: Instant,
    ) -> Vec<usize> {
        let mut matched = Vec::new();
        for (idx, rule) in rules.iter().enumerate() {
            if session_locked && !rule.allow_when_locked {
                continue;
            }
            if !rule_matches(rule, ctx) {
                continue;
            }
            if rule.cooldown_ms > 0 {
                let cooldown = Duration::from_millis(rule.cooldown_ms);
                if let Some(&last) = self.last_fired.get(&idx) {
                    if now.saturating_duration_since(last) < cooldown {
                        continue;
                    }
                }
            }
            self.last_fired.insert(idx, now);
            matched.push(idx);
        }
        matched
    }

    /// Evaluate `rules` and spawn matching commands on detached `"tema-device-rule"` threads.
    pub fn dispatch(
        &mut self,
        rules: &[DeviceRule],
        ctx: &DeviceEventContext,
        session_locked: bool,
        now: Instant,
    ) -> usize {
        if rules.is_empty() {
            return 0;
        }
        let matched = self.evaluate(rules, ctx, session_locked, now);
        if matched.is_empty() {
            return 0;
        }
        let env = build_rule_env(ctx);
        let mut spawned = 0;
        for idx in matched {
            let argv = rules[idx].run.clone();
            if argv.is_empty() {
                continue;
            }
            spawn_rule_command(argv, env.clone());
            spawned += 1;
        }
        spawned
    }
}

fn rule_matches(rule: &DeviceRule, ctx: &DeviceEventContext) -> bool {
    if ctx.event != Some(rule.on) {
        return false;
    }
    if let Some(expected_cat) = rule.category {
        if ctx.category != Some(expected_cat) {
            return false;
        }
    }
    if let Some(expected_vid_pid) = &rule.vid_pid {
        let (Some(vid), Some(pid)) = (&ctx.vid, &ctx.pid) else {
            return false;
        };
        let actual = format!("{vid}:{pid}");
        if !actual.eq_ignore_ascii_case(expected_vid_pid) {
            return false;
        }
    }
    if let Some(pattern) = &rule.label {
        let candidate = ctx
            .label
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&ctx.name);
        if !glob_match_ci(pattern, candidate) {
            return false;
        }
    }
    if let Some(expected_uuid) = &rule.uuid {
        let Some(actual_uuid) = ctx.uuid.as_deref() else {
            return false;
        };
        if !actual_uuid.eq_ignore_ascii_case(expected_uuid) {
            return false;
        }
    }
    true
}

/// Case-insensitive glob matcher supporting `*` wildcards.
pub fn glob_match_ci(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();

    let mut p_idx = 0usize;
    let mut t_idx = 0usize;
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while t_idx < t.len() {
        if p_idx < p.len() && p[p_idx] == t[t_idx] {
            p_idx += 1;
            t_idx += 1;
        } else if p_idx < p.len() && p[p_idx] == '*' {
            star_idx = Some(p_idx);
            match_idx = t_idx;
            p_idx += 1;
        } else if let Some(star) = star_idx {
            p_idx = star + 1;
            match_idx += 1;
            t_idx = match_idx;
        } else {
            return false;
        }
    }

    while p_idx < p.len() && p[p_idx] == '*' {
        p_idx += 1;
    }

    p_idx == p.len()
}

/// Build `TEMA_*` environment variables for a device rule execution.
pub fn build_rule_env(ctx: &DeviceEventContext) -> Vec<(&'static str, String)> {
    let mut env = vec![
        (
            "TEMA_DEVICE_EVENT",
            ctx.event
                .map(DeviceRuleEvent::as_str)
                .unwrap_or("")
                .to_string(),
        ),
        (
            "TEMA_DEVICE_CATEGORY",
            ctx.category
                .map(DeviceRuleCategory::as_str)
                .unwrap_or("")
                .to_string(),
        ),
        ("TEMA_DEVICE_NAME", ctx.name.clone()),
    ];

    if let Some(vid) = &ctx.vid {
        env.push(("TEMA_USB_VID", vid.clone()));
    }
    if let Some(pid) = &ctx.pid {
        env.push(("TEMA_USB_PID", pid.clone()));
    }
    if let Some(label) = &ctx.label {
        env.push(("TEMA_VOLUME_LABEL", label.clone()));
    }
    if let Some(uuid) = &ctx.uuid {
        env.push(("TEMA_VOLUME_UUID", uuid.clone()));
    }
    if let Some(mount_point) = &ctx.mount_point {
        env.push(("TEMA_MOUNT_POINT", mount_point.clone()));
    }

    env
}

/// Spawn a detached thread that runs `argv` directly without a shell and reaps the child.
pub fn spawn_rule_command(argv: Vec<String>, env: Vec<(&'static str, String)>) {
    if argv.is_empty() {
        return;
    }

    if let Err(err) = std::thread::Builder::new()
        .name("tema-device-rule".into())
        .spawn(move || {
            let mut cmd = Command::new(&argv[0]);
            cmd.args(&argv[1..]);
            crate::mem_hygiene::scrub_child_env(&mut cmd);
            match cmd
                .envs(env)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(mut child) => {
                    if let Err(err) = child.wait() {
                        log::warn!("device rule `{}` wait failed: {err}", argv[0]);
                    }
                }
                Err(err) => {
                    log::warn!("failed to spawn device rule `{}`: {err}", argv[0]);
                }
            }
        })
    {
        log::warn!("failed to spawn device rule thread: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_rule(on: DeviceRuleEvent) -> DeviceRule {
        DeviceRule {
            on,
            category: Some(DeviceRuleCategory::Storage),
            vid_pid: None,
            label: None,
            uuid: None,
            run: vec!["/usr/bin/true".to_string()],
            allow_when_locked: false,
            cooldown_ms: 1500,
        }
    }

    #[test]
    fn glob_match_ci_handles_wildcards_and_case() {
        assert!(glob_match_ci("*", ""));
        assert!(glob_match_ci("*", "anything"));
        assert!(glob_match_ci("", ""));
        assert!(!glob_match_ci("", "nonempty"));
        assert!(glob_match_ci("BACKUP_*", "backup_2026"));
        assert!(glob_match_ci("backup_*", "BACKUP_DRIVE"));
        assert!(!glob_match_ci("BACKUP_*", "OTHER_2026"));
        assert!(glob_match_ci("*_usb_*", "My_USB_Stick"));
        assert!(glob_match_ci("*abc", "ababc"));
        assert!(glob_match_ci("foo**bar", "FOOBAR"));
        assert!(!glob_match_ci("foo*bar", "foobaz"));
    }

    #[test]
    fn rule_engine_matches_predicates_respects_lock_and_debounces() {
        let mut rule_locked_blocked = sample_rule(DeviceRuleEvent::Mount);
        rule_locked_blocked.label = Some("BACKUP_*".to_string());
        rule_locked_blocked.uuid = Some("ABCD-1234".to_string());

        let mut rule_locked_allowed = sample_rule(DeviceRuleEvent::Mount);
        rule_locked_allowed.category = Some(DeviceRuleCategory::Storage);
        rule_locked_allowed.vid_pid = Some("1234:abcd".to_string());
        rule_locked_allowed.allow_when_locked = true;
        rule_locked_allowed.cooldown_ms = 500;

        let mut rule_label_fallback = sample_rule(DeviceRuleEvent::Plug);
        rule_label_fallback.category = Some(DeviceRuleCategory::Monitor);
        rule_label_fallback.label = Some("DP-*".to_string());

        let rules = vec![rule_locked_blocked, rule_locked_allowed, rule_label_fallback];

        let mount_ctx = DeviceEventContext {
            event: Some(DeviceRuleEvent::Mount),
            category: Some(DeviceRuleCategory::Storage),
            name: "sdc1".to_string(),
            vid: Some("1234".to_string()),
            pid: Some("ABCD".to_string()),
            label: Some("backup_weekly".to_string()),
            uuid: Some("abcd-1234".to_string()),
            mount_point: Some("/run/media/user/backup".to_string()),
        };

        let mut engine = DeviceRuleEngine::new();
        let t0 = Instant::now();

        // While locked, only rule 1 (allow_when_locked = true) fires.
        assert_eq!(engine.evaluate(&rules, &mount_ctx, true, t0), vec![1]);

        // Rule 0 did not fire while locked, so unlocking immediately allows rule 0;
        // rule 1 is still inside its 500ms cooldown.
        assert_eq!(
            engine.evaluate(&rules, &mount_ctx, false, t0 + Duration::from_millis(100)),
            vec![0]
        );

        // At +500ms, rule 1 cooldown has elapsed while rule 0 (1500ms cooldown) is still suppressed.
        assert_eq!(
            engine.evaluate(&rules, &mount_ctx, false, t0 + Duration::from_millis(500)),
            vec![1]
        );

        // clear() resets all cooldowns immediately.
        engine.clear();
        assert_eq!(
            engine.evaluate(&rules, &mount_ctx, false, t0 + Duration::from_millis(500)),
            vec![0, 1]
        );

        // Label matcher falls back to ctx.name when ctx.label is None.
        let monitor_ctx = DeviceEventContext {
            event: Some(DeviceRuleEvent::Plug),
            category: Some(DeviceRuleCategory::Monitor),
            name: "DP-1".to_string(),
            ..Default::default()
        };
        assert_eq!(engine.evaluate(&rules, &monitor_ctx, false, t0), vec![2]);
    }

    #[test]
    fn build_rule_env_populates_expected_tema_vars() {
        let full_ctx = DeviceEventContext {
            event: Some(DeviceRuleEvent::Mount),
            category: Some(DeviceRuleCategory::Storage),
            name: "Backup Drive".to_string(),
            vid: Some("1050".to_string()),
            pid: Some("0407".to_string()),
            label: Some("BACKUP".to_string()),
            uuid: Some("1111-2222".to_string()),
            mount_point: Some("/media/BACKUP".to_string()),
        };

        assert_eq!(
            build_rule_env(&full_ctx),
            vec![
                ("TEMA_DEVICE_EVENT", "mount".to_string()),
                ("TEMA_DEVICE_CATEGORY", "storage".to_string()),
                ("TEMA_DEVICE_NAME", "Backup Drive".to_string()),
                ("TEMA_USB_VID", "1050".to_string()),
                ("TEMA_USB_PID", "0407".to_string()),
                ("TEMA_VOLUME_LABEL", "BACKUP".to_string()),
                ("TEMA_VOLUME_UUID", "1111-2222".to_string()),
                ("TEMA_MOUNT_POINT", "/media/BACKUP".to_string()),
            ]
        );

        let minimal_ctx = DeviceEventContext {
            event: Some(DeviceRuleEvent::Unplug),
            category: Some(DeviceRuleCategory::Monitor),
            name: "HDMI-A-1".to_string(),
            ..Default::default()
        };

        assert_eq!(
            build_rule_env(&minimal_ctx),
            vec![
                ("TEMA_DEVICE_EVENT", "unplug".to_string()),
                ("TEMA_DEVICE_CATEGORY", "monitor".to_string()),
                ("TEMA_DEVICE_NAME", "HDMI-A-1".to_string()),
            ]
        );
    }
}
