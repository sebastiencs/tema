use std::collections::HashMap;

use crate::{
    battery::{BatteryState, BatteryStatus},
    config::ThemeConfig,
    ddc::{DdcSnapshot, DDC_PERMISSION_HINT},
    settings::kdl_edit::CompositorSettings,
    system::{format_duration_hm, BrightnessState, PowerProfileState},
    ui::layout::{fade_rgba, HitId, UiNode},
};

use super::{
    widgets::{
        card_row, grouped_card, growing_column, icon_badge, icon_leading, row_with_control,
        section_group, section_header_row, segmented_pills, setting_header, slider_block,
        status_pill, text_node,
    },
    HoverTarget, SettingsAction, SettingsSlider, MAX_DDC_SLIDERS,
};

#[allow(clippy::too_many_arguments)]
pub(super) fn build_power_page(
    theme: &ThemeConfig,
    battery: &BatteryState,
    brightness: &BrightnessState,
    ddc: &DdcSnapshot,
    power_profile: &PowerProfileState,
    compositor_settings: &CompositorSettings,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    let mut cards = Vec::new();
    let mut hw_rows = Vec::new();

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
        hw_rows.push(card_row(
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
        hw_rows.push(card_row(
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
        hw_rows.push(card_row(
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
        hw_rows.push(card_row(vec![text_node(hint, theme, 11.5 * s, false, theme.muted)], s));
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
            hw_rows.push(card_row(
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
            hw_rows.push(card_row(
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

    if hw_rows.is_empty() {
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
        cards.push(grouped_card(theme, hw_rows, s, border_w));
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

    cards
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
