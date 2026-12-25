use std::collections::HashMap;

use taffy::{BoxSizing, LengthPercentage, Style};

use crate::{
    battery::{BatteryState, BatteryStatus},
    config::ThemeConfig,
    system::{format_duration_hm, BrightnessState, PowerProfileState},
    ui::layout::{HitId, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        rounded_style, segmented_pills, setting_card, setting_header, setting_row_card,
        slider_card, text_node, uniform_padding,
    },
    HoverTarget, SettingsAction, SettingsSlider,
};

#[allow(clippy::too_many_arguments)]
pub(super) fn build_power_page(
    theme: &ThemeConfig,
    battery: &BatteryState,
    brightness: &BrightnessState,
    power_profile: &PowerProfileState,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    let mut cards = Vec::new();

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
        let pct_pill = UiNode {
            style: Style {
                box_sizing: BoxSizing::BorderBox,
                flex_shrink: 0.0,
                padding: taffy::Rect {
                    left: LengthPercentage::length(10.0 * s),
                    right: LengthPercentage::length(10.0 * s),
                    top: LengthPercentage::length(4.0 * s),
                    bottom: LengthPercentage::length(4.0 * s),
                },
                border: uniform_padding(border_w),
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                theme.background,
                6.0 * s,
                border_w,
                theme.accent,
            )),
            hit_id: None,
            content: UiContent::Container(vec![text_node(
                format!("{pct}%"),
                theme,
                11.5 * s,
                true,
                theme.highlight,
            )]),
        };
        cards.push(setting_row_card(theme, "Battery", Some(&subtitle), pct_pill, s, border_w));
    }

    if let Some(device) = brightness.device.as_deref() {
        let pct = brightness.percent();
        let ratio = ((pct.clamp(5, 100) as f32 - 5.0) / 95.0).clamp(0.0, 1.0);
        cards.push(slider_card(
            theme,
            "Display Brightness",
            Some(&format!("Backlight: {device} (5%–100%)")),
            format!("{pct}%"),
            SettingsSlider::Brightness,
            ratio,
            hovered,
            s,
            border_w,
        ));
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
            cards.push(setting_card(
                theme,
                vec![setting_header(
                    theme,
                    "Power Profile",
                    Some("No power profiles reported by power-profiles-daemon."),
                    s,
                )],
                s,
                border_w,
            ));
        } else {
            let pills = segmented_pills(theme, &options, hovered, s, border_w, next_hit_id, hits);
            cards.push(setting_row_card(
                theme,
                "Power Profile",
                Some("System performance and energy efficiency mode"),
                pills,
                s,
                border_w,
            ));
        }
    }

    if cards.is_empty() {
        cards.push(setting_card(
            theme,
            vec![setting_header(
                theme,
                "Power & Brightness",
                Some("No battery, backlight, or power profile controls detected."),
                s,
            )],
            s,
            border_w,
        ));
    }

    cards
}
