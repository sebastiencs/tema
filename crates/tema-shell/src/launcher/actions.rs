use crate::{screenshot::ScreenshotMode, system::PowerAction};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellActionKind {
    Power(PowerAction),
    ToggleNightLight,
    ToggleDnd,
    Screenshot(ScreenshotMode),
    ToggleControlCenter,
    ToggleStats,
    ToggleDebugHud,
    ReloadConfig,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuiltinAction {
    pub id: &'static str,
    pub title: &'static str,
    pub subtitle: &'static str,
    pub icon_name: &'static str,
    pub badge: &'static str,
    pub keywords: &'static [&'static str],
    pub kind: ShellActionKind,
}

const BUILTIN_ACTIONS: &[BuiltinAction] = &[
    BuiltinAction {
        id: "lock",
        title: "Lock Session",
        subtitle: "Lock the current Wayland session with tema-lock",
        icon_name: "system-lock-screen",
        badge: "System",
        keywords: &["lock", "screen", "session", "tema-lock", "security"],
        kind: ShellActionKind::Power(PowerAction::Lock),
    },
    BuiltinAction {
        id: "suspend",
        title: "Suspend System",
        subtitle: "Put the computer to sleep",
        icon_name: "system-suspend",
        badge: "System",
        keywords: &["suspend", "sleep", "standby", "power"],
        kind: ShellActionKind::Power(PowerAction::Suspend),
    },
    BuiltinAction {
        id: "reboot",
        title: "Reboot System",
        subtitle: "Restart the computer",
        icon_name: "system-reboot",
        badge: "System",
        keywords: &["reboot", "restart", "power"],
        kind: ShellActionKind::Power(PowerAction::Reboot),
    },
    BuiltinAction {
        id: "poweroff",
        title: "Power Off",
        subtitle: "Shut down the computer",
        icon_name: "system-shutdown",
        badge: "System",
        keywords: &["poweroff", "shutdown", "halt", "off", "power"],
        kind: ShellActionKind::Power(PowerAction::PowerOff),
    },
    BuiltinAction {
        id: "night-light",
        title: "Toggle Night Light",
        subtitle: "Enable or disable compositor night light color filter",
        icon_name: "weather-clear-night",
        badge: "Shell",
        keywords: &["night", "light", "redshift", "blue", "temperature", "gamma"],
        kind: ShellActionKind::ToggleNightLight,
    },
    BuiltinAction {
        id: "dnd",
        title: "Toggle Do Not Disturb",
        subtitle: "Silence or restore desktop notification popups",
        icon_name: "notifications-disabled",
        badge: "Shell",
        keywords: &["dnd", "do not disturb", "notifications", "mute", "quiet"],
        kind: ShellActionKind::ToggleDnd,
    },
    BuiltinAction {
        id: "screenshot-full",
        title: "Screenshot: Full Screen",
        subtitle: "Capture the entire active output",
        icon_name: "camera-photo",
        badge: "Capture",
        keywords: &["screenshot", "capture", "full", "screen", "print"],
        kind: ShellActionKind::Screenshot(ScreenshotMode::Full),
    },
    BuiltinAction {
        id: "screenshot-zone",
        title: "Screenshot: Select Zone",
        subtitle: "Select a rectangular region to capture",
        icon_name: "camera-photo",
        badge: "Capture",
        keywords: &["screenshot", "capture", "zone", "area", "region", "crop"],
        kind: ShellActionKind::Screenshot(ScreenshotMode::Zone),
    },
    BuiltinAction {
        id: "screenshot-window",
        title: "Screenshot: Window",
        subtitle: "Capture a specific window",
        icon_name: "camera-photo",
        badge: "Capture",
        keywords: &["screenshot", "capture", "window"],
        kind: ShellActionKind::Screenshot(ScreenshotMode::Window),
    },
    BuiltinAction {
        id: "control-center",
        title: "Toggle Control Center",
        subtitle: "Open or close the quick settings control center",
        icon_name: "preferences-system",
        badge: "Shell",
        keywords: &["control", "center", "settings", "quick", "panel"],
        kind: ShellActionKind::ToggleControlCenter,
    },
    BuiltinAction {
        id: "stats",
        title: "Toggle System Monitor",
        subtitle: "Open or close the CPU, memory, and telemetry monitor",
        icon_name: "utilities-system-monitor",
        badge: "Shell",
        keywords: &["stats", "system", "monitor", "cpu", "memory", "ram", "telemetry"],
        kind: ShellActionKind::ToggleStats,
    },
    BuiltinAction {
        id: "debug-hud",
        title: "Toggle Presentation Debug HUD",
        subtitle: "Cycle the compositor presentation telemetry overlay (Off, Compact, Full)",
        icon_name: "utilities-system-monitor",
        badge: "Shell",
        keywords: &["debug", "hud", "presentation", "fps", "underlay", "telemetry", "overlay"],
        kind: ShellActionKind::ToggleDebugHud,
    },
    BuiltinAction {
        id: "reload-config",
        title: "Reload Config",
        subtitle: "Reload tema-shell config.kdl immediately",
        icon_name: "view-refresh",
        badge: "Shell",
        keywords: &["reload", "config", "kdl", "refresh"],
        kind: ShellActionKind::ReloadConfig,
    },
];

pub fn builtin_actions() -> &'static [BuiltinAction] {
    BUILTIN_ACTIONS
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn builtin_actions_catalog_is_complete_and_unique() {
        let actions = builtin_actions();
        assert_eq!(actions.len(), 13);

        let mut ids = HashSet::new();
        for action in actions {
            assert!(!action.id.is_empty());
            assert!(!action.title.is_empty());
            assert!(!action.subtitle.is_empty());
            assert!(!action.icon_name.is_empty());
            assert!(!action.badge.is_empty());
            assert!(!action.keywords.is_empty());
            assert!(ids.insert(action.id), "duplicate builtin action id: {}", action.id);
        }

        let kinds: Vec<ShellActionKind> = actions.iter().map(|a| a.kind).collect();
        assert!(kinds.contains(&ShellActionKind::Power(PowerAction::Lock)));
        assert!(kinds.contains(&ShellActionKind::Power(PowerAction::Suspend)));
        assert!(kinds.contains(&ShellActionKind::Power(PowerAction::Reboot)));
        assert!(kinds.contains(&ShellActionKind::Power(PowerAction::PowerOff)));
        assert!(kinds.contains(&ShellActionKind::ToggleNightLight));
        assert!(kinds.contains(&ShellActionKind::ToggleDnd));
        assert!(kinds.contains(&ShellActionKind::Screenshot(ScreenshotMode::Full)));
        assert!(kinds.contains(&ShellActionKind::Screenshot(ScreenshotMode::Zone)));
        assert!(kinds.contains(&ShellActionKind::Screenshot(ScreenshotMode::Window)));
        assert!(kinds.contains(&ShellActionKind::ToggleControlCenter));
        assert!(kinds.contains(&ShellActionKind::ToggleStats));
        assert!(kinds.contains(&ShellActionKind::ToggleDebugHud));
        assert!(kinds.contains(&ShellActionKind::ReloadConfig));
    }
}
