use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, BoxSizing, Dimension, Display, FlexDirection, LengthPercentage, Size, Style,
};

use crate::{
    config::ThemeConfig,
    dbus::{ImeFramework, LocaleState},
    ui::layout::{fade_rgba, HitId, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        card_row, grouped_card, growing_column, icon_badge, icon_leading, pill_button,
        rounded_style, section_group, section_header_row, select_row, setting_header, status_pill,
        text_node, uniform_padding,
    },
    DropdownId, DropdownOption, DropdownRegistry, HoverTarget, LocaleCategory, SettingsAction,
};

struct FormatPreset {
    label: &'static str,
    example: &'static str,
    candidates: &'static [&'static str],
}

const TIME_PRESETS: &[FormatPreset] = &[
    FormatPreset {
        label: "ISO 8601",
        example: "2026-12-27 23:45",
        candidates: &["en_DK.UTF-8", "sv_SE.UTF-8", "en_CA.UTF-8", "lt_LT.UTF-8"],
    },
    FormatPreset {
        label: "European (24h)",
        example: "27/12/2026 23:45",
        candidates: &["fr_FR.UTF-8", "en_GB.UTF-8", "es_ES.UTF-8", "it_IT.UTF-8", "nl_NL.UTF-8"],
    },
    FormatPreset {
        label: "US (12h)",
        example: "12/27/2026 11:45 PM",
        candidates: &["en_US.UTF-8"],
    },
    FormatPreset {
        label: "German (24h)",
        example: "27.12.2026 23:45",
        candidates: &["de_DE.UTF-8", "de_AT.UTF-8", "de_CH.UTF-8"],
    },
    FormatPreset {
        label: "Japanese",
        example: "2026年12月27日 23:45",
        candidates: &["ja_JP.UTF-8"],
    },
];

const NUMERIC_PRESETS: &[FormatPreset] = &[
    FormatPreset {
        label: "1,234.56",
        example: "US / UK",
        candidates: &["en_US.UTF-8", "en_GB.UTF-8", "en_CA.UTF-8", "en_AU.UTF-8"],
    },
    FormatPreset {
        label: "1 234,56",
        example: "France / ISO",
        candidates: &["fr_FR.UTF-8", "sv_SE.UTF-8", "fi_FI.UTF-8", "pl_PL.UTF-8"],
    },
    FormatPreset {
        label: "1.234,56",
        example: "Germany / Europe",
        candidates: &["de_DE.UTF-8", "es_ES.UTF-8", "it_IT.UTF-8", "nl_NL.UTF-8"],
    },
    FormatPreset {
        label: "1'234.56",
        example: "Switzerland",
        candidates: &["de_CH.UTF-8", "fr_CH.UTF-8", "it_CH.UTF-8"],
    },
];

const MONETARY_PRESETS: &[FormatPreset] = &[
    FormatPreset {
        label: "Euro (€)",
        example: "1 234,56 €",
        candidates: &[
            "fr_FR.UTF-8",
            "de_DE.UTF-8",
            "en_IE.UTF-8",
            "es_ES.UTF-8",
            "it_IT.UTF-8",
            "nl_NL.UTF-8",
        ],
    },
    FormatPreset {
        label: "US Dollar ($)",
        example: "$1,234.56",
        candidates: &["en_US.UTF-8"],
    },
    FormatPreset {
        label: "British Pound (£)",
        example: "£1,234.56",
        candidates: &["en_GB.UTF-8"],
    },
    FormatPreset {
        label: "Swiss Franc (CHF)",
        example: "CHF 1'234.56",
        candidates: &["fr_CH.UTF-8", "de_CH.UTF-8"],
    },
    FormatPreset {
        label: "Canadian Dollar (CA$)",
        example: "$1,234.56",
        candidates: &["en_CA.UTF-8", "fr_CA.UTF-8"],
    },
    FormatPreset {
        label: "Japanese Yen (¥)",
        example: "¥1,235",
        candidates: &["ja_JP.UTF-8"],
    },
    FormatPreset {
        label: "Australian Dollar (A$)",
        example: "$1,234.56",
        candidates: &["en_AU.UTF-8"],
    },
];

fn language_name(code: &str) -> Option<&'static str> {
    match code {
        "ar" => Some("Arabic"),
        "bg" => Some("Bulgarian"),
        "ca" => Some("Catalan"),
        "cs" => Some("Czech"),
        "da" => Some("Danish"),
        "de" => Some("German"),
        "el" => Some("Greek"),
        "en" => Some("English"),
        "es" => Some("Spanish"),
        "et" => Some("Estonian"),
        "eu" => Some("Basque"),
        "fa" => Some("Persian"),
        "fi" => Some("Finnish"),
        "fr" => Some("French"),
        "ga" => Some("Irish"),
        "he" => Some("Hebrew"),
        "hi" => Some("Hindi"),
        "hr" => Some("Croatian"),
        "hu" => Some("Hungarian"),
        "id" => Some("Indonesian"),
        "is" => Some("Icelandic"),
        "it" => Some("Italian"),
        "ja" => Some("Japanese"),
        "ko" => Some("Korean"),
        "lt" => Some("Lithuanian"),
        "lv" => Some("Latvian"),
        "ms" => Some("Malay"),
        "nb" | "no" => Some("Norwegian"),
        "nl" => Some("Dutch"),
        "pl" => Some("Polish"),
        "pt" => Some("Portuguese"),
        "ro" => Some("Romanian"),
        "ru" => Some("Russian"),
        "sk" => Some("Slovak"),
        "sl" => Some("Slovenian"),
        "sr" => Some("Serbian"),
        "sv" => Some("Swedish"),
        "th" => Some("Thai"),
        "tr" => Some("Turkish"),
        "uk" => Some("Ukrainian"),
        "vi" => Some("Vietnamese"),
        "zh" => Some("Chinese"),
        _ => None,
    }
}

fn region_name(code: &str) -> Option<&'static str> {
    match code {
        "AE" => Some("UAE"),
        "AR" => Some("Argentina"),
        "AT" => Some("Austria"),
        "AU" => Some("Australia"),
        "BE" => Some("Belgium"),
        "BG" => Some("Bulgaria"),
        "BR" => Some("Brazil"),
        "CA" => Some("Canada"),
        "CH" => Some("Switzerland"),
        "CL" => Some("Chile"),
        "CN" => Some("China"),
        "CO" => Some("Colombia"),
        "CZ" => Some("Czechia"),
        "DE" => Some("Germany"),
        "DK" => Some("Denmark"),
        "EE" => Some("Estonia"),
        "EG" => Some("Egypt"),
        "ES" => Some("Spain"),
        "FI" => Some("Finland"),
        "FR" => Some("France"),
        "GB" => Some("United Kingdom"),
        "GR" => Some("Greece"),
        "HK" => Some("Hong Kong"),
        "HR" => Some("Croatia"),
        "HU" => Some("Hungary"),
        "ID" => Some("Indonesia"),
        "IE" => Some("Ireland"),
        "IL" => Some("Israel"),
        "IN" => Some("India"),
        "IS" => Some("Iceland"),
        "IT" => Some("Italy"),
        "JP" => Some("Japan"),
        "KR" => Some("South Korea"),
        "LT" => Some("Lithuania"),
        "LU" => Some("Luxembourg"),
        "LV" => Some("Latvia"),
        "MX" => Some("Mexico"),
        "MY" => Some("Malaysia"),
        "NL" => Some("Netherlands"),
        "NO" => Some("Norway"),
        "NZ" => Some("New Zealand"),
        "PH" => Some("Philippines"),
        "PL" => Some("Poland"),
        "PT" => Some("Portugal"),
        "RO" => Some("Romania"),
        "RS" => Some("Serbia"),
        "RU" => Some("Russia"),
        "SA" => Some("Saudi Arabia"),
        "SE" => Some("Sweden"),
        "SG" => Some("Singapore"),
        "SI" => Some("Slovenia"),
        "SK" => Some("Slovakia"),
        "TH" => Some("Thailand"),
        "TR" => Some("Turkey"),
        "TW" => Some("Taiwan"),
        "UA" => Some("Ukraine"),
        "US" => Some("United States"),
        "VN" => Some("Vietnam"),
        "ZA" => Some("South Africa"),
        _ => None,
    }
}

fn format_locale_display_name(loc: &str) -> (String, Option<String>) {
    let trimmed = loc.trim();
    if trimmed.eq_ignore_ascii_case("C")
        || trimmed.eq_ignore_ascii_case("C.UTF-8")
        || trimmed.eq_ignore_ascii_case("POSIX")
    {
        return ("POSIX (Default)".to_string(), Some(trimmed.to_string()));
    }
    let (base_with_enc, modifier) = trimmed
        .split_once('@')
        .map_or((trimmed, None), |(b, m)| (b, Some(m)));
    let base = base_with_enc.split('.').next().unwrap_or(base_with_enc);
    let (lang_code, region_code) = base
        .split_once('_')
        .map_or((base, None), |(l, r)| (l, Some(r)));
    let Some(lang) = language_name(lang_code) else {
        return (trimmed.to_string(), None);
    };
    let mut label = match region_code.and_then(region_name) {
        Some(region) => format!("{lang} ({region})"),
        None => match region_code {
            Some(r) if !r.is_empty() => format!("{lang} ({r})"),
            _ => lang.to_string(),
        },
    };
    if let Some(m) = modifier.filter(|m| !m.is_empty()) {
        label.push_str(&format!(" [{m}]"));
    }
    (label, Some(trimmed.to_string()))
}

fn resolve_preset_locale(candidates: &[&str], available: &[String]) -> Option<String> {
    for candidate in candidates {
        if let Some(found) = available.iter().find(|l| l.eq_ignore_ascii_case(candidate)) {
            return Some(found.clone());
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn build_preset_category_row(
    title: &str,
    subtitle: &str,
    category: LocaleCategory,
    dropdown_id: DropdownId,
    current: Option<&str>,
    available_locales: &[String],
    presets: &[FormatPreset],
    open_dropdown: Option<DropdownId>,
    hovered: Option<&HoverTarget>,
    theme: &ThemeConfig,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
    dropdowns: &mut DropdownRegistry,
) -> UiNode {
    let active_val = current.map(str::trim).filter(|v| !v.is_empty());
    let mut current_label: Option<String> = None;
    let mut matched_preset = false;

    let mut options = Vec::with_capacity(presets.len() + 2);
    options.push(DropdownOption {
        label: "Same as Language".to_string(),
        subtitle: None,
        selected: active_val.is_none(),
        action: SettingsAction::SetLocaleCategory { category, value: None },
    });

    for preset in presets {
        let matches_active =
            active_val.is_some_and(|v| preset.candidates.iter().any(|c| c.eq_ignore_ascii_case(v)));
        let Some(locale_val) = resolve_preset_locale(preset.candidates, available_locales)
            .or_else(|| matches_active.then(|| active_val.unwrap().to_string()))
        else {
            continue;
        };
        if matches_active {
            matched_preset = true;
            current_label = Some(preset.label.to_string());
        }
        options.push(DropdownOption {
            label: preset.label.to_string(),
            subtitle: Some(format!("{} ({locale_val})", preset.example)),
            selected: matches_active,
            action: SettingsAction::SetLocaleCategory { category, value: Some(locale_val) },
        });
    }

    if let Some(val) = active_val.filter(|_| !matched_preset) {
        let (friendly, sub) = format_locale_display_name(val);
        current_label = Some(friendly.clone());
        options.push(DropdownOption {
            label: friendly,
            subtitle: sub,
            selected: true,
            action: SettingsAction::SetLocaleCategory { category, value: Some(val.to_string()) },
        });
    }

    let button_label = current_label.as_deref().unwrap_or("Same as Language");
    select_row(
        title,
        Some(subtitle),
        button_label,
        dropdown_id,
        options,
        open_dropdown,
        hovered,
        theme,
        s,
        border_w,
        next_hit_id,
        hits,
        dropdowns,
    )
}

fn is_imperial_locale(loc: &str) -> bool {
    let base = loc.split(['.', '@']).next().unwrap_or(loc);
    base.eq_ignore_ascii_case("en_US")
        || base.eq_ignore_ascii_case("my_MM")
        || base.eq_ignore_ascii_case("en_LR")
}

fn pick_metric_locale(available: &[String]) -> String {
    for preferred in ["en_GB.UTF-8", "en_DK.UTF-8", "fr_FR.UTF-8", "de_DE.UTF-8", "C.UTF-8"] {
        if let Some(found) = available.iter().find(|l| l.eq_ignore_ascii_case(preferred)) {
            return found.clone();
        }
    }
    if let Some(found) = available
        .iter()
        .find(|l| !is_imperial_locale(l) && !l.eq_ignore_ascii_case("POSIX") && *l != "C")
    {
        return found.clone();
    }
    "en_GB.UTF-8".to_string()
}

fn pick_imperial_locale(available: &[String]) -> String {
    if let Some(found) = available
        .iter()
        .find(|l| l.eq_ignore_ascii_case("en_US.UTF-8"))
    {
        return found.clone();
    }
    if let Some(found) = available.iter().find(|l| is_imperial_locale(l)) {
        return found.clone();
    }
    "en_US.UTF-8".to_string()
}

#[allow(clippy::too_many_arguments)]
fn build_measurement_row(
    current: Option<&str>,
    available_locales: &[String],
    open_dropdown: Option<DropdownId>,
    hovered: Option<&HoverTarget>,
    theme: &ThemeConfig,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
    dropdowns: &mut DropdownRegistry,
) -> UiNode {
    let active_val = current.map(str::trim).filter(|v| !v.is_empty());
    let metric_locale = pick_metric_locale(available_locales);
    let imperial_locale = pick_imperial_locale(available_locales);

    let (current_label, metric_selected, imperial_selected) = match active_val {
        None => ("Same as Language", false, false),
        Some(v) if is_imperial_locale(v) => ("Imperial (US)", false, true),
        Some(_) => ("Metric", true, false),
    };

    let options = vec![
        DropdownOption {
            label: "Same as Language".to_string(),
            subtitle: None,
            selected: active_val.is_none(),
            action: SettingsAction::SetLocaleCategory {
                category: LocaleCategory::Measurement,
                value: None,
            },
        },
        DropdownOption {
            label: "Metric".to_string(),
            subtitle: Some(format!("cm, kg, °C ({metric_locale})")),
            selected: metric_selected,
            action: SettingsAction::SetLocaleCategory {
                category: LocaleCategory::Measurement,
                value: Some(metric_locale),
            },
        },
        DropdownOption {
            label: "Imperial (US)".to_string(),
            subtitle: Some(format!("in, lb, °F ({imperial_locale})")),
            selected: imperial_selected,
            action: SettingsAction::SetLocaleCategory {
                category: LocaleCategory::Measurement,
                value: Some(imperial_locale),
            },
        },
    ];

    select_row(
        "Measurement",
        Some("Metric or imperial units"),
        current_label,
        DropdownId::LocaleMeasurement,
        options,
        open_dropdown,
        hovered,
        theme,
        s,
        border_w,
        next_hit_id,
        hits,
        dropdowns,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_locale_page(
    theme: &ThemeConfig,
    locale: &LocaleState,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    open_dropdown: Option<DropdownId>,
    dropdowns: &mut DropdownRegistry,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    let mut cards = Vec::new();

    if locale.initialized && !locale.available {
        let row = card_row(
            vec![icon_leading(
                icon_badge("\u{f059f}", theme, false, s, border_w),
                growing_column(
                    vec![setting_header(
                        theme,
                        "Region & Language",
                        Some("systemd-localed (org.freedesktop.locale1) is unavailable."),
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

    if let Some(err) = locale.last_error.as_deref().filter(|e| !e.is_empty()) {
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
                text_node("Region & Language Error", theme, 12.0 * s, true, theme.danger),
                text_node(err, theme, 11.5 * s, false, theme.text),
            ]),
        });
    }

    if locale.pending_relogin {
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
                fade_rgba(theme.highlight, 0.14),
                10.0 * s,
                border_w,
                fade_rgba(theme.highlight, 0.55),
            )),
            hit_id: None,
            content: UiContent::Container(vec![
                text_node("Takes Effect on Next Login", theme, 12.0 * s, true, theme.highlight),
                text_node(
                    "Locale updated \u{2014} sign out and back in for changes to take effect.",
                    theme,
                    11.5 * s,
                    false,
                    theme.text,
                ),
            ]),
        });
    }

    if locale.available {
        let current_lang_display = if locale.lang.is_empty() {
            "Not set".to_string()
        } else {
            format_locale_display_name(&locale.lang).0
        };
        let mut lang_entries: Vec<(bool, String, Option<String>, String)> = locale
            .available_locales
            .iter()
            .map(|loc| {
                let (label, subtitle) = format_locale_display_name(loc);
                let is_known = subtitle.is_some();
                (is_known, label, subtitle, loc.clone())
            })
            .collect();
        if !locale.lang.is_empty() && !locale.available_locales.iter().any(|l| l == &locale.lang) {
            let (label, subtitle) = format_locale_display_name(&locale.lang);
            let is_known = subtitle.is_some();
            lang_entries.push((is_known, label, subtitle, locale.lang.clone()));
        }
        lang_entries.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.to_ascii_lowercase().cmp(&b.1.to_ascii_lowercase()))
                .then_with(|| a.3.cmp(&b.3))
        });
        let lang_options: Vec<DropdownOption> = lang_entries
            .into_iter()
            .map(|(_, label, subtitle, loc)| DropdownOption {
                label,
                subtitle,
                selected: locale.lang == loc,
                action: SettingsAction::SetLocaleLang(loc),
            })
            .collect();

        let lang_row = select_row(
            "System Language",
            Some("Primary display language for applications and menus"),
            &current_lang_display,
            DropdownId::LocaleLang,
            lang_options,
            open_dropdown,
            hovered,
            theme,
            s,
            border_w,
            next_hit_id,
            hits,
            dropdowns,
        );
        let time_row = build_preset_category_row(
            "Date & Time",
            "Formatting for dates, times, and calendar conventions",
            LocaleCategory::Time,
            DropdownId::LocaleTime,
            locale.lc_time.as_deref(),
            &locale.available_locales,
            TIME_PRESETS,
            open_dropdown,
            hovered,
            theme,
            s,
            border_w,
            next_hit_id,
            hits,
            dropdowns,
        );
        let numeric_row = build_preset_category_row(
            "Numbers",
            "Decimal separator and digit grouping",
            LocaleCategory::Numeric,
            DropdownId::LocaleNumeric,
            locale.lc_numeric.as_deref(),
            &locale.available_locales,
            NUMERIC_PRESETS,
            open_dropdown,
            hovered,
            theme,
            s,
            border_w,
            next_hit_id,
            hits,
            dropdowns,
        );
        let monetary_row = build_preset_category_row(
            "Currency",
            "Currency symbol and monetary formatting",
            LocaleCategory::Monetary,
            DropdownId::LocaleMonetary,
            locale.lc_monetary.as_deref(),
            &locale.available_locales,
            MONETARY_PRESETS,
            open_dropdown,
            hovered,
            theme,
            s,
            border_w,
            next_hit_id,
            hits,
            dropdowns,
        );
        let measurement_row = build_measurement_row(
            locale.lc_measurement.as_deref(),
            &locale.available_locales,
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
            section_header_row(theme, "Language & Formats", None, s),
            grouped_card(
                theme,
                vec![lang_row, time_row, numeric_row, monetary_row, measurement_row],
                s,
                border_w,
            ),
            s,
        ));
    } else if !locale.initialized {
        cards.push(grouped_card(
            theme,
            vec![card_row(
                vec![text_node(
                    "Loading region & language settings...",
                    theme,
                    12.0 * s,
                    false,
                    theme.muted,
                )],
                s,
            )],
            s,
            border_w,
        ));
    }

    let (fw_label, fw_subtitle, ime_active) = match locale.ime.active {
        ImeFramework::Fcitx5 => {
            ("Fcitx5", "Fcitx5 input method daemon detected on session bus", true)
        }
        ImeFramework::IBus => ("IBus", "IBus input method daemon detected", true),
        ImeFramework::None => ("None detected", "No running Fcitx5 or IBus daemon detected", false),
    };
    let (pill_text, pill_fill, pill_border) = if ime_active {
        (theme.highlight, fade_rgba(theme.highlight, 0.14), fade_rgba(theme.highlight, 0.35))
    } else {
        (theme.secondary_text, fade_rgba(theme.text, 0.05), fade_rgba(theme.text, 0.10))
    };
    let mut ime_row_children = vec![
        icon_leading(
            icon_badge("\u{f030c}", theme, ime_active, s, border_w),
            growing_column(
                vec![setting_header(theme, "Input Method Framework", Some(fw_subtitle), s)],
                0.0,
            ),
            s,
        ),
        status_pill(theme, fw_label, pill_text, pill_fill, pill_border, s, border_w),
    ];
    if let Some(cmd) = locale.ime.config_tool.as_deref().filter(|c| !c.is_empty()) {
        ime_row_children.push(pill_button(
            theme,
            "Open Configurator",
            false,
            Some(SettingsAction::LaunchImeConfig(cmd.to_string())),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }
    cards.push(section_group(
        section_header_row(theme, "Input Method (IME)", None, s),
        grouped_card(theme, vec![card_row(ime_row_children, s)], s, border_w),
        s,
    ));

    cards
}

#[cfg(test)]
mod tests {
    use {super::*, crate::dbus::ImeStatus};

    fn collect_texts(node: &UiNode, out: &mut Vec<String>) {
        match &node.content {
            UiContent::Text(spec) | UiContent::Icon(spec) => out.push(spec.text.clone()),
            UiContent::SvgIcon { .. } => {}
            UiContent::Container(children) => {
                for child in children {
                    collect_texts(child, out);
                }
            }
        }
    }

    fn collect_all_texts(nodes: &[UiNode]) -> Vec<String> {
        let mut out = Vec::new();
        for node in nodes {
            collect_texts(node, &mut out);
        }
        out
    }

    #[test]
    fn locale_page_renders_dropdowns_relogin_banner_and_ime_button() {
        let theme = ThemeConfig::default();
        let state = LocaleState {
            initialized: true,
            available: true,
            lang: "fr_FR.UTF-8".to_string(),
            lc_time: Some("de_DE.UTF-8".to_string()),
            lc_numeric: None,
            lc_monetary: Some("en_US.UTF-8".to_string()),
            lc_measurement: None,
            available_locales: vec!["en_US.UTF-8".to_string(), "fr_FR.UTF-8".to_string()],
            ime: ImeStatus {
                active: ImeFramework::Fcitx5,
                config_tool: Some("fcitx5-configtool".to_string()),
            },
            pending_relogin: true,
            last_error: Some("Polkit dismissed".to_string()),
        };

        let mut hits = HashMap::new();
        let mut dropdowns = HashMap::new();
        let mut next_hit_id = 1000;
        let nodes = build_locale_page(
            &theme,
            &state,
            None,
            1.0,
            1.0,
            None,
            &mut dropdowns,
            &mut next_hit_id,
            &mut hits,
        );
        let texts = collect_all_texts(&nodes);

        assert!(texts.iter().any(
            |t| t == "Locale updated \u{2014} sign out and back in for changes to take effect."
        ));
        assert!(texts.iter().any(|t| t == "Polkit dismissed"));
        assert!(texts.iter().any(|t| t == "Fcitx5"));
        assert!(texts.iter().any(|t| t == "Open Configurator"));
        assert!(!texts
            .iter()
            .any(|t| t == "systemd-localed (org.freedesktop.locale1) is unavailable."));

        for id in [
            DropdownId::LocaleLang,
            DropdownId::LocaleTime,
            DropdownId::LocaleNumeric,
            DropdownId::LocaleMonetary,
            DropdownId::LocaleMeasurement,
        ] {
            assert!(
                hits.values()
                    .any(|a| *a == SettingsAction::ToggleDropdown(id)),
                "missing dropdown trigger for {id:?}"
            );
            assert!(dropdowns.contains_key(&id), "missing dropdown options for {id:?}");
        }

        let lang_opts = &dropdowns[&DropdownId::LocaleLang];
        assert!(lang_opts.iter().any(|o| {
            o.label == "French (France)"
                && o.subtitle.as_deref() == Some("fr_FR.UTF-8")
                && o.selected
                && o.action == SettingsAction::SetLocaleLang("fr_FR.UTF-8".to_string())
        }));

        let time_opts = &dropdowns[&DropdownId::LocaleTime];
        assert!(time_opts.iter().any(|o| {
            o.label == "Same as Language"
                && !o.selected
                && o.action
                    == SettingsAction::SetLocaleCategory {
                        category: LocaleCategory::Time,
                        value: None,
                    }
        }));
        assert!(time_opts.iter().any(|o| {
            o.label == "German (24h)"
                && o.selected
                && o.action
                    == SettingsAction::SetLocaleCategory {
                        category: LocaleCategory::Time,
                        value: Some("de_DE.UTF-8".to_string()),
                    }
        }));

        let numeric_opts = &dropdowns[&DropdownId::LocaleNumeric];
        assert!(numeric_opts
            .iter()
            .any(|o| o.label == "Same as Language" && o.selected));

        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::LaunchImeConfig("fcitx5-configtool".to_string())));

        // Empty LANG renders "Not set", and absent LANG is appended as selected.
        let custom_lang_state = LocaleState {
            initialized: true,
            available: true,
            lang: "ja_JP.UTF-8".to_string(),
            available_locales: vec!["en_US.UTF-8".to_string()],
            ..Default::default()
        };
        let mut hits2 = HashMap::new();
        let mut dropdowns2 = HashMap::new();
        let mut next2 = 1000;
        let nodes2 = build_locale_page(
            &theme,
            &custom_lang_state,
            None,
            1.0,
            1.0,
            None,
            &mut dropdowns2,
            &mut next2,
            &mut hits2,
        );
        let texts2 = collect_all_texts(&nodes2);
        assert!(texts2.iter().any(|t| t == "Japanese (Japan)"));
        assert!(dropdowns2[&DropdownId::LocaleLang].iter().any(|o| {
            o.label == "Japanese (Japan)"
                && o.subtitle.as_deref() == Some("ja_JP.UTF-8")
                && o.selected
        }));
    }

    #[test]
    fn locale_page_renders_unavailable_fallback() {
        let theme = ThemeConfig::default();
        let state = LocaleState {
            initialized: true,
            available: false,
            ime: ImeStatus { active: ImeFramework::IBus, config_tool: None },
            ..Default::default()
        };

        let mut hits = HashMap::new();
        let mut dropdowns = HashMap::new();
        let mut next_hit_id = 1000;
        let nodes = build_locale_page(
            &theme,
            &state,
            None,
            1.0,
            1.0,
            None,
            &mut dropdowns,
            &mut next_hit_id,
            &mut hits,
        );
        let texts = collect_all_texts(&nodes);

        assert!(texts
            .iter()
            .any(|t| t == "systemd-localed (org.freedesktop.locale1) is unavailable."));
        assert!(dropdowns.is_empty());
        assert!(texts.iter().any(|t| t == "IBus"));
        assert!(!texts.iter().any(|t| t == "Open Configurator"));
        assert!(!hits
            .values()
            .any(|a| matches!(a, SettingsAction::LaunchImeConfig(_))));

        // Uninitialized state does not show the unavailable fallback card.
        let uninit = LocaleState::default();
        let mut hits_uninit = HashMap::new();
        let mut dropdowns_uninit = HashMap::new();
        let mut next_uninit = 1000;
        let uninit_nodes = build_locale_page(
            &theme,
            &uninit,
            None,
            1.0,
            1.0,
            None,
            &mut dropdowns_uninit,
            &mut next_uninit,
            &mut hits_uninit,
        );
        let uninit_texts = collect_all_texts(&uninit_nodes);
        assert!(!uninit_texts
            .iter()
            .any(|t| t == "systemd-localed (org.freedesktop.locale1) is unavailable."));
        assert!(uninit_texts.iter().any(|t| t == "None detected"));
    }
}
