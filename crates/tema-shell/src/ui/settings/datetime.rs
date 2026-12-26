use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, BoxSizing, Dimension, Display, FlexDirection, LengthPercentage, Size, Style,
};

use crate::{
    config::{BarConfig, BarModule, ThemeConfig},
    system::DateTimeState,
    ui::layout::{fade_rgba, HitId, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        card_row, grouped_card, growing_column, icon_badge, icon_leading, mono_text_node,
        rounded_style, row_with_control, section_group, section_header_row, segmented_pills,
        select_row, setting_header, text_node, toggle_switch, uniform_padding,
    },
    DropdownId, DropdownOption, DropdownRegistry, HoverTarget, SettingsAction,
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
    open_dropdown: Option<DropdownId>,
    dropdowns: &mut DropdownRegistry,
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
        let row = card_row(
            vec![
                icon_leading(
                    icon_badge("\u{f0954}", theme, dt.available && dt.ntp, s, border_w),
                    growing_column(
                        vec![setting_header(
                            theme,
                            "Automatic Time (NTP)",
                            Some("Synchronize system clock automatically via systemd-timedated"),
                            s,
                        )],
                        0.0,
                    ),
                    s,
                ),
                ntp_toggle,
            ],
            s,
        );
        cards.push(grouped_card(theme, vec![row], s, border_w));
    } else {
        let row = card_row(
            vec![icon_leading(
                icon_badge("\u{f0954}", theme, false, s, border_w),
                growing_column(
                    vec![setting_header(
                        theme,
                        "Automatic Time (NTP)",
                        Some("systemd-timedated (org.freedesktop.timedate1) is unavailable."),
                        s,
                    )],
                    0.0,
                ),
                s,
            )],
            s,
        );
        cards.push(grouped_card(theme, vec![row], s, border_w));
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
    let clock_row = card_row(
        vec![row_with_control(theme, "Bar Clock", Some(&clock_subtitle), format_pills, s)],
        s,
    );
    cards.push(section_group(
        section_header_row(theme, "Clock Format", None, s),
        grouped_card(theme, vec![clock_row], s, border_w),
        s,
    ));

    if dt.available {
        let tz_trailing = if dt.timezone.is_empty() {
            text_node("Not set", theme, 11.5 * s, false, theme.muted)
        } else {
            mono_text_node(&dt.timezone, theme, 11.5 * s, false, theme.muted)
        };
        let current_tz =
            if dt.timezone.is_empty() { "Not set".to_string() } else { dt.timezone.clone() };
        let mut tz_options: Vec<DropdownOption> = COMMON_TIMEZONES
            .iter()
            .map(|&tz| DropdownOption {
                label: tz.to_string(),
                subtitle: None,
                selected: dt.timezone == tz,
                action: SettingsAction::SetTimezone(tz.to_string()),
            })
            .collect();

        if !dt.timezone.is_empty() && !COMMON_TIMEZONES.contains(&dt.timezone.as_str()) {
            tz_options.push(DropdownOption {
                label: dt.timezone.clone(),
                subtitle: None,
                selected: true,
                action: SettingsAction::SetTimezone(dt.timezone.clone()),
            });
        }

        let tz_row = select_row(
            "Time Zone",
            None,
            &current_tz,
            DropdownId::Timezone,
            tz_options,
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
            section_header_row(theme, "Time Zone", Some(tz_trailing), s),
            grouped_card(theme, vec![tz_row], s, border_w),
            s,
        ));
    }

    cards
}
