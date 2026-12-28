use std::{fs, io::ErrorKind, path::Path};

use kdl::{KdlDocument, KdlEntry, KdlIdentifier, KdlNode, KdlNodeFormat, KdlValue};

use crate::config::{
    AnimationStyle, BarPosition, BarWorkspacesPosition, CriticalBatteryAction, GeoCoord,
    LauncherLayout, LidCloseAction, LockScreenNotificationMode, NotificationAppMode,
    NotificationAppRule, NotificationMonitor, NotificationPosition, NotificationSoundPreset,
    SwitcherAnimation, SwitcherStyle, TemperatureUnit, ThemePreset, WallpaperMode, WindSpeedUnit,
};

use super::{
    ast::{
        ensure_block_node, ensure_last_node_terminated, ensure_nested_block,
        find_or_append_top_node, normalize_shell_key, parse_doc_v2, remove_property,
        upsert_child_scalar, upsert_property, write_atomic_preserving_symlink,
    },
    SettingsEditError,
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ShellSettingsPatch {
    pub theme_preset: Option<ThemePreset>,
    pub wallpaper: Option<Option<WallpaperMode>>,
    pub bar_position: Option<BarPosition>,
    pub bar_workspaces_position: Option<BarWorkspacesPosition>,
    pub bar_height: Option<u32>,
    pub bar_radius: Option<u32>,
    pub bar_clock_format: Option<String>,
    pub animations_style: Option<AnimationStyle>,
    pub launcher_layout: Option<LauncherLayout>,
    pub launcher_max_results: Option<u32>,
    pub launcher_show_actions: Option<bool>,
    /// `None` = leave untouched; `Some(None)` = remove `terminal` property (auto-detect);
    /// `Some(Some(cmd))` = set `terminal="<cmd>"`.
    pub launcher_terminal: Option<Option<String>>,
    pub switcher_style: Option<SwitcherStyle>,
    pub switcher_card_width: Option<u32>,
    pub switcher_animation: Option<SwitcherAnimation>,
    pub devices_auto_mount: Option<bool>,
    pub devices_auto_open: Option<bool>,
    pub devices_notify_storage: Option<bool>,
    pub devices_notify_monitors: Option<bool>,
    pub devices_notify_usb_audio: Option<bool>,
    pub devices_auto_switch_usb_audio: Option<bool>,
    pub devices_notify_mtp: Option<bool>,
    pub devices_notify_gamepads: Option<bool>,
    pub notifications_enabled: Option<bool>,
    pub notifications_position: Option<NotificationPosition>,
    pub notifications_monitor: Option<NotificationMonitor>,
    pub notifications_width: Option<u32>,
    pub notifications_max_visible: Option<u32>,
    pub notifications_history_limit: Option<u32>,
    pub notifications_timeout_low_ms: Option<u32>,
    pub notifications_timeout_normal_ms: Option<u32>,
    pub notifications_critical_bypass_dnd: Option<bool>,
    pub notifications_silence_in_fullscreen: Option<bool>,
    pub notifications_show_countdown: Option<bool>,
    pub notifications_hide_body: Option<bool>,
    pub notifications_pause_on_hover: Option<bool>,
    pub notifications_lock_screen: Option<LockScreenNotificationMode>,
    pub notifications_sound_enabled: Option<bool>,
    pub notifications_sound_preset: Option<NotificationSoundPreset>,
    /// `None` = leave untouched; `Some(None)` = remove `sound-file` child node;
    /// `Some(Some(path))` = set `sound-file "<path>"`.
    pub notifications_sound_file: Option<Option<String>>,
    pub notifications_sound_volume: Option<u32>,
    pub notifications_app_rule_upsert: Option<NotificationAppRule>,
    pub notifications_app_rule_remove: Option<String>,
    pub clipboard_clear_on_lock: Option<bool>,
    pub power_lid_close_ac: Option<LidCloseAction>,
    pub power_lid_close_battery: Option<LidCloseAction>,
    pub power_ignore_lid_when_docked: Option<bool>,
    pub power_lock_before_suspend: Option<bool>,
    pub power_low_battery_percent: Option<u8>,
    pub power_critical_battery_percent: Option<u8>,
    pub power_critical_action_percent: Option<u8>,
    pub power_critical_battery_action: Option<CriticalBatteryAction>,
    pub weather_enabled: Option<bool>,
    pub weather_location: Option<Option<GeoCoord>>,
    pub weather_location_name: Option<Option<String>>,
    pub weather_auto_location: Option<bool>,
    pub weather_temperature_unit: Option<TemperatureUnit>,
    pub weather_wind_unit: Option<WindSpeedUnit>,
    pub weather_show_in_bar: Option<bool>,
}

fn theme_preset_str(preset: ThemePreset) -> &'static str {
    match preset {
        ThemePreset::ClearNavy => "clear_navy",
        ThemePreset::GraphiteIce => "graphite_ice",
        ThemePreset::TokyoNight => "tokyo_night",
    }
}

fn bar_position_str(pos: BarPosition) -> &'static str {
    match pos {
        BarPosition::Top => "top",
        BarPosition::Bottom => "bottom",
    }
}

fn animation_style_str(style: AnimationStyle) -> &'static str {
    match style {
        AnimationStyle::Smooth => "smooth",
        AnimationStyle::Spring => "spring",
    }
}

fn launcher_layout_str(layout: LauncherLayout) -> &'static str {
    match layout {
        LauncherLayout::Palette => "palette",
        LauncherLayout::Split => "split",
        LauncherLayout::Bento => "bento",
        LauncherLayout::Minimal => "minimal",
    }
}

fn switcher_style_str(style: SwitcherStyle) -> &'static str {
    match style {
        SwitcherStyle::Strip => "strip",
        SwitcherStyle::Dock => "dock",
        SwitcherStyle::Carousel => "carousel",
    }
}

fn switcher_animation_str(animation: SwitcherAnimation) -> &'static str {
    match animation {
        SwitcherAnimation::Lift => "lift",
        SwitcherAnimation::Glide => "glide",
        SwitcherAnimation::Both => "both",
    }
}

fn notification_position_str(pos: NotificationPosition) -> &'static str {
    match pos {
        NotificationPosition::Auto => "auto",
        NotificationPosition::TopRight => "top-right",
        NotificationPosition::TopLeft => "top-left",
        NotificationPosition::TopCenter => "top-center",
        NotificationPosition::BottomRight => "bottom-right",
        NotificationPosition::BottomLeft => "bottom-left",
        NotificationPosition::BottomCenter => "bottom-center",
    }
}

fn notification_monitor_str(monitor: NotificationMonitor) -> &'static str {
    match monitor {
        NotificationMonitor::Primary => "primary",
        NotificationMonitor::Focused => "focused",
    }
}

fn notification_app_mode_str(mode: NotificationAppMode) -> &'static str {
    match mode {
        NotificationAppMode::Default => "default",
        NotificationAppMode::Silent => "silent",
        NotificationAppMode::Blocked => "blocked",
    }
}

fn notification_sound_preset_str(preset: NotificationSoundPreset) -> &'static str {
    match preset {
        NotificationSoundPreset::Subtle => "subtle",
        NotificationSoundPreset::Chime => "chime",
        NotificationSoundPreset::Pop => "pop",
        NotificationSoundPreset::Custom => "custom",
    }
}

fn lock_screen_mode_str(mode: LockScreenNotificationMode) -> &'static str {
    match mode {
        LockScreenNotificationMode::Off => "off",
        LockScreenNotificationMode::Private => "private",
        LockScreenNotificationMode::Full => "full",
    }
}

fn temperature_unit_str(unit: TemperatureUnit) -> &'static str {
    match unit {
        TemperatureUnit::Celsius => "celsius",
        TemperatureUnit::Fahrenheit => "fahrenheit",
    }
}

fn wind_unit_str(unit: WindSpeedUnit) -> &'static str {
    match unit {
        WindSpeedUnit::Kmh => "kmh",
        WindSpeedUnit::Mph => "mph",
    }
}

fn first_positional_str(node: &KdlNode) -> Option<&str> {
    node.entries()
        .iter()
        .find(|e| e.name().is_none())
        .and_then(|e| e.value().as_string())
}

fn validate_shell_patch(patch: &ShellSettingsPatch) -> Result<(), SettingsEditError> {
    if let Some(height) = patch.bar_height {
        if !(24..=96).contains(&height) {
            return Err(SettingsEditError::InvalidValue {
                field: "bar.height".into(),
                message: format!("expected integer in 24..=96, got {height}"),
            });
        }
    }
    if let Some(radius) = patch.bar_radius {
        if !(0..=32).contains(&radius) {
            return Err(SettingsEditError::InvalidValue {
                field: "bar.radius".into(),
                message: format!("expected integer in 0..=32, got {radius}"),
            });
        }
    }
    if let Some(format) = &patch.bar_clock_format {
        if format.trim().is_empty() {
            return Err(SettingsEditError::InvalidValue {
                field: "bar.clock.format".into(),
                message: "clock format must not be empty".into(),
            });
        }
    }
    if let Some(max_results) = patch.launcher_max_results {
        if !(1..=50).contains(&max_results) {
            return Err(SettingsEditError::InvalidValue {
                field: "launcher.max-results".into(),
                message: format!("expected integer in 1..=50, got {max_results}"),
            });
        }
    }
    if let Some(Some(cmd)) = &patch.launcher_terminal {
        if cmd.trim().is_empty() {
            return Err(SettingsEditError::InvalidValue {
                field: "launcher.terminal".into(),
                message: "terminal command must not be empty".into(),
            });
        }
    }
    if let Some(card_width) = patch.switcher_card_width {
        if !(140..=360).contains(&card_width) {
            return Err(SettingsEditError::InvalidValue {
                field: "switcher.card-width".into(),
                message: format!("expected integer in 140..=360, got {card_width}"),
            });
        }
    }
    for (val, field, min, max) in [
        (patch.notifications_width, "notifications.width", 240, 600),
        (patch.notifications_max_visible, "notifications.max-visible", 1, 8),
        (patch.notifications_history_limit, "notifications.history-limit", 0, 200),
        (patch.notifications_timeout_low_ms, "notifications.timeout-low-ms", 0, 60_000),
        (patch.notifications_timeout_normal_ms, "notifications.timeout-normal-ms", 0, 60_000),
        (patch.notifications_sound_volume, "notifications.sound-volume", 0, 100),
    ] {
        if let Some(v) = val {
            if !(min..=max).contains(&v) {
                return Err(SettingsEditError::InvalidValue {
                    field: field.into(),
                    message: format!("expected integer in {min}..={max}, got {v}"),
                });
            }
        }
    }
    if let Some(Some(path)) = &patch.notifications_sound_file {
        if path.trim().is_empty() {
            return Err(SettingsEditError::InvalidValue {
                field: "notifications.sound-file".into(),
                message: "sound file path must not be empty".into(),
            });
        }
    }
    if let Some(rule) = &patch.notifications_app_rule_upsert {
        if rule.app_name.trim().is_empty() {
            return Err(SettingsEditError::InvalidValue {
                field: "notifications.app".into(),
                message: "app name must not be empty".into(),
            });
        }
    }
    if let Some(name) = &patch.notifications_app_rule_remove {
        if name.trim().is_empty() {
            return Err(SettingsEditError::InvalidValue {
                field: "notifications.app".into(),
                message: "app name must not be empty".into(),
            });
        }
    }
    if let Some(action) = patch.power_lid_close_ac {
        if matches!(action, LidCloseAction::Hibernate | LidCloseAction::HybridSleep) {
            return Err(SettingsEditError::InvalidValue {
                field: "power.lid-close-ac".into(),
                message: format!("lid-close-ac does not support \"{}\"", action.as_kdl_str()),
            });
        }
    }
    for (val, field, min, max) in [
        (patch.power_low_battery_percent, "power.low-battery-percent", 5u8, 50u8),
        (patch.power_critical_battery_percent, "power.critical-battery-percent", 3u8, 40u8),
        (patch.power_critical_action_percent, "power.critical-action-percent", 2u8, 30u8),
    ] {
        if let Some(v) = val {
            if !(min..=max).contains(&v) {
                return Err(SettingsEditError::InvalidValue {
                    field: field.into(),
                    message: format!("expected integer in {min}..={max}, got {v}"),
                });
            }
        }
    }
    if let Some(Some(name)) = &patch.weather_location_name {
        if name.trim().is_empty() {
            return Err(SettingsEditError::InvalidValue {
                field: "weather.location-name".into(),
                message: "location name must not be empty".into(),
            });
        }
    }
    Ok(())
}

fn shell_patch_has_notifications(patch: &ShellSettingsPatch) -> bool {
    patch.notifications_enabled.is_some()
        || patch.notifications_position.is_some()
        || patch.notifications_monitor.is_some()
        || patch.notifications_width.is_some()
        || patch.notifications_max_visible.is_some()
        || patch.notifications_history_limit.is_some()
        || patch.notifications_timeout_low_ms.is_some()
        || patch.notifications_timeout_normal_ms.is_some()
        || patch.notifications_critical_bypass_dnd.is_some()
        || patch.notifications_silence_in_fullscreen.is_some()
        || patch.notifications_show_countdown.is_some()
        || patch.notifications_hide_body.is_some()
        || patch.notifications_pause_on_hover.is_some()
        || patch.notifications_lock_screen.is_some()
        || patch.notifications_sound_enabled.is_some()
        || patch.notifications_sound_preset.is_some()
        || matches!(patch.notifications_sound_file, Some(Some(_)))
        || patch.notifications_sound_volume.is_some()
        || patch.notifications_app_rule_upsert.is_some()
}

fn shell_patch_has_power(patch: &ShellSettingsPatch) -> bool {
    patch.power_lid_close_ac.is_some()
        || patch.power_lid_close_battery.is_some()
        || patch.power_ignore_lid_when_docked.is_some()
        || patch.power_lock_before_suspend.is_some()
        || patch.power_low_battery_percent.is_some()
        || patch.power_critical_battery_percent.is_some()
        || patch.power_critical_action_percent.is_some()
        || patch.power_critical_battery_action.is_some()
}

fn shell_patch_has_weather(patch: &ShellSettingsPatch) -> bool {
    patch.weather_enabled.is_some()
        || matches!(patch.weather_location, Some(Some(_)))
        || matches!(patch.weather_location_name, Some(Some(_)))
        || patch.weather_auto_location.is_some()
        || patch.weather_temperature_unit.is_some()
        || patch.weather_wind_unit.is_some()
        || patch.weather_show_in_bar.is_some()
}

fn shell_patch_has_upserts(patch: &ShellSettingsPatch) -> bool {
    patch.theme_preset.is_some()
        || matches!(patch.wallpaper, Some(Some(_)))
        || patch.bar_position.is_some()
        || patch.bar_workspaces_position.is_some()
        || patch.bar_height.is_some()
        || patch.bar_radius.is_some()
        || patch.bar_clock_format.is_some()
        || patch.animations_style.is_some()
        || patch.launcher_layout.is_some()
        || patch.launcher_max_results.is_some()
        || patch.launcher_show_actions.is_some()
        || matches!(patch.launcher_terminal, Some(Some(_)))
        || patch.switcher_style.is_some()
        || patch.switcher_card_width.is_some()
        || patch.switcher_animation.is_some()
        || patch.devices_auto_mount.is_some()
        || patch.devices_auto_open.is_some()
        || patch.devices_notify_storage.is_some()
        || patch.devices_notify_monitors.is_some()
        || patch.devices_notify_usb_audio.is_some()
        || patch.devices_auto_switch_usb_audio.is_some()
        || patch.devices_notify_mtp.is_some()
        || patch.devices_notify_gamepads.is_some()
        || patch.clipboard_clear_on_lock.is_some()
        || shell_patch_has_notifications(patch)
        || shell_patch_has_power(patch)
        || shell_patch_has_weather(patch)
}

fn build_plain_node(name: &str, indent: &str) -> KdlNode {
    let mut node = KdlNode::new(name);
    node.set_format(KdlNodeFormat {
        leading: indent.into(),
        terminator: "\n".into(),
        ..Default::default()
    });
    node
}

fn build_clock_node(fmt: &str, indent: &str) -> KdlNode {
    let mut node = build_plain_node("clock", indent);
    node.entries_mut()
        .push(KdlEntry::new_prop(KdlIdentifier::from("format"), KdlValue::String(fmt.to_string())));
    node
}

fn build_default_pill_node(indent: &str, child_indent: &str) -> KdlNode {
    let mut pill = KdlNode::new("pill");
    let mut children = KdlDocument::new();
    children
        .nodes_mut()
        .push(build_plain_node("audio", child_indent));
    children
        .nodes_mut()
        .push(build_plain_node("battery", child_indent));
    pill.set_children(children);
    pill.set_format(KdlNodeFormat {
        leading: indent.into(),
        before_children: " ".into(),
        terminator: "\n".into(),
        ..Default::default()
    });
    pill
}

fn ensure_node_terminated(node: &mut KdlNode) {
    let has_children = node.children().is_some();
    match node.format_mut() {
        None => {
            node.set_format(KdlNodeFormat {
                terminator: "\n".into(),
                before_children: if has_children { " ".into() } else { String::new() },
                ..Default::default()
            });
        }
        Some(fmt) => {
            if fmt.terminator.trim() != ";" && !fmt.terminator.ends_with('\n') {
                fmt.terminator.push('\n');
            }
        }
    }
}

fn ensure_last_child_terminated(doc: &mut KdlDocument) {
    if let Some(last) = doc.nodes_mut().last_mut() {
        ensure_node_terminated(last);
    }
}

fn ensure_section_children(section_node: &mut KdlNode) -> &mut KdlDocument {
    if section_node.children().is_none() {
        let mut fmt = section_node
            .format()
            .cloned()
            .unwrap_or_else(|| KdlNodeFormat { terminator: "\n".into(), ..Default::default() });
        if fmt.before_children.is_empty() {
            fmt.before_children = " ".into();
        }
        section_node.set_format(fmt);
    }
    section_node.ensure_children()
}

fn extract_workspaces_from_doc(doc: &mut KdlDocument) -> Option<KdlNode> {
    let mut preserved = None;
    let mut i = 0;
    let nodes = doc.nodes_mut();
    while i < nodes.len() {
        let key = normalize_shell_key(nodes[i].name().value());
        if key == "workspaces" {
            let removed = nodes.remove(i);
            if preserved.is_none() {
                preserved = Some(removed);
            }
            continue;
        }
        if key == "pill" {
            if let Some(children) = nodes[i].children_mut() {
                if let Some(found) = extract_workspaces_from_doc(children) {
                    if preserved.is_none() {
                        preserved = Some(found);
                    }
                }
            }
        }
        i += 1;
    }
    preserved
}

fn extract_workspaces_from_section(section_node: &mut KdlNode) -> Option<KdlNode> {
    let mut preserved = None;
    if let Some(children) = section_node.children_mut() {
        preserved = extract_workspaces_from_doc(children);
    }

    section_node.entries_mut().retain(|e| {
        !(e.name().is_none()
            && e.value()
                .as_string()
                .is_some_and(|s| normalize_shell_key(s) == "workspaces"))
    });

    preserved
}

fn is_positional_tray(entry: &KdlEntry) -> bool {
    entry.name().is_none()
        && entry
            .value()
            .as_string()
            .is_some_and(|s| normalize_shell_key(s) == "tray")
}

fn insert_workspaces_into_existing_section(
    section: &mut KdlNode,
    ws_node: KdlNode,
    after_tray: bool,
) {
    let ws_is_plain = ws_node.entries().is_empty() && ws_node.children().is_none();
    let has_positional = section.entries().iter().any(|e| e.name().is_none());

    if section.children().is_none() && has_positional && ws_is_plain {
        let insert_idx =
            usize::from(after_tray && section.entries().first().is_some_and(is_positional_tray));
        section
            .entries_mut()
            .insert(insert_idx, KdlEntry::new(KdlValue::String("workspaces".into())));
        return;
    }

    let children = ensure_section_children(section);
    let insert_idx = usize::from(
        after_tray
            && children
                .nodes()
                .first()
                .is_some_and(|n| normalize_shell_key(n.name().value()) == "tray"),
    );
    if insert_idx > 0 {
        ensure_node_terminated(&mut children.nodes_mut()[insert_idx - 1]);
    }
    children.nodes_mut().insert(insert_idx, ws_node);
}

fn apply_bar_workspaces_position(doc: &mut KdlDocument, pos: BarWorkspacesPosition, indent: &str) {
    let section_indent = format!("{indent}    ");
    let module_indent = format!("{indent}        ");

    let mut preserved_ws: Option<KdlNode> = None;
    for node in doc.nodes_mut() {
        if normalize_shell_key(node.name().value()) != "bar" {
            continue;
        }
        if let Some(bar_children) = node.children_mut() {
            for child in bar_children.nodes_mut() {
                if matches!(child.name().value(), "left" | "center" | "right") {
                    if let Some(found) = extract_workspaces_from_section(child) {
                        if preserved_ws.is_none() {
                            preserved_ws = Some(found);
                        }
                    }
                }
            }
        }
    }

    let bar_children = ensure_nested_block(doc, "bar", indent);
    let has_left = bar_children
        .nodes()
        .iter()
        .any(|n| n.name().value() == "left");
    let has_center = bar_children
        .nodes()
        .iter()
        .any(|n| n.name().value() == "center");

    let ws_node = match preserved_ws {
        Some(mut node) => {
            let has_children = node.children().is_some();
            match node.format_mut() {
                None => {
                    node.set_format(KdlNodeFormat {
                        leading: module_indent.clone(),
                        before_children: if has_children { " ".into() } else { String::new() },
                        terminator: "\n".into(),
                        ..Default::default()
                    });
                }
                Some(fmt) => {
                    fmt.leading = module_indent.clone();
                    if !fmt.terminator.ends_with('\n') {
                        fmt.terminator = "\n".into();
                    }
                    if has_children && fmt.before_children.is_empty() {
                        fmt.before_children = " ".into();
                    }
                }
            }
            node
        }
        None => build_plain_node("workspaces", &module_indent),
    };
    let mut ws_node = Some(ws_node);

    if !has_left {
        let left_children = ensure_nested_block(bar_children, "left", &section_indent);
        ensure_last_child_terminated(left_children);
        left_children
            .nodes_mut()
            .push(build_plain_node("tray", &module_indent));
        if pos == BarWorkspacesPosition::Left {
            left_children
                .nodes_mut()
                .push(ws_node.take().expect("workspaces node"));
        }
        left_children
            .nodes_mut()
            .push(build_plain_node("title", &module_indent));
    } else if pos == BarWorkspacesPosition::Left {
        if let Some(left_node) = bar_children
            .nodes_mut()
            .iter_mut()
            .rev()
            .find(|n| n.name().value() == "left")
        {
            insert_workspaces_into_existing_section(
                left_node,
                ws_node.take().expect("workspaces node"),
                true,
            );
        }
    }

    if !has_center {
        let center_children = ensure_nested_block(bar_children, "center", &section_indent);
        ensure_last_child_terminated(center_children);
        if pos == BarWorkspacesPosition::Center {
            center_children
                .nodes_mut()
                .push(ws_node.take().expect("workspaces node"));
        }
        center_children
            .nodes_mut()
            .push(build_plain_node("media", &module_indent));
    } else if pos == BarWorkspacesPosition::Center {
        if let Some(center_node) = bar_children
            .nodes_mut()
            .iter_mut()
            .rev()
            .find(|n| n.name().value() == "center")
        {
            insert_workspaces_into_existing_section(
                center_node,
                ws_node.take().expect("workspaces node"),
                false,
            );
        }
    }
}

fn append_clock_child(doc: &mut KdlDocument, fmt: &str, indent: &str) {
    ensure_last_child_terminated(doc);
    doc.nodes_mut().push(build_clock_node(fmt, indent));
}

fn update_clock_in_children(doc: &mut KdlDocument, fmt: &str) -> bool {
    let mut found = false;
    for node in doc.nodes_mut() {
        let key = normalize_shell_key(node.name().value());
        if key == "clock" {
            upsert_property(node, "format", KdlValue::String(fmt.to_string()));
            found = true;
        } else if key == "pill" {
            if let Some(children) = node.children_mut() {
                if update_clock_in_children(children, fmt) {
                    found = true;
                }
            }
        }
    }
    found
}

fn update_clock_in_section(section_node: &mut KdlNode, fmt: &str, module_indent: &str) -> bool {
    let mut section_has_child_clock = false;
    if let Some(children) = section_node.children_mut() {
        section_has_child_clock = update_clock_in_children(children, fmt);
    }

    let has_positional_clock = section_node.entries().iter().any(|e| {
        e.name().is_none()
            && e.value()
                .as_string()
                .is_some_and(|s| normalize_shell_key(s) == "clock")
    });

    if !has_positional_clock {
        return section_has_child_clock;
    }

    section_node.entries_mut().retain(|e| {
        !(e.name().is_none()
            && e.value()
                .as_string()
                .is_some_and(|s| normalize_shell_key(s) == "clock"))
    });

    if !section_has_child_clock {
        if section_node.children().is_none() {
            if let Some(node_fmt) = section_node.format_mut() {
                if node_fmt.before_children.is_empty() {
                    node_fmt.before_children = " ".into();
                }
            }
        }
        let section_children = section_node.ensure_children();
        append_clock_child(section_children, fmt, module_indent);
    }

    true
}

fn apply_bar_clock_format(doc: &mut KdlDocument, fmt: &str, indent: &str) {
    let section_indent = format!("{indent}    ");
    let module_indent = format!("{indent}        ");
    let pill_indent = format!("{indent}            ");

    let mut found_clock = false;
    for node in doc.nodes_mut() {
        if normalize_shell_key(node.name().value()) != "bar" {
            continue;
        }
        if let Some(bar_children) = node.children_mut() {
            for child in bar_children.nodes_mut() {
                if matches!(child.name().value(), "left" | "center" | "right")
                    && update_clock_in_section(child, fmt, &module_indent)
                {
                    found_clock = true;
                }
            }
        }
    }
    if found_clock {
        return;
    }

    for node in doc.nodes_mut().iter_mut().rev() {
        if normalize_shell_key(node.name().value()) != "bar" {
            continue;
        }
        if let Some(bar_children) = node.children_mut() {
            if let Some(right_node) = bar_children
                .nodes_mut()
                .iter_mut()
                .rev()
                .find(|n| n.name().value() == "right")
            {
                if right_node.children().is_none() {
                    if let Some(node_fmt) = right_node.format_mut() {
                        if node_fmt.before_children.is_empty() {
                            node_fmt.before_children = " ".into();
                        }
                    }
                }
                let right_children = right_node.ensure_children();
                append_clock_child(right_children, fmt, &module_indent);
                return;
            }
        }
    }

    let bar_children = ensure_nested_block(doc, "bar", indent);
    let right_children = ensure_nested_block(bar_children, "right", &section_indent);
    ensure_last_child_terminated(right_children);
    right_children
        .nodes_mut()
        .push(build_plain_node("drives", &module_indent));
    right_children
        .nodes_mut()
        .push(build_plain_node("stats", &module_indent));
    right_children
        .nodes_mut()
        .push(build_default_pill_node(&module_indent, &pill_indent));
    right_children
        .nodes_mut()
        .push(build_clock_node(fmt, &module_indent));
    right_children
        .nodes_mut()
        .push(build_plain_node("control-center", &module_indent));
}

fn apply_shell_patch_to_doc(doc: &mut KdlDocument, patch: &ShellSettingsPatch, indent: &str) {
    if let Some(preset) = patch.theme_preset {
        let node = find_or_append_top_node(doc, "theme", indent);
        upsert_property(node, "preset", KdlValue::String(theme_preset_str(preset).into()));
    }

    if let Some(wallpaper_opt) = &patch.wallpaper {
        match wallpaper_opt {
            None => {
                doc.nodes_mut()
                    .retain(|n| !n.name().value().eq_ignore_ascii_case("wallpaper"));
            }
            Some(WallpaperMode::Image(path)) => {
                let node = find_or_append_top_node(doc, "wallpaper", indent);
                node.clear_children();
                upsert_property(node, "mode", KdlValue::String("image".into()));
                upsert_property(
                    node,
                    "path",
                    KdlValue::String(path.to_string_lossy().into_owned()),
                );
            }
            Some(WallpaperMode::Directory(path)) => {
                let node = find_or_append_top_node(doc, "wallpaper", indent);
                node.clear_children();
                upsert_property(node, "mode", KdlValue::String("directory".into()));
                upsert_property(
                    node,
                    "path",
                    KdlValue::String(path.to_string_lossy().into_owned()),
                );
            }
            Some(WallpaperMode::Gradient(_)) => {}
        }
    }

    if patch.bar_position.is_some() || patch.bar_height.is_some() || patch.bar_radius.is_some() {
        let node = find_or_append_top_node(doc, "bar", indent);
        if let Some(pos) = patch.bar_position {
            upsert_property(node, "position", KdlValue::String(bar_position_str(pos).into()));
        }
        if let Some(height) = patch.bar_height {
            upsert_property(node, "height", KdlValue::Integer(i128::from(height)));
        }
        if let Some(radius) = patch.bar_radius {
            upsert_property(node, "radius", KdlValue::Integer(i128::from(radius)));
        }
    }

    if let Some(pos) = patch.bar_workspaces_position {
        apply_bar_workspaces_position(doc, pos, indent);
    }

    if let Some(fmt) = &patch.bar_clock_format {
        apply_bar_clock_format(doc, fmt, indent);
    }

    if let Some(style) = patch.animations_style {
        let node = find_or_append_top_node(doc, "animations", indent);
        upsert_property(node, "style", KdlValue::String(animation_style_str(style).into()));
    }

    if patch.launcher_layout.is_some()
        || patch.launcher_max_results.is_some()
        || patch.launcher_show_actions.is_some()
        || matches!(patch.launcher_terminal, Some(Some(_)))
    {
        let node = find_or_append_top_node(doc, "launcher", indent);
        if let Some(layout) = patch.launcher_layout {
            upsert_property(node, "layout", KdlValue::String(launcher_layout_str(layout).into()));
        }
        if let Some(max_results) = patch.launcher_max_results {
            upsert_property(node, "max-results", KdlValue::Integer(i128::from(max_results)));
        }
        if let Some(show_actions) = patch.launcher_show_actions {
            upsert_property(node, "show-actions", KdlValue::Bool(show_actions));
        }
        if let Some(Some(cmd)) = &patch.launcher_terminal {
            upsert_property(node, "terminal", KdlValue::String(cmd.trim().to_string()));
        }
    }

    if matches!(patch.launcher_terminal, Some(None)) {
        for node in doc.nodes_mut() {
            if normalize_shell_key(node.name().value()) == "launcher" {
                remove_property(node, "terminal");
            }
        }
    }

    if patch.switcher_style.is_some()
        || patch.switcher_card_width.is_some()
        || patch.switcher_animation.is_some()
    {
        let node = find_or_append_top_node(doc, "switcher", indent);
        if let Some(style) = patch.switcher_style {
            upsert_property(node, "style", KdlValue::String(switcher_style_str(style).into()));
        }
        if let Some(card_width) = patch.switcher_card_width {
            upsert_property(node, "card-width", KdlValue::Integer(i128::from(card_width)));
        }
        if let Some(animation) = patch.switcher_animation {
            upsert_property(
                node,
                "animation",
                KdlValue::String(switcher_animation_str(animation).into()),
            );
        }
    }

    let devices_toggles = [
        ("auto-mount", patch.devices_auto_mount),
        ("auto-open", patch.devices_auto_open),
        ("notify-storage", patch.devices_notify_storage),
        ("notify-monitors", patch.devices_notify_monitors),
        ("notify-usb-audio", patch.devices_notify_usb_audio),
        ("auto-switch-usb-audio", patch.devices_auto_switch_usb_audio),
        ("notify-mtp", patch.devices_notify_mtp),
        ("notify-gamepads", patch.devices_notify_gamepads),
    ];
    if devices_toggles.iter().any(|(_, val)| val.is_some()) {
        let node = find_or_append_top_node(doc, "devices", indent);
        for (key, val) in devices_toggles {
            let Some(val) = val else {
                continue;
            };
            let target_key = normalize_shell_key(key);
            if let Some(children) = node.children_mut() {
                children
                    .nodes_mut()
                    .retain(|child| normalize_shell_key(child.name().value()) != target_key);
            }
            upsert_property(node, key, KdlValue::Bool(val));
        }
    }

    if shell_patch_has_notifications(patch) {
        let notif_block = ensure_nested_block(doc, "notifications", indent);
        let child_indent = format!("{indent}    ");
        if let Some(enabled) = patch.notifications_enabled {
            upsert_child_scalar(notif_block, "enabled", KdlValue::Bool(enabled), &child_indent);
        }
        if let Some(pos) = patch.notifications_position {
            upsert_child_scalar(
                notif_block,
                "position",
                KdlValue::String(notification_position_str(pos).into()),
                &child_indent,
            );
        }
        if let Some(monitor) = patch.notifications_monitor {
            upsert_child_scalar(
                notif_block,
                "monitor",
                KdlValue::String(notification_monitor_str(monitor).into()),
                &child_indent,
            );
        }
        for (opt, key) in [
            (patch.notifications_width, "width"),
            (patch.notifications_max_visible, "max-visible"),
            (patch.notifications_history_limit, "history-limit"),
            (patch.notifications_timeout_low_ms, "timeout-low-ms"),
            (patch.notifications_timeout_normal_ms, "timeout-normal-ms"),
            (patch.notifications_sound_volume, "sound-volume"),
        ] {
            if let Some(val) = opt {
                upsert_child_scalar(
                    notif_block,
                    key,
                    KdlValue::Integer(i128::from(val)),
                    &child_indent,
                );
            }
        }
        for (opt, key) in [
            (patch.notifications_critical_bypass_dnd, "critical-bypass-dnd"),
            (patch.notifications_silence_in_fullscreen, "silence-in-fullscreen"),
            (patch.notifications_show_countdown, "show-countdown"),
            (patch.notifications_hide_body, "hide-body"),
            (patch.notifications_pause_on_hover, "pause-on-hover"),
            (patch.notifications_sound_enabled, "sound-enabled"),
        ] {
            if let Some(val) = opt {
                upsert_child_scalar(notif_block, key, KdlValue::Bool(val), &child_indent);
            }
        }
        if let Some(lock_screen) = patch.notifications_lock_screen {
            upsert_child_scalar(
                notif_block,
                "lock-screen",
                KdlValue::String(lock_screen_mode_str(lock_screen).into()),
                &child_indent,
            );
        }
        if let Some(preset) = patch.notifications_sound_preset {
            upsert_child_scalar(
                notif_block,
                "sound-preset",
                KdlValue::String(notification_sound_preset_str(preset).into()),
                &child_indent,
            );
        }
        if let Some(Some(path)) = &patch.notifications_sound_file {
            upsert_child_scalar(
                notif_block,
                "sound-file",
                KdlValue::String(path.trim().to_string()),
                &child_indent,
            );
        }
        if let Some(rule) = &patch.notifications_app_rule_upsert {
            let trimmed_name = rule.app_name.trim();
            let mode_val = KdlValue::String(notification_app_mode_str(rule.mode).into());
            let bypass_val = KdlValue::Bool(rule.bypass_dnd);
            if let Some(existing) = notif_block.nodes_mut().iter_mut().rev().find(|n| {
                n.name().value() == "app"
                    && first_positional_str(n)
                        .is_some_and(|s| s.trim().eq_ignore_ascii_case(trimmed_name))
            }) {
                upsert_property(existing, "mode", mode_val);
                upsert_property(existing, "bypass-dnd", bypass_val);
                match rule.sound {
                    Some(sound) => upsert_property(existing, "sound", KdlValue::Bool(sound)),
                    None => remove_property(existing, "sound"),
                }
            } else {
                ensure_last_node_terminated(notif_block);
                let mut node = build_plain_node("app", &child_indent);
                node.entries_mut()
                    .push(KdlEntry::new(KdlValue::String(trimmed_name.to_string())));
                node.entries_mut()
                    .push(KdlEntry::new_prop(KdlIdentifier::from("mode"), mode_val));
                node.entries_mut()
                    .push(KdlEntry::new_prop(KdlIdentifier::from("bypass-dnd"), bypass_val));
                if let Some(sound) = rule.sound {
                    node.entries_mut().push(KdlEntry::new_prop(
                        KdlIdentifier::from("sound"),
                        KdlValue::Bool(sound),
                    ));
                }
                notif_block.nodes_mut().push(node);
            }
        }
    }

    if matches!(patch.notifications_sound_file, Some(None)) {
        for node in doc.nodes_mut() {
            if normalize_shell_key(node.name().value()) == "notifications" {
                if let Some(children) = node.children_mut() {
                    children
                        .nodes_mut()
                        .retain(|child| normalize_shell_key(child.name().value()) != "sound_file");
                }
            }
        }
    }

    if let Some(remove_name) = &patch.notifications_app_rule_remove {
        let trimmed_name = remove_name.trim();
        for node in doc.nodes_mut() {
            if normalize_shell_key(node.name().value()) == "notifications" {
                if let Some(children) = node.children_mut() {
                    children.nodes_mut().retain(|child| {
                        !(child.name().value() == "app"
                            && first_positional_str(child)
                                .is_some_and(|s| s.trim().eq_ignore_ascii_case(trimmed_name)))
                    });
                }
            }
        }
    }

    if let Some(enabled) = patch.clipboard_clear_on_lock {
        let clipboard_node = find_or_append_top_node(doc, "clipboard", indent);
        remove_property(clipboard_node, "clear-on-lock");
        if clipboard_node.children().is_none() {
            if let Some(fmt) = clipboard_node.format_mut() {
                if fmt.before_children.is_empty() {
                    fmt.before_children = " ".into();
                }
            }
        }
        let clipboard_block = clipboard_node.ensure_children();
        clipboard_block
            .nodes_mut()
            .retain(|child| child.name().value() != "clear_on_lock");
        let child_indent = format!("{indent}    ");
        upsert_child_scalar(
            clipboard_block,
            "clear-on-lock",
            KdlValue::Bool(enabled),
            &child_indent,
        );
    }

    if shell_patch_has_power(patch) {
        let power_entries: [(&str, Option<KdlValue>); 8] = [
            (
                "lid-close-ac",
                patch
                    .power_lid_close_ac
                    .map(|a| KdlValue::String(a.as_kdl_str().into())),
            ),
            (
                "lid-close-battery",
                patch
                    .power_lid_close_battery
                    .map(|a| KdlValue::String(a.as_kdl_str().into())),
            ),
            ("ignore-lid-when-docked", patch.power_ignore_lid_when_docked.map(KdlValue::Bool)),
            ("lock-before-suspend", patch.power_lock_before_suspend.map(KdlValue::Bool)),
            (
                "low-battery-percent",
                patch
                    .power_low_battery_percent
                    .map(|v| KdlValue::Integer(i128::from(v))),
            ),
            (
                "critical-battery-percent",
                patch
                    .power_critical_battery_percent
                    .map(|v| KdlValue::Integer(i128::from(v))),
            ),
            (
                "critical-action-percent",
                patch
                    .power_critical_action_percent
                    .map(|v| KdlValue::Integer(i128::from(v))),
            ),
            (
                "critical-battery-action",
                patch
                    .power_critical_battery_action
                    .map(|a| KdlValue::String(a.as_kdl_str().into())),
            ),
        ];

        for node in doc.nodes_mut() {
            if normalize_shell_key(node.name().value()) == "power" {
                for (key, val) in &power_entries {
                    if val.is_some() {
                        remove_property(node, key);
                    }
                }
            }
        }

        let power_block = ensure_nested_block(doc, "power", indent);
        let child_indent = format!("{indent}    ");
        for (key, val) in power_entries {
            if let Some(val) = val {
                upsert_child_scalar(power_block, key, val, &child_indent);
            }
        }
    }

    if shell_patch_has_weather(patch) {
        for node in doc.nodes_mut() {
            if normalize_shell_key(node.name().value()) == "weather" {
                if patch.weather_enabled.is_some() {
                    remove_property(node, "enabled");
                }
                if matches!(patch.weather_location, Some(Some(_))) {
                    remove_property(node, "latitude");
                    remove_property(node, "longitude");
                }
                if matches!(patch.weather_location_name, Some(Some(_))) {
                    remove_property(node, "location-name");
                }
                if patch.weather_auto_location.is_some() {
                    remove_property(node, "auto-location");
                }
                if patch.weather_temperature_unit.is_some() {
                    remove_property(node, "temperature-unit");
                }
                if patch.weather_wind_unit.is_some() {
                    remove_property(node, "wind-unit");
                }
                if patch.weather_show_in_bar.is_some() {
                    remove_property(node, "show-in-bar");
                }
            }
        }

        let weather_block = ensure_nested_block(doc, "weather", indent);
        let child_indent = format!("{indent}    ");
        if let Some(enabled) = patch.weather_enabled {
            upsert_child_scalar(weather_block, "enabled", KdlValue::Bool(enabled), &child_indent);
        }
        if let Some(Some(coord)) = patch.weather_location {
            upsert_child_scalar(
                weather_block,
                "latitude",
                KdlValue::Float(coord.lat_deg()),
                &child_indent,
            );
            upsert_child_scalar(
                weather_block,
                "longitude",
                KdlValue::Float(coord.lon_deg()),
                &child_indent,
            );
        }
        if let Some(Some(name)) = &patch.weather_location_name {
            upsert_child_scalar(
                weather_block,
                "location-name",
                KdlValue::String(name.trim().to_string()),
                &child_indent,
            );
        }
        if let Some(auto_loc) = patch.weather_auto_location {
            upsert_child_scalar(
                weather_block,
                "auto-location",
                KdlValue::Bool(auto_loc),
                &child_indent,
            );
        }
        if let Some(unit) = patch.weather_temperature_unit {
            upsert_child_scalar(
                weather_block,
                "temperature-unit",
                KdlValue::String(temperature_unit_str(unit).into()),
                &child_indent,
            );
        }
        if let Some(unit) = patch.weather_wind_unit {
            upsert_child_scalar(
                weather_block,
                "wind-unit",
                KdlValue::String(wind_unit_str(unit).into()),
                &child_indent,
            );
        }
        if let Some(show_in_bar) = patch.weather_show_in_bar {
            upsert_child_scalar(
                weather_block,
                "show-in-bar",
                KdlValue::Bool(show_in_bar),
                &child_indent,
            );
        }
    }

    if matches!(patch.weather_location, Some(None)) {
        for node in doc.nodes_mut() {
            if normalize_shell_key(node.name().value()) == "weather" {
                remove_property(node, "latitude");
                remove_property(node, "longitude");
                if let Some(children) = node.children_mut() {
                    children.nodes_mut().retain(|child| {
                        let key = normalize_shell_key(child.name().value());
                        key != "latitude" && key != "longitude"
                    });
                }
            }
        }
    }

    if matches!(patch.weather_location_name, Some(None)) {
        for node in doc.nodes_mut() {
            if normalize_shell_key(node.name().value()) == "weather" {
                remove_property(node, "location-name");
                if let Some(children) = node.children_mut() {
                    children.nodes_mut().retain(|child| {
                        normalize_shell_key(child.name().value()) != "location_name"
                    });
                }
            }
        }
    }
}

pub fn apply_shell_patch_to_str(
    source: &str,
    patch: &ShellSettingsPatch,
) -> Result<String, SettingsEditError> {
    validate_shell_patch(patch)?;
    let mut doc = parse_doc_v2(source)?;
    apply_shell_patch_to_doc(&mut doc, patch, "");
    let out = doc.to_string();
    crate::config::parse_kdl(&out)?;
    Ok(out)
}

pub fn edit_shell_config_file(
    path: &Path,
    patch: &ShellSettingsPatch,
) -> Result<String, SettingsEditError> {
    let existing = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) if err.kind() == ErrorKind::NotFound => String::new(),
        Err(source) => {
            return Err(SettingsEditError::Io { path: path.to_path_buf(), source });
        }
    };

    let updated = apply_shell_patch_to_str(&existing, patch)?;
    write_atomic_preserving_symlink(path, &updated)?;
    Ok(updated)
}

/// Applies `patch` inside the top-level `shell { ... }` block of a unified
/// `~/.config/tema/config.kdl` document, preserving comments and all compositor
/// sections. Appends a new `shell { ... }` block at the end (after any `include`
/// directives) if none exists. Validates with `crate::config::parse_unified_kdl`.
pub fn apply_unified_shell_patch_to_str(
    source: &str,
    patch: &ShellSettingsPatch,
) -> Result<String, SettingsEditError> {
    validate_shell_patch(patch)?;
    let mut doc = parse_doc_v2(source)?;

    if shell_patch_has_upserts(patch) {
        let shell_block = ensure_block_node(&mut doc, "shell");
        apply_shell_patch_to_doc(shell_block, patch, "    ");
    } else if matches!(patch.launcher_terminal, Some(None))
        || matches!(patch.notifications_sound_file, Some(None))
        || patch.notifications_app_rule_remove.is_some()
        || matches!(patch.weather_location, Some(None))
        || matches!(patch.weather_location_name, Some(None))
    {
        for node in doc.nodes_mut() {
            if node.name().value() == "shell" {
                if let Some(children) = node.children_mut() {
                    apply_shell_patch_to_doc(children, patch, "    ");
                }
            }
        }
    }

    let out = doc.to_string();
    crate::config::parse_unified_kdl(&out)?;
    Ok(out)
}

pub fn edit_unified_shell_config_file(
    path: &Path,
    patch: &ShellSettingsPatch,
) -> Result<String, SettingsEditError> {
    let existing = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) if err.kind() == ErrorKind::NotFound => String::new(),
        Err(source) => {
            return Err(SettingsEditError::Io { path: path.to_path_buf(), source });
        }
    };

    let updated = apply_unified_shell_patch_to_str(&existing, patch)?;
    write_atomic_preserving_symlink(path, &updated)?;
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::config::{
            parse_kdl, parse_unified_kdl, BarConfig, BarModule, CriticalBatteryAction,
            LidCloseAction,
        },
    };

    #[test]
    fn clipboard_clear_on_lock_patch_roundtrips() {
        // Standalone shell config: creates clipboard block from empty file.
        let created = apply_shell_patch_to_str(
            "",
            &ShellSettingsPatch { clipboard_clear_on_lock: Some(true), ..Default::default() },
        )
        .expect("create clipboard block");
        assert!(created.contains("clear-on-lock #true"));
        assert!(
            parse_kdl(&created)
                .expect("parse created")
                .clipboard
                .clear_on_lock
        );

        // Standalone shell config: normalizes inline property and legacy underscore child,
        // while preserving existing clipboard properties and children.
        let legacy_standalone = r#"clipboard enabled=#true max-items=42 clear_on_lock=#false {
    persist #true
    clear_on_lock #false
}
"#;
        let updated_standalone = apply_shell_patch_to_str(
            legacy_standalone,
            &ShellSettingsPatch { clipboard_clear_on_lock: Some(true), ..Default::default() },
        )
        .expect("normalize standalone clipboard");
        assert!(!updated_standalone.contains("clear_on_lock"));
        assert_eq!(updated_standalone.matches("clear-on-lock").count(), 1);
        let parsed_standalone = parse_kdl(&updated_standalone).expect("parse standalone");
        assert!(parsed_standalone.clipboard.enabled);
        assert_eq!(parsed_standalone.clipboard.max_items, 42);
        assert!(parsed_standalone.clipboard.persist);
        assert!(parsed_standalone.clipboard.clear_on_lock);

        // Standalone: toggle back to false.
        let disabled_standalone = apply_shell_patch_to_str(
            &updated_standalone,
            &ShellSettingsPatch { clipboard_clear_on_lock: Some(false), ..Default::default() },
        )
        .expect("disable standalone clear-on-lock");
        assert!(
            !parse_kdl(&disabled_standalone)
                .expect("parse disabled standalone")
                .clipboard
                .clear_on_lock
        );

        // Unified config.kdl: creates shell -> clipboard when no shell block exists.
        let unified_no_shell = r#"general {
    outer-gap 4
}
"#;
        let unified_created = apply_unified_shell_patch_to_str(
            unified_no_shell,
            &ShellSettingsPatch { clipboard_clear_on_lock: Some(true), ..Default::default() },
        )
        .expect("create unified shell clipboard block");
        let (parsed_unified_created, has_shell_created) =
            parse_unified_kdl(&unified_created).expect("parse unified created");
        assert!(has_shell_created);
        assert!(parsed_unified_created.clipboard.clear_on_lock);
        assert!(unified_created.contains("outer-gap 4"));

        // Unified config.kdl: normalizes inline clear-on-lock property inside shell block.
        let unified_inline = r#"general {
    outer-gap 8
}

shell {
    clipboard max-items=25 clear-on-lock=#false
}
"#;
        let unified_updated = apply_unified_shell_patch_to_str(
            unified_inline,
            &ShellSettingsPatch { clipboard_clear_on_lock: Some(true), ..Default::default() },
        )
        .expect("update unified inline clipboard");
        assert_eq!(unified_updated.matches("clear-on-lock").count(), 1);
        assert!(!unified_updated.contains("clear-on-lock=#"));
        let (parsed_unified, has_shell_updated) =
            parse_unified_kdl(&unified_updated).expect("parse unified updated");
        assert!(has_shell_updated);
        assert_eq!(parsed_unified.clipboard.max_items, 25);
        assert!(parsed_unified.clipboard.clear_on_lock);
    }

    #[test]
    fn power_patch_roundtrips_and_clears_inline_properties() {
        let source = r#"
// Keep compositor settings intact
shell {
    // Keep inline comment on power
    power lid-close-ac="lock" lock-before-suspend=#false
}
"#;
        let patch = ShellSettingsPatch {
            power_lid_close_ac: Some(LidCloseAction::PowerOffOutputs),
            power_lid_close_battery: Some(LidCloseAction::Hibernate),
            power_ignore_lid_when_docked: Some(false),
            power_low_battery_percent: Some(25),
            power_critical_battery_percent: Some(12),
            power_critical_action_percent: Some(7),
            power_critical_battery_action: Some(CriticalBatteryAction::Hibernate),
            ..Default::default()
        };

        let updated = apply_unified_shell_patch_to_str(source, &patch).expect("valid patch");
        assert!(updated.contains("// Keep compositor settings intact"));
        assert!(updated.contains("// Keep inline comment on power"));
        assert!(!updated.contains("lid-close-ac=\"lock\""));
        assert!(updated.contains("lock-before-suspend=#false"));

        let (cfg, saw_shell) = parse_unified_kdl(&updated).expect("roundtrip unified kdl");
        assert!(saw_shell);
        assert_eq!(cfg.power.lid_close_ac, LidCloseAction::PowerOffOutputs);
        assert_eq!(cfg.power.lid_close_battery, LidCloseAction::Hibernate);
        assert!(!cfg.power.ignore_lid_when_docked);
        assert!(!cfg.power.lock_before_suspend);
        assert_eq!(cfg.power.low_battery_percent, 25);
        assert_eq!(cfg.power.critical_battery_percent, 12);
        assert_eq!(cfg.power.critical_action_percent, 7);
        assert_eq!(cfg.power.critical_battery_action, CriticalBatteryAction::Hibernate);

        let invalid_ac = ShellSettingsPatch {
            power_lid_close_ac: Some(LidCloseAction::Hibernate),
            ..Default::default()
        };
        assert!(matches!(
            apply_unified_shell_patch_to_str("", &invalid_ac),
            Err(SettingsEditError::InvalidValue { ref field, .. }) if field == "power.lid-close-ac"
        ));

        let invalid_pct =
            ShellSettingsPatch { power_low_battery_percent: Some(4), ..Default::default() };
        assert!(matches!(
            apply_unified_shell_patch_to_str("", &invalid_pct),
            Err(SettingsEditError::InvalidValue { ref field, .. })
                if field == "power.low-battery-percent"
        ));
    }

    #[test]
    fn weather_patch_roundtrips_cleanly() {
        let source = r#"// User config
theme preset="clear_navy"

weather enabled=#false latitude=0.0 longitude=0.0 location-name="Old"
"#;
        let coord = GeoCoord::from_degrees(48.8566, 2.3522).expect("valid coord");
        let patch = ShellSettingsPatch {
            weather_enabled: Some(true),
            weather_location: Some(Some(coord)),
            weather_location_name: Some(Some("Paris, France".to_string())),
            weather_auto_location: Some(false),
            weather_temperature_unit: Some(TemperatureUnit::Fahrenheit),
            weather_wind_unit: Some(WindSpeedUnit::Mph),
            weather_show_in_bar: Some(true),
            ..Default::default()
        };

        let updated = apply_shell_patch_to_str(source, &patch).expect("apply weather patch");
        assert!(updated.contains("// User config"));
        let parsed = parse_kdl(&updated).expect("reparse updated kdl");
        assert!(parsed.weather.enabled);
        assert_eq!(parsed.weather.location, Some(coord));
        assert_eq!(parsed.weather.location_name.as_deref(), Some("Paris, France"));
        assert!(!parsed.weather.auto_location);
        assert_eq!(parsed.weather.temperature_unit, TemperatureUnit::Fahrenheit);
        assert_eq!(parsed.weather.wind_unit, WindSpeedUnit::Mph);
        assert!(parsed.weather.show_in_bar);

        // Unified config without an existing `shell { ... }` block creates one.
        let unified_src = "output \"eDP-1\" {\n    scale 1.0\n}\n";
        let unified_updated =
            apply_unified_shell_patch_to_str(unified_src, &patch).expect("apply unified patch");
        let (unified_cfg, saw_shell) =
            parse_unified_kdl(&unified_updated).expect("reparse unified");
        assert!(saw_shell);
        assert_eq!(unified_cfg.weather, parsed.weather);

        // Some(None) strips location and location-name cleanly without leaving half-coords.
        let clear_patch = ShellSettingsPatch {
            weather_location: Some(None),
            weather_location_name: Some(None),
            ..Default::default()
        };
        let cleared =
            apply_unified_shell_patch_to_str(&unified_updated, &clear_patch).expect("clear loc");
        let (cleared_cfg, _) = parse_unified_kdl(&cleared).expect("reparse cleared");
        assert_eq!(cleared_cfg.weather.location, None);
        assert_eq!(cleared_cfg.weather.location_name, None);
        assert!(cleared_cfg.weather.enabled);
    }

    #[test]
    fn bar_workspaces_position_center_and_back_to_left_from_empty_config() {
        // Standalone config: empty -> Center -> Left
        let centered = apply_shell_patch_to_str(
            "",
            &ShellSettingsPatch {
                bar_workspaces_position: Some(BarWorkspacesPosition::Center),
                ..Default::default()
            },
        )
        .expect("center from empty");
        let parsed_center = parse_kdl(&centered).expect("parse centered");
        assert_eq!(parsed_center.bar.workspaces_position(), BarWorkspacesPosition::Center);
        assert_eq!(parsed_center.bar.left, vec![BarModule::Tray, BarModule::Title]);
        assert_eq!(
            parsed_center.bar.center,
            vec![
                BarModule::Workspaces {
                    count: None,
                    preview_enabled: true,
                    preview_live: true,
                    card_width: 248,
                },
                BarModule::Media,
            ]
        );
        assert_eq!(parsed_center.bar.right, BarConfig::default().right);

        let back_left = apply_shell_patch_to_str(
            &centered,
            &ShellSettingsPatch {
                bar_workspaces_position: Some(BarWorkspacesPosition::Left),
                ..Default::default()
            },
        )
        .expect("back to left");
        let parsed_left = parse_kdl(&back_left).expect("parse back to left");
        assert_eq!(parsed_left.bar.workspaces_position(), BarWorkspacesPosition::Left);
        assert_eq!(parsed_left.bar.left, BarConfig::default().left);
        assert_eq!(parsed_left.bar.center, vec![BarModule::Media]);

        // Unified config: creates shell -> bar -> left/center without touching compositor nodes.
        let unified_src = "general {\n    outer-gap 4\n}\n";
        let unified_centered = apply_unified_shell_patch_to_str(
            unified_src,
            &ShellSettingsPatch {
                bar_workspaces_position: Some(BarWorkspacesPosition::Center),
                ..Default::default()
            },
        )
        .expect("unified center");
        assert!(unified_centered.contains("outer-gap 4"));
        let (unified_cfg, saw_shell) =
            parse_unified_kdl(&unified_centered).expect("parse unified centered");
        assert!(saw_shell);
        assert_eq!(unified_cfg.bar.workspaces_position(), BarWorkspacesPosition::Center);
        assert_eq!(unified_cfg.bar.left, vec![BarModule::Tray, BarModule::Title]);
        assert_eq!(unified_cfg.bar.center.len(), 2);

        let unified_left = apply_unified_shell_patch_to_str(
            &unified_centered,
            &ShellSettingsPatch {
                bar_workspaces_position: Some(BarWorkspacesPosition::Left),
                ..Default::default()
            },
        )
        .expect("unified left");
        let (unified_left_cfg, _) = parse_unified_kdl(&unified_left).expect("parse unified left");
        assert_eq!(unified_left_cfg.bar.workspaces_position(), BarWorkspacesPosition::Left);
        assert_eq!(unified_left_cfg.bar.left, BarConfig::default().left);
        assert_eq!(unified_left_cfg.bar.center, vec![BarModule::Media]);
    }

    #[test]
    fn bar_workspaces_position_preserves_custom_workspaces_properties_and_right_section() {
        // Single-line `left { tray; workspaces count=5 }` + custom `center` and `right`.
        let source = r#"bar position="top" {
    left { tray; workspaces count=5 }
    center
    right {
        clock format="%H:%M:%S"
    }
}
"#;
        let centered = apply_shell_patch_to_str(
            source,
            &ShellSettingsPatch {
                bar_workspaces_position: Some(BarWorkspacesPosition::Center),
                ..Default::default()
            },
        )
        .expect("move custom workspaces to center");
        assert!(!centered.contains("center{"), "expected space before center block: {centered}");
        let parsed_center = parse_kdl(&centered).expect("parse centered custom");
        assert_eq!(parsed_center.bar.position, BarPosition::Top);
        assert_eq!(parsed_center.bar.workspaces_position(), BarWorkspacesPosition::Center);
        assert_eq!(parsed_center.bar.left, vec![BarModule::Tray]);
        assert_eq!(
            parsed_center.bar.center,
            vec![BarModule::Workspaces {
                count: Some(5),
                preview_enabled: true,
                preview_live: true,
                card_width: 248,
            }]
        );
        assert_eq!(parsed_center.bar.right, vec![BarModule::Clock { format: "%H:%M:%S".into() }]);

        // Move back to single-line `left { tray }`: preserves `count=5` and ensures `tray` is terminated.
        let back_left = apply_shell_patch_to_str(
            &centered,
            &ShellSettingsPatch {
                bar_workspaces_position: Some(BarWorkspacesPosition::Left),
                ..Default::default()
            },
        )
        .expect("move custom workspaces back to left");
        let parsed_left = parse_kdl(&back_left).expect("parse left custom");
        assert_eq!(parsed_left.bar.workspaces_position(), BarWorkspacesPosition::Left);
        assert_eq!(
            parsed_left.bar.left,
            vec![
                BarModule::Tray,
                BarModule::Workspaces {
                    count: Some(5),
                    preview_enabled: true,
                    preview_live: true,
                    card_width: 248,
                },
            ]
        );
        assert!(parsed_left.bar.center.is_empty());

        // Semicolon-terminated `workspaces count=7; tray` inside single-line `left` emits clean
        // multi-line terminator when moved to `center`.
        let semi_source = "bar {\n    left { workspaces count=7; tray }\n}\n";
        let semi_centered = apply_shell_patch_to_str(
            semi_source,
            &ShellSettingsPatch {
                bar_workspaces_position: Some(BarWorkspacesPosition::Center),
                ..Default::default()
            },
        )
        .expect("move semicolon workspaces");
        assert!(
            !semi_centered.contains("count=7;"),
            "moved workspaces should not keep trailing semicolon: {semi_centered}"
        );
        let parsed_semi = parse_kdl(&semi_centered).expect("parse semi centered");
        assert_eq!(parsed_semi.bar.workspaces_position(), BarWorkspacesPosition::Center);
        assert!(matches!(
            parsed_semi.bar.center.first(),
            Some(BarModule::Workspaces { count: Some(7), .. })
        ));
    }

    #[test]
    fn bar_workspaces_position_handles_positional_shorthand_sections() {
        let source = r#"bar {
    left "tray" "workspaces" "title"
    center "media"
}
"#;
        let centered = apply_shell_patch_to_str(
            source,
            &ShellSettingsPatch {
                bar_workspaces_position: Some(BarWorkspacesPosition::Center),
                ..Default::default()
            },
        )
        .expect("positional to center");
        let parsed_center = parse_kdl(&centered).expect("parse positional center");
        assert_eq!(parsed_center.bar.workspaces_position(), BarWorkspacesPosition::Center);
        assert_eq!(parsed_center.bar.left, vec![BarModule::Tray, BarModule::Title]);
        assert_eq!(
            parsed_center.bar.center,
            vec![
                BarModule::Workspaces {
                    count: None,
                    preview_enabled: true,
                    preview_live: true,
                    card_width: 248,
                },
                BarModule::Media,
            ]
        );

        let back_left = apply_shell_patch_to_str(
            &centered,
            &ShellSettingsPatch {
                bar_workspaces_position: Some(BarWorkspacesPosition::Left),
                ..Default::default()
            },
        )
        .expect("positional back to left");
        let parsed_left = parse_kdl(&back_left).expect("parse positional left");
        assert_eq!(parsed_left.bar.workspaces_position(), BarWorkspacesPosition::Left);
        assert_eq!(parsed_left.bar.left, BarConfig::default().left);
        assert_eq!(parsed_left.bar.center, vec![BarModule::Media]);
    }
}
