use std::collections::HashMap;

use crate::{
    battery::{BatteryState, BatteryStatus},
    config::{CriticalBatteryAction, LidCloseAction, PowerConfig, ThemeConfig},
    ddc::{DdcSnapshot, DDC_PERMISSION_HINT},
    settings::kdl_edit::CompositorSettings,
    system::{
        format_duration_hm, BrightnessState, PowerCapabilities, PowerProfileState, UpowerRootState,
    },
    ui::layout::{fade_rgba, HitId, UiNode},
};

use super::{
    widgets::{
        card_row, grouped_card, growing_column, icon_badge, icon_leading, row_with_control,
        section_group, section_header_row, segmented_pills, select_row, setting_header,
        slider_block, status_pill, text_node, toggle_switch,
    },
    DropdownId, DropdownOption, DropdownRegistry, HoverTarget, SettingsAction, SettingsSlider,
    MAX_DDC_SLIDERS,
};

#[allow(clippy::too_many_arguments)]
pub(super) fn build_power_page(
    theme: &ThemeConfig,
    battery: &BatteryState,
    brightness: &BrightnessState,
    ddc: &DdcSnapshot,
    power_profile: &PowerProfileState,
    compositor_settings: &CompositorSettings,
    power_cfg: &PowerConfig,
    upower_root: &UpowerRootState,
    power_caps: PowerCapabilities,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    open_dropdown: Option<DropdownId>,
    dropdowns: &mut DropdownRegistry,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    let mut cards = Vec::new();
    let mut brightness_rows = Vec::new();
    let mut power_rows = Vec::new();

    if battery.is_present {
        let pct = battery.percentage.round().clamp(0.0, 100.0) as u8;
        let subtitle = match battery.status {
            BatteryStatus::Charging => match format_duration_hm(battery.time_to_full_secs) {
                Some(t) => format!("Charging · {t} until full"),
                None => "Charging".to_string(),
            },
            BatteryStatus::Discharging => match format_duration_hm(battery.time_to_empty_secs) {
                Some(t) => format!("Discharging · {t} remaining"),
                None => "Discharging".to_string(),
            },
            BatteryStatus::Full => "Full".to_string(),
            BatteryStatus::Unknown => "Status unknown".to_string(),
        };
        let pct_pill = status_pill(
            theme,
            &format!("{pct}%"),
            theme.highlight,
            fade_rgba(theme.highlight, 0.14),
            fade_rgba(theme.highlight, 0.35),
            s,
            border_w,
        );
        power_rows.push(card_row(
            vec![
                icon_leading(
                    icon_badge("\u{f0079}", theme, true, s, border_w),
                    growing_column(vec![setting_header(theme, "Battery", Some(&subtitle), s)], 0.0),
                    s,
                ),
                pct_pill,
            ],
            s,
        ));
    }

    if let Some(device) = brightness.device.as_deref() {
        let pct = brightness.percent();
        let ratio = ((pct.clamp(5, 100) as f32 - 5.0) / 95.0).clamp(0.0, 1.0);
        brightness_rows.push(card_row(
            vec![icon_leading(
                icon_badge("\u{f00e0}", theme, true, s, border_w),
                growing_column(
                    vec![slider_block(
                        theme,
                        "Display Brightness",
                        Some(&format!("Backlight: {device} (5%–100%)")),
                        format!("{pct}%"),
                        SettingsSlider::Brightness,
                        ratio,
                        hovered,
                        s,
                        border_w,
                    )],
                    0.0,
                ),
                s,
            )],
            s,
        ));
    }

    for (idx, display) in ddc.displays.iter().take(MAX_DDC_SLIDERS).enumerate() {
        let pct = display.percent.min(100);
        let ratio = (pct as f32 / 100.0).clamp(0.0, 1.0);
        brightness_rows.push(card_row(
            vec![icon_leading(
                icon_badge("\u{f00e0}", theme, true, s, border_w),
                growing_column(
                    vec![slider_block(
                        theme,
                        &display.label,
                        Some(&format!("DDC/CI · {} (0%–100%)", display.connector)),
                        format!("{pct}%"),
                        SettingsSlider::DdcBrightness(idx),
                        ratio,
                        hovered,
                        s,
                        border_w,
                    )],
                    0.0,
                ),
                s,
            )],
            s,
        ));
    }

    if ddc.permission_denied {
        let hint = ddc
            .permission_hint
            .as_deref()
            .unwrap_or(DDC_PERMISSION_HINT);
        brightness_rows
            .push(card_row(vec![text_node(hint, theme, 11.5 * s, false, theme.muted)], s));
    }

    if power_profile.available {
        let options: Vec<(&str, bool, SettingsAction)> = power_profile
            .profiles
            .iter()
            .map(|p| {
                let label = match p.as_str() {
                    "power-saver" => "Power Saver",
                    "balanced" => "Balanced",
                    "performance" => "Performance",
                    other => other,
                };
                (label, power_profile.active == *p, SettingsAction::SetPowerProfile(p.clone()))
            })
            .collect();
        if options.is_empty() {
            power_rows.push(card_row(
                vec![icon_leading(
                    icon_badge("\u{f0079}", theme, false, s, border_w),
                    growing_column(
                        vec![setting_header(
                            theme,
                            "Power Profile",
                            Some("No power profiles reported by power-profiles-daemon."),
                            s,
                        )],
                        0.0,
                    ),
                    s,
                )],
                s,
            ));
        } else {
            let pills = segmented_pills(theme, &options, hovered, s, border_w, next_hit_id, hits);
            power_rows.push(card_row(
                vec![
                    icon_leading(
                        icon_badge("\u{f0079}", theme, true, s, border_w),
                        growing_column(
                            vec![setting_header(
                                theme,
                                "Power Profile",
                                Some("System performance and energy efficiency mode"),
                                s,
                            )],
                            0.0,
                        ),
                        s,
                    ),
                    pills,
                ],
                s,
            ));
        }
    }

    if brightness_rows.is_empty() && power_rows.is_empty() {
        let row = card_row(
            vec![icon_leading(
                icon_badge("\u{f0079}", theme, false, s, border_w),
                growing_column(
                    vec![setting_header(
                        theme,
                        "Power & Brightness",
                        Some("No battery, backlight, or power profile controls detected."),
                        s,
                    )],
                    0.0,
                ),
                s,
            )],
            s,
        );
        cards.push(grouped_card(theme, vec![row], s, border_w));
    } else {
        if !brightness_rows.is_empty() {
            cards.push(section_header_row(theme, "Display Brightness", None, s));
            cards.push(grouped_card(theme, brightness_rows, s, border_w));
        }
        if !power_rows.is_empty() {
            cards.push(section_header_row(theme, "System Power", None, s));
            cards.push(grouped_card(theme, power_rows, s, border_w));
        }
    }

    let screen_blank_row = idle_timeout_row(
        theme,
        "Screen Blank",
        "Turn off monitors after inactivity",
        compositor_settings.idle_screen_blank_secs,
        &[
            ("Never", None),
            ("2m", Some(120)),
            ("5m", Some(300)),
            ("10m", Some(600)),
            ("15m", Some(900)),
        ],
        SettingsAction::SetIdleScreenBlank,
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let lock_row = idle_timeout_row(
        theme,
        "Auto-Lock",
        "Lock session after inactivity",
        compositor_settings.idle_lock_secs,
        &[
            ("Never", None),
            ("5m", Some(300)),
            ("10m", Some(600)),
            ("15m", Some(900)),
            ("30m", Some(1800)),
        ],
        SettingsAction::SetIdleLock,
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let suspend_row = idle_timeout_row(
        theme,
        "Auto-Suspend",
        "Suspend system after inactivity",
        compositor_settings.idle_suspend_secs,
        &[("Never", None), ("15m", Some(900)), ("30m", Some(1800)), ("60m", Some(3600))],
        SettingsAction::SetIdleSuspend,
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );

    cards.push(section_group(
        section_header_row(theme, "Idle & Sleep", None, s),
        grouped_card(theme, vec![screen_blank_row, lock_row, suspend_row], s, border_w),
        s,
    ));

    let mut lid_rows = Vec::new();
    if upower_root.lid_is_present || battery.is_present {
        lid_rows.push(select_row(
            "Lid close (on AC)",
            Some("Action when closing the laptop lid on AC power"),
            lid_close_label(power_cfg.lid_close_ac),
            DropdownId::PowerLidCloseAc,
            lid_close_options(
                power_cfg.lid_close_ac,
                false,
                power_caps,
                SettingsAction::SetPowerLidCloseAc,
            ),
            open_dropdown,
            hovered,
            theme,
            s,
            border_w,
            next_hit_id,
            hits,
            dropdowns,
        ));
        lid_rows.push(select_row(
            "Lid close (on battery)",
            Some("Action when closing the laptop lid on battery"),
            lid_close_label(power_cfg.lid_close_battery),
            DropdownId::PowerLidCloseBattery,
            lid_close_options(
                power_cfg.lid_close_battery,
                true,
                power_caps,
                SettingsAction::SetPowerLidCloseBattery,
            ),
            open_dropdown,
            hovered,
            theme,
            s,
            border_w,
            next_hit_id,
            hits,
            dropdowns,
        ));
        let docked_toggle = toggle_switch(
            theme,
            power_cfg.ignore_lid_when_docked,
            SettingsAction::SetPowerIgnoreLidWhenDocked(!power_cfg.ignore_lid_when_docked),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        );
        lid_rows.push(card_row(
            vec![row_with_control(
                theme,
                "Ignore lid when external monitor connected",
                Some("Keep system awake when docked with an external display"),
                docked_toggle,
                s,
            )],
            s,
        ));
    }
    let lock_suspend_toggle = toggle_switch(
        theme,
        power_cfg.lock_before_suspend,
        SettingsAction::SetPowerLockBeforeSuspend(!power_cfg.lock_before_suspend),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    lid_rows.push(card_row(
        vec![row_with_control(
            theme,
            "Lock screen before suspend",
            Some("Lock the session before suspending or hibernating"),
            lock_suspend_toggle,
            s,
        )],
        s,
    ));
    cards.push(section_group(
        section_header_row(theme, "Lid & Suspend", None, s),
        grouped_card(theme, lid_rows, s, border_w),
        s,
    ));

    if battery.is_present {
        let low_row = battery_threshold_row(
            theme,
            "Low battery warning",
            "Notify when battery drops to this level",
            power_cfg.low_battery_percent,
            &[("15%", 15), ("20%", 20), ("25%", 25), ("30%", 30)],
            |v| v > power_cfg.critical_battery_percent,
            SettingsAction::SetPowerLowBatteryPct,
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        );
        let critical_row = battery_threshold_row(
            theme,
            "Critical battery warning",
            "Show an urgent warning when battery reaches this level",
            power_cfg.critical_battery_percent,
            &[("8%", 8), ("10%", 10), ("12%", 12), ("15%", 15)],
            |v| v < power_cfg.low_battery_percent && v > power_cfg.critical_action_percent,
            SettingsAction::SetPowerCriticalBatteryPct,
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        );
        let action_pct_row = battery_threshold_row(
            theme,
            "Critical action threshold",
            "Start automatic power action countdown at this level",
            power_cfg.critical_action_percent,
            &[("3%", 3), ("5%", 5), ("7%", 7)],
            |v| v < power_cfg.critical_battery_percent,
            SettingsAction::SetPowerCriticalActionPct,
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        );
        let mut critical_actions =
            vec![CriticalBatteryAction::Ignore, CriticalBatteryAction::Suspend];
        if power_caps.can_hibernate {
            critical_actions.push(CriticalBatteryAction::Hibernate);
        }
        if power_caps.can_hybrid_sleep {
            critical_actions.push(CriticalBatteryAction::HybridSleep);
        }
        critical_actions.push(CriticalBatteryAction::PowerOff);
        let critical_options = critical_actions
            .into_iter()
            .map(|action| DropdownOption {
                label: critical_battery_action_label(action).to_string(),
                subtitle: None,
                selected: power_cfg.critical_battery_action == action,
                action: SettingsAction::SetPowerCriticalBatteryAction(action),
            })
            .collect();
        let critical_action_row = select_row(
            "Critical battery action",
            Some("Action taken after countdown at the critical threshold"),
            critical_battery_action_label(power_cfg.critical_battery_action),
            DropdownId::PowerCriticalBatteryAction,
            critical_options,
            open_dropdown,
            hovered,
            theme,
            s,
            border_w,
            next_hit_id,
            hits,
            dropdowns,
        );
        cards.push(section_group(
            section_header_row(theme, "Battery Alerts", None, s),
            grouped_card(
                theme,
                vec![low_row, critical_row, action_pct_row, critical_action_row],
                s,
                border_w,
            ),
            s,
        ));
    }

    cards
}

fn lid_close_label(action: LidCloseAction) -> &'static str {
    match action {
        LidCloseAction::Ignore => "Ignore",
        LidCloseAction::Lock => "Lock",
        LidCloseAction::PowerOffOutputs => "Power off displays",
        LidCloseAction::Suspend => "Suspend",
        LidCloseAction::Hibernate => "Hibernate",
        LidCloseAction::HybridSleep => "Hybrid sleep",
    }
}

fn lid_close_options(
    current: LidCloseAction,
    allow_hibernate_states: bool,
    power_caps: PowerCapabilities,
    make_action: impl Fn(LidCloseAction) -> SettingsAction,
) -> Vec<DropdownOption> {
    let mut actions = vec![
        LidCloseAction::Ignore,
        LidCloseAction::Lock,
        LidCloseAction::PowerOffOutputs,
        LidCloseAction::Suspend,
    ];
    if allow_hibernate_states {
        if power_caps.can_hibernate {
            actions.push(LidCloseAction::Hibernate);
        }
        if power_caps.can_hybrid_sleep {
            actions.push(LidCloseAction::HybridSleep);
        }
    }
    actions
        .into_iter()
        .map(|action| DropdownOption {
            label: lid_close_label(action).to_string(),
            subtitle: None,
            selected: current == action,
            action: make_action(action),
        })
        .collect()
}

fn critical_battery_action_label(action: CriticalBatteryAction) -> &'static str {
    match action {
        CriticalBatteryAction::Ignore => "Ignore",
        CriticalBatteryAction::Suspend => "Suspend",
        CriticalBatteryAction::Hibernate => "Hibernate",
        CriticalBatteryAction::HybridSleep => "Hybrid sleep",
        CriticalBatteryAction::PowerOff => "Power off",
    }
}

#[allow(clippy::too_many_arguments)]
fn battery_threshold_row(
    theme: &ThemeConfig,
    title: &str,
    default_subtitle: &str,
    current: u8,
    presets: &[(&str, u8)],
    filter: impl Fn(u8) -> bool,
    make_action: impl Fn(u8) -> SettingsAction,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let filtered: Vec<(&str, u8)> = presets
        .iter()
        .copied()
        .filter(|(_, val)| filter(*val))
        .collect();
    let custom_sub =
        (!filtered.iter().any(|(_, val)| *val == current)).then(|| format!("Custom: {current}%"));
    let subtitle = custom_sub.as_deref().unwrap_or(default_subtitle);
    let options: Vec<(&str, bool, SettingsAction)> = filtered
        .iter()
        .map(|(label, val)| (*label, current == *val, make_action(*val)))
        .collect();
    let pills = segmented_pills(theme, &options, hovered, s, border_w, next_hit_id, hits);
    card_row(vec![row_with_control(theme, title, Some(subtitle), pills, s)], s)
}

#[allow(clippy::too_many_arguments)]
fn idle_timeout_row(
    theme: &ThemeConfig,
    title: &str,
    default_subtitle: &str,
    current: Option<u64>,
    presets: &[(&str, Option<u64>)],
    make_action: impl Fn(Option<u64>) -> SettingsAction,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let custom_sub = current.and_then(|secs| {
        (!presets.iter().any(|(_, preset)| *preset == Some(secs)))
            .then(|| format!("Custom: {secs}s"))
    });
    let subtitle = custom_sub.as_deref().unwrap_or(default_subtitle);
    let options: Vec<(&str, bool, SettingsAction)> = presets
        .iter()
        .map(|(label, val)| (*label, current == *val, make_action(*val)))
        .collect();
    let pills = segmented_pills(theme, &options, hovered, s, border_w, next_hit_id, hits);
    card_row(vec![row_with_control(theme, title, Some(subtitle), pills, s)], s)
}
