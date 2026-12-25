use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, BoxSizing, Dimension, Display, FlexDirection, FlexWrap, LengthPercentage,
    Size, Style,
};

use crate::{
    config::{BarConfig, BarModule, ThemeConfig},
    system::DateTimeState,
    ui::layout::{fade_rgba, HitId, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        pill_button, rounded_style, segmented_pills, setting_card, setting_header,
        setting_row_card, text_node, toggle_switch, uniform_padding,
    },
    HoverTarget, SettingsAction,
};

const COMMON_TIMEZONES: [&str; 6] = [
    "UTC",
    "Europe/Paris",
    "Europe/London",
    "America/New_York",
    "America/Los_Angeles",
    "Asia/Tokyo",
];

fn find_clock_in_modules(modules: &[BarModule]) -> Option<&str> {
    for module in modules {
        match module {
            BarModule::Clock { format } => return Some(format.as_str()),
            BarModule::Pill { children, .. } => {
                if let Some(fmt) = find_clock_in_modules(children) {
                    return Some(fmt);
                }
            }
            _ => {}
        }
    }
    None
}

/// Recursively locate the first `BarModule::Clock` in `bar.left`, `bar.center`, or `bar.right`
/// (including nested `BarModule::Pill` containers) and return its configured `strftime` format.
pub fn find_bar_clock_format(bar: &BarConfig) -> Option<&str> {
    find_clock_in_modules(&bar.left)
        .or_else(|| find_clock_in_modules(&bar.center))
        .or_else(|| find_clock_in_modules(&bar.right))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_datetime_page(
    theme: &ThemeConfig,
    bar: &BarConfig,
    dt: &DateTimeState,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    let mut cards = Vec::new();

    if dt.available {
        let ntp_toggle = toggle_switch(
            theme,
            dt.ntp,
            SettingsAction::SetNtp(!dt.ntp),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        );
        cards.push(setting_row_card(
            theme,
            "Automatic Time (NTP)",
            Some("Synchronize system clock automatically via systemd-timedated"),
            ntp_toggle,
            s,
            border_w,
        ));
    } else {
        cards.push(setting_card(
            theme,
            vec![setting_header(
                theme,
                "Automatic Time (NTP)",
                Some("systemd-timedated (org.freedesktop.timedate1) is unavailable."),
                s,
            )],
            s,
            border_w,
        ));
    }

    if let Some(err) = dt.last_error.as_deref().filter(|e| !e.is_empty()) {
        cards.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                box_sizing: BoxSizing::BorderBox,
                size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                padding: uniform_padding(14.0 * s),
                border: uniform_padding(border_w),
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(4.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                fade_rgba(theme.danger, 0.14),
                10.0 * s,
                border_w,
                fade_rgba(theme.danger, 0.65),
            )),
            hit_id: None,
            content: UiContent::Container(vec![
                text_node("Date & Time Error", theme, 12.0 * s, true, theme.danger),
                text_node(err, theme, 11.5 * s, false, theme.text),
            ]),
        });
    }

    let current_fmt = find_bar_clock_format(bar).unwrap_or("%H:%M");
    let format_pills = segmented_pills(
        theme,
        &[
            (
                "24-Hour",
                current_fmt == "%H:%M",
                SettingsAction::SetBarClockFormat("%H:%M".to_string()),
            ),
            (
                "12-Hour",
                current_fmt == "%I:%M %p",
                SettingsAction::SetBarClockFormat("%I:%M %p".to_string()),
            ),
        ],
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let clock_subtitle = if current_fmt != "%H:%M" && current_fmt != "%I:%M %p" {
        format!("Custom: {current_fmt}")
    } else {
        "Clock format displayed in the bar".to_string()
    };
    cards.push(setting_row_card(
        theme,
        "Clock Format",
        Some(&clock_subtitle),
        format_pills,
        s,
        border_w,
    ));

    if dt.available {
        let tz_subtitle = if dt.timezone.is_empty() { "Not set" } else { dt.timezone.as_str() };
        let mut tz_pills: Vec<UiNode> = COMMON_TIMEZONES
            .iter()
            .map(|&tz| {
                pill_button(
                    theme,
                    tz,
                    dt.timezone == tz,
                    Some(SettingsAction::SetTimezone(tz.to_string())),
                    hovered,
                    s,
                    border_w,
                    next_hit_id,
                    hits,
                )
            })
            .collect();

        if !dt.timezone.is_empty() && !COMMON_TIMEZONES.contains(&dt.timezone.as_str()) {
            tz_pills.push(pill_button(
                theme,
                &dt.timezone,
                true,
                Some(SettingsAction::SetTimezone(dt.timezone.clone())),
                hovered,
                s,
                border_w,
                next_hit_id,
                hits,
            ));
        }

        let tz_group = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                flex_wrap: FlexWrap::Wrap,
                size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                gap: Size {
                    width: LengthPercentage::length(8.0 * s),
                    height: LengthPercentage::length(8.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(tz_pills),
        };

        cards.push(setting_card(
            theme,
            vec![setting_header(theme, "Time Zone", Some(tz_subtitle), s), tz_group],
            s,
            border_w,
        ));
    }

    cards
}
