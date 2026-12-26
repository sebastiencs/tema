use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    config::{
        BarConfig, BarModule, GeoCoord, Rgba, TemperatureUnit, ThemeConfig, WeatherConfig,
        WindSpeedUnit,
    },
    system::DateTimeState,
    ui::{
        layout::{fade_rgba, HitId, UiBackground, UiContent, UiNode},
        text_input::TextInput,
    },
    weather::GeoSearchResult,
};

use super::{
    widgets::{
        alloc_hit, card_row, ghost_button, grouped_card, growing_column, icon_badge, icon_leading,
        is_action_hovered, mono_text_node, pill_button, rounded_style, row_with_control,
        section_group, section_header_row, segmented_pills, select_row, setting_header, text_node,
        toggle_switch, uniform_padding, zero_rgba,
    },
    DropdownId, DropdownOption, DropdownRegistry, HoverTarget, SettingsAction, FIRST_MODAL_HIT_ID,
    HIT_MODAL_BACKDROP, HIT_MODAL_CARD,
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
    weather_cfg: &WeatherConfig,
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

    let enable_toggle = toggle_switch(
        theme,
        weather_cfg.enabled,
        SettingsAction::SetWeatherEnabled(!weather_cfg.enabled),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let enable_row = card_row(
        vec![row_with_control(
            theme,
            "Enable weather in clock popover",
            Some("Show current conditions and 3-day forecast below the calendar"),
            enable_toggle,
            s,
        )],
        s,
    );

    let show_in_bar_toggle = toggle_switch(
        theme,
        weather_cfg.show_in_bar,
        SettingsAction::SetWeatherShowInBar(!weather_cfg.show_in_bar),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let show_in_bar_row = card_row(
        vec![row_with_control(
            theme,
            "Show compact weather in bar",
            Some("Display weather icon and temperature next to the bar clock"),
            show_in_bar_toggle,
            s,
        )],
        s,
    );

    let auto_location_toggle = toggle_switch(
        theme,
        weather_cfg.auto_location,
        SettingsAction::SetWeatherAutoLocation(!weather_cfg.auto_location),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let auto_location_row = card_row(
        vec![row_with_control(
            theme,
            "Automatic location (GeoClue2)",
            Some("Use system location service when no manual city is set"),
            auto_location_toggle,
            s,
        )],
        s,
    );

    let has_manual_location = weather_cfg.location.is_some()
        || weather_cfg
            .location_name
            .as_deref()
            .is_some_and(|name| !name.trim().is_empty());
    let location_display = weather_cfg
        .location_name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or("Not set");
    let choose_city_btn = ghost_button(
        theme,
        "Choose City...",
        false,
        Some(SettingsAction::OpenWeatherLocationModal),
        hovered,
        s,
        next_hit_id,
        hits,
    );
    let location_controls = if has_manual_location {
        let clear_city_btn = ghost_button(
            theme,
            "Clear",
            false,
            Some(SettingsAction::ClearWeatherLocation),
            hovered,
            s,
            next_hit_id,
            hits,
        );
        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                gap: Size {
                    width: LengthPercentage::length(8.0 * s),
                    height: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![clear_city_btn, choose_city_btn]),
        }
    } else {
        choose_city_btn
    };
    let location_row = card_row(
        vec![row_with_control(theme, "Location", Some(location_display), location_controls, s)],
        s,
    );

    let temp_pills = segmented_pills(
        theme,
        &[
            (
                "°C",
                weather_cfg.temperature_unit == TemperatureUnit::Celsius,
                SettingsAction::SetWeatherTempUnit(TemperatureUnit::Celsius),
            ),
            (
                "°F",
                weather_cfg.temperature_unit == TemperatureUnit::Fahrenheit,
                SettingsAction::SetWeatherTempUnit(TemperatureUnit::Fahrenheit),
            ),
        ],
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let temp_unit_row = card_row(
        vec![row_with_control(
            theme,
            "Temperature unit",
            Some("Unit used in bar badge and calendar popover"),
            temp_pills,
            s,
        )],
        s,
    );

    let wind_pills = segmented_pills(
        theme,
        &[
            (
                "km/h",
                weather_cfg.wind_unit == WindSpeedUnit::Kmh,
                SettingsAction::SetWeatherWindUnit(WindSpeedUnit::Kmh),
            ),
            (
                "mph",
                weather_cfg.wind_unit == WindSpeedUnit::Mph,
                SettingsAction::SetWeatherWindUnit(WindSpeedUnit::Mph),
            ),
        ],
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let wind_unit_row = card_row(
        vec![row_with_control(
            theme,
            "Wind speed unit",
            Some("Unit used for wind forecasts"),
            wind_pills,
            s,
        )],
        s,
    );

    cards.push(section_group(
        section_header_row(theme, "Weather", None, s),
        grouped_card(
            theme,
            vec![
                enable_row,
                show_in_bar_row,
                auto_location_row,
                location_row,
                temp_unit_row,
                wind_unit_row,
            ],
            s,
            border_w,
        ),
        s,
    ));

    cards
}

fn format_geo_result_name(item: &GeoSearchResult) -> String {
    match item
        .country
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(country) => format!("{}, {country}", item.name),
        None => item.name.clone(),
    }
}

fn format_geo_result_subtitle(item: &GeoSearchResult) -> String {
    let mut parts = Vec::new();
    if let Some(admin1) = item
        .admin1
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(admin1.to_string());
    }
    if let Some(country) = item
        .country
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(country.to_string());
    }
    parts.push(format!("{:.2}°, {:.2}°", item.latitude, item.longitude));
    parts.join(" · ")
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_weather_location_modal(
    theme: &ThemeConfig,
    query: &TextInput,
    results: &[GeoSearchResult],
    searching: bool,
    error: Option<&str>,
    hovered: Option<&HoverTarget>,
    w: f32,
    h: f32,
    s: f32,
    border_w: f32,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    hits.insert(HIT_MODAL_BACKDROP, SettingsAction::CancelModal);
    let mut next_hit_id = FIRST_MODAL_HIT_ID;

    let (display_text, text_color) = if query.is_empty() {
        ("Search city (e.g. Paris, Tokyo)...".to_string(), theme.muted)
    } else {
        let (before, after) = query.split_at_cursor();
        (format!("{before}|{after}"), theme.text)
    };

    let input_box = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            min_size: Size {
                width: LengthPercentageAuto::length(0.0),
                height: LengthPercentageAuto::auto(),
            },
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(38.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(12.0 * s),
                right: LengthPercentage::length(12.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.background,
            8.0 * s,
            border_w,
            theme.highlight,
        )),
        hit_id: None,
        content: UiContent::Container(vec![text_node(
            display_text,
            theme,
            12.5 * s,
            false,
            text_color,
        )]),
    };

    let can_search = !searching && !query.text().trim().is_empty();
    let search_btn = pill_button(
        theme,
        if searching { "Searching..." } else { "Search" },
        can_search,
        (!searching).then_some(SettingsAction::SearchWeatherLocation),
        hovered,
        s,
        border_w,
        &mut next_hit_id,
        hits,
    );

    let input_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![input_box, search_btn]),
    };

    let mut card_children = vec![
        setting_header(
            theme,
            "Choose Weather Location",
            Some("Search for a city using Open-Meteo Geocoding"),
            s,
        ),
        input_row,
    ];

    if searching {
        card_children.push(text_node(
            "Searching Open-Meteo...",
            theme,
            12.0 * s,
            false,
            theme.muted,
        ));
    } else if let Some(err) = error {
        card_children.push(text_node(err, theme, 11.5 * s, false, theme.danger));
    }

    if !results.is_empty() {
        let mut result_rows = Vec::with_capacity(results.len());
        for item in results {
            let Some(coord) = GeoCoord::from_degrees(item.latitude, item.longitude) else {
                continue;
            };
            let action = SettingsAction::SelectWeatherLocation {
                name: format_geo_result_name(item),
                lat_e4: coord.lat_e4,
                lon_e4: coord.lon_e4,
            };
            let is_hovered = is_action_hovered(hovered, &action);
            let hit_id = alloc_hit(&mut next_hit_id, hits, action);
            let fill = if is_hovered { fade_rgba(theme.highlight, 0.16) } else { theme.background };
            let border_color =
                if is_hovered { theme.highlight } else { fade_rgba(theme.text, 0.08) };
            let subtitle = format_geo_result_subtitle(item);
            result_rows.push(UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    box_sizing: BoxSizing::BorderBox,
                    size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                    padding: taffy::Rect {
                        left: LengthPercentage::length(12.0 * s),
                        right: LengthPercentage::length(12.0 * s),
                        top: LengthPercentage::length(8.0 * s),
                        bottom: LengthPercentage::length(8.0 * s),
                    },
                    border: uniform_padding(border_w),
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    fill,
                    8.0 * s,
                    border_w,
                    border_color,
                )),
                hit_id: Some(hit_id),
                content: UiContent::Container(vec![setting_header(
                    theme,
                    &item.name,
                    Some(&subtitle),
                    s,
                )]),
            });
        }

        if !result_rows.is_empty() {
            card_children.push(UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Column,
                    size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                    gap: Size {
                        width: LengthPercentage::ZERO,
                        height: LengthPercentage::length(6.0 * s),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(result_rows),
            });
        }
    }

    let cancel_btn = pill_button(
        theme,
        "Cancel",
        false,
        Some(SettingsAction::CancelModal),
        hovered,
        s,
        border_w,
        &mut next_hit_id,
        hits,
    );
    let footer_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::FLEX_END,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![cancel_btn]),
    };
    card_children.push(footer_row);

    let card = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(440.0 * s),
                height: Dimension::auto(),
            },
            padding: uniform_padding(20.0 * s),
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(12.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            14.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: Some(HIT_MODAL_CARD),
        content: UiContent::Container(card_children),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            size: Size { width: Dimension::length(w), height: Dimension::length(h) },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(Rgba::rgb(0x07, 0x0A, 0x10), 0.62),
            0.0,
            0.0,
            zero_rgba(),
        )),
        hit_id: Some(HIT_MODAL_BACKDROP),
        content: UiContent::Container(vec![card]),
    }
}
