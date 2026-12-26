use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, FlexWrap,
    JustifyContent, LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    config::{Rgba, ThemeConfig},
    printers::{
        JobState, MarkerSupply, PrintJob, PrinterInfo, PrinterState, PrintersServiceStatus,
        PrintersState,
    },
    ui::layout::{fade_rgba, HitId, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        alloc_hit, card_row, grouped_card, growing_column, icon_badge, icon_leading,
        is_action_hovered, pill_button, rounded_style, section_group, section_header_row,
        setting_header, status_pill, text_node, uniform_padding, zero_rgba,
    },
    HoverTarget, SettingsAction,
};

const WARNING_AMBER: Rgba = Rgba::rgb(0xE8, 0xB8, 0x4B);
const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub(super) fn parse_hex_rgb(hex: &str) -> Option<Rgba> {
    let raw = hex.trim().strip_prefix('#')?;
    if raw.len() != 6 || !raw.is_ascii() {
        return None;
    }
    let r = u8::from_str_radix(&raw[0..2], 16).ok()?;
    let g = u8::from_str_radix(&raw[2..4], 16).ok()?;
    let b = u8::from_str_radix(&raw[4..6], 16).ok()?;
    Some(Rgba::rgb(r, g, b))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_printers_page(
    theme: &ThemeConfig,
    state: &PrintersState,
    confirming_remove: Option<&str>,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    spinner_frame: u8,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    let mut cards = Vec::new();

    cards.push(build_header_card(
        theme,
        state,
        hovered,
        s,
        border_w,
        spinner_frame,
        next_hit_id,
        hits,
    ));

    if let Some(err) = state.last_error.as_deref().filter(|e| !e.trim().is_empty()) {
        cards.push(build_feedback_banner(
            theme,
            Some("Printer Error"),
            err,
            theme.danger,
            fade_rgba(theme.danger, 0.14),
            fade_rgba(theme.danger, 0.65),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }

    if let Some(notice) = state
        .last_notice
        .as_deref()
        .filter(|n| !n.trim().is_empty())
    {
        cards.push(build_feedback_banner(
            theme,
            None,
            notice,
            theme.highlight,
            fade_rgba(theme.highlight, 0.14),
            theme.highlight,
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }

    match state.service_status {
        PrintersServiceStatus::CupsUnavailable => {
            cards.push(build_notice_card(
                theme,
                "CUPS Service Unavailable",
                "CUPS (/run/cups/cups.sock) is not running. Start it with `systemctl start cups` or configure printers via http://localhost:631.",
                WARNING_AMBER,
                fade_rgba(WARNING_AMBER, 0.14),
                WARNING_AMBER,
                s,
                border_w,
            ));
        }
        PrintersServiceStatus::Uninitialized => {
            cards.push(grouped_card(
                theme,
                vec![card_row(
                    vec![text_node("Connecting to CUPS...", theme, 12.0 * s, false, theme.muted)],
                    s,
                )],
                s,
                border_w,
            ));
        }
        PrintersServiceStatus::Available | PrintersServiceStatus::Error => {}
    }

    if state.cups_pk_helper_available == Some(false) {
        cards.push(build_notice_card(
            theme,
            "Read-Only Mode",
            "cups-pk-helper is not installed — printer configuration changes are unavailable here. Configure printers via http://localhost:631.",
            theme.secondary_text,
            fade_rgba(theme.text, 0.04),
            fade_rgba(theme.text, 0.14),
            s,
            border_w,
        ));
    }

    if state.printers.is_empty()
        && matches!(
            state.service_status,
            PrintersServiceStatus::Available | PrintersServiceStatus::Error
        )
    {
        let empty_card = grouped_card(
            theme,
            vec![card_row(
                vec![text_node(
                    "No printers configured — click Add Printer to discover IPP/AirPrint printers or enter a URI.",
                    theme,
                    12.0 * s,
                    false,
                    theme.muted,
                )],
                s,
            )],
            s,
            border_w,
        );
        cards.push(section_group(
            section_header_row(theme, "Configured Printers", None, s),
            empty_card,
            s,
        ));
    } else if !state.printers.is_empty() {
        cards.push(section_header_row(theme, "Configured Printers", None, s));
        for printer in &state.printers {
            cards.push(build_printer_card(
                theme,
                printer,
                confirming_remove == Some(printer.name.as_str()),
                hovered,
                s,
                border_w,
                next_hit_id,
                hits,
            ));
        }
    }

    if !state.jobs.is_empty() {
        let job_rows: Vec<UiNode> = state
            .jobs
            .iter()
            .map(|job| build_job_row(theme, job, hovered, s, border_w, next_hit_id, hits))
            .collect();
        cards.push(section_group(
            section_header_row(theme, "Active Print Jobs", None, s),
            grouped_card(theme, job_rows, s, border_w),
            s,
        ));
    }

    cards
}

#[allow(clippy::too_many_arguments)]
fn build_header_card(
    theme: &ThemeConfig,
    state: &PrintersState,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    spinner_frame: u8,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let refresh_label = if state.busy || state.discovering {
        let glyph = SPINNER_FRAMES[(spinner_frame as usize) % SPINNER_FRAMES.len()];
        format!("{glyph} Refresh")
    } else {
        "Refresh".to_string()
    };

    let refresh_btn = pill_button(
        theme,
        &refresh_label,
        false,
        Some(SettingsAction::RefreshPrinters),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let add_btn = pill_button(
        theme,
        "Add Printer",
        true,
        Some(SettingsAction::OpenAddPrinterModal),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );

    let controls = row_group(vec![refresh_btn, add_btn], 8.0 * s);
    let left = icon_leading(
        icon_badge(
            "\u{f042a}",
            theme,
            state.service_status == PrintersServiceStatus::Available && !state.printers.is_empty(),
            s,
            border_w,
        ),
        growing_column(
            vec![setting_header(
                theme,
                "Printers",
                Some("Manage local and network printers via CUPS."),
                s,
            )],
            0.0,
        ),
        s,
    );

    grouped_card(theme, vec![card_row(vec![left, controls], s)], s, border_w)
}

#[allow(clippy::too_many_arguments)]
fn build_feedback_banner(
    theme: &ThemeConfig,
    title: Option<&str>,
    message: &str,
    accent_color: Rgba,
    fill: Rgba,
    border_color: Rgba,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let mut text_lines = Vec::new();
    if let Some(title) = title {
        text_lines.push(text_node(title, theme, 12.0 * s, true, accent_color));
    }
    text_lines.push(text_node(message, theme, 11.5 * s, false, theme.text));

    let dismiss_btn = pill_button(
        theme,
        "Dismiss",
        false,
        Some(SettingsAction::DismissPrinterFeedback),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            padding: uniform_padding(14.0 * s),
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::length(12.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fill,
            10.0 * s,
            border_w,
            border_color,
        )),
        hit_id: None,
        content: UiContent::Container(vec![growing_column(text_lines, 4.0 * s), dismiss_btn]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_notice_card(
    theme: &ThemeConfig,
    title: &str,
    message: &str,
    title_color: Rgba,
    fill: Rgba,
    border_color: Rgba,
    s: f32,
    border_w: f32,
) -> UiNode {
    UiNode {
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
            fill,
            10.0 * s,
            border_w,
            border_color,
        )),
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(title, theme, 12.0 * s, true, title_color),
            text_node(message, theme, 11.5 * s, false, theme.text),
        ]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_printer_card(
    theme: &ThemeConfig,
    printer: &PrinterInfo,
    is_confirming_remove: bool,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let mut left_lines = vec![text_node(&printer.name, theme, 13.0 * s, true, theme.text)];

    let mut meta_parts = Vec::new();
    if !printer.make_and_model.trim().is_empty() {
        meta_parts.push(printer.make_and_model.trim());
    }
    if !printer.location.trim().is_empty() {
        meta_parts.push(printer.location.trim());
    }
    if !meta_parts.is_empty() {
        left_lines.push(text_node(meta_parts.join(" · "), theme, 11.0 * s, false, theme.muted));
    }
    if !printer.state_message.trim().is_empty() {
        left_lines.push(text_node(
            printer.state_message.trim(),
            theme,
            11.0 * s,
            false,
            theme.secondary_text,
        ));
    }

    let left_col = icon_leading(
        icon_badge("\u{f042a}", theme, printer.is_default, s, border_w),
        growing_column(left_lines, 3.0 * s),
        s,
    );

    let mut badges = Vec::new();
    if printer.is_default {
        badges.push(status_pill(
            theme,
            "Default",
            theme.highlight,
            fade_rgba(theme.highlight, 0.18),
            theme.highlight,
            s,
            border_w,
        ));
    }
    let (status_label, status_color) =
        if printer.state == PrinterState::Stopped || !printer.is_accepting_jobs {
            ("Paused", WARNING_AMBER)
        } else {
            match printer.state {
                PrinterState::Idle => ("Ready", theme.success),
                PrinterState::Processing => ("Printing", theme.highlight),
                PrinterState::Stopped => ("Paused", WARNING_AMBER),
                PrinterState::Unknown(_) => ("Unknown", theme.muted),
            }
        };
    badges.push(status_pill(
        theme,
        status_label,
        status_color,
        fade_rgba(status_color, 0.16),
        fade_rgba(status_color, 0.45),
        s,
        border_w,
    ));

    let mut rows = vec![card_row(vec![left_col, row_group(badges, 6.0 * s)], s)];

    let valid_markers: Vec<&MarkerSupply> = printer
        .markers
        .iter()
        .filter(|m| (0..=100).contains(&m.level))
        .collect();
    if !valid_markers.is_empty() {
        rows.push(build_markers_row(theme, &valid_markers, s));
    }

    let mut actions = Vec::new();
    if !printer.is_default {
        actions.push(pill_button(
            theme,
            "Set Default",
            false,
            Some(SettingsAction::SetDefaultPrinter(printer.name.clone())),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }

    if printer.state == PrinterState::Stopped {
        actions.push(pill_button(
            theme,
            "Resume",
            false,
            Some(SettingsAction::SetPrinterEnabled { name: printer.name.clone(), enabled: true }),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    } else {
        actions.push(pill_button(
            theme,
            "Pause",
            false,
            Some(SettingsAction::SetPrinterEnabled { name: printer.name.clone(), enabled: false }),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }

    actions.push(pill_button(
        theme,
        "Test Page",
        false,
        Some(SettingsAction::PrintTestPage(printer.name.clone())),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    ));

    if is_confirming_remove {
        actions.push(danger_pill_button(
            theme,
            "Confirm Remove",
            Some(SettingsAction::ConfirmRemovePrinter(printer.name.clone())),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
        actions.push(pill_button(
            theme,
            "Cancel",
            false,
            Some(SettingsAction::CancelRemovePrinter),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    } else {
        actions.push(pill_button(
            theme,
            "Remove",
            false,
            Some(SettingsAction::RequestRemovePrinter(printer.name.clone())),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }

    let actions_wrap = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::Wrap,
            align_items: AlignItems::CENTER,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::length(8.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(actions),
    };
    rows.push(card_row(vec![actions_wrap], s));

    grouped_card(theme, rows, s, border_w)
}

fn build_markers_row(theme: &ThemeConfig, markers: &[&MarkerSupply], s: f32) -> UiNode {
    let bars: Vec<UiNode> = markers
        .iter()
        .map(|marker| {
            let name = if marker.name.trim().is_empty() { "Supply" } else { marker.name.trim() };
            let label = format!("{name} {}%", marker.level);
            let fill_color = parse_hex_rgb(&marker.color).unwrap_or(theme.highlight);
            let ratio = (marker.level as f32 / 100.0).clamp(0.0, 1.0);

            let fill_node = UiNode {
                style: Style {
                    size: Size {
                        width: Dimension::percent(ratio),
                        height: Dimension::percent(1.0),
                    },
                    flex_shrink: 0.0,
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    fill_color,
                    999.0 * s,
                    0.0,
                    zero_rgba(),
                )),
                hit_id: None,
                content: UiContent::Container(Vec::new()),
            };

            let track = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    size: Size {
                        width: Dimension::percent(1.0),
                        height: Dimension::length(6.0 * s),
                    },
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    fade_rgba(theme.text, 0.14),
                    999.0 * s,
                    0.0,
                    zero_rgba(),
                )),
                hit_id: None,
                content: UiContent::Container(vec![fill_node]),
            };

            UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Column,
                    flex_grow: 1.0,
                    flex_basis: Dimension::length(120.0 * s),
                    min_size: Size {
                        width: LengthPercentageAuto::length(100.0 * s),
                        height: LengthPercentageAuto::auto(),
                    },
                    gap: Size {
                        width: LengthPercentage::ZERO,
                        height: LengthPercentage::length(4.0 * s),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(vec![
                    text_node(label, theme, 11.0 * s, false, theme.secondary_text),
                    track,
                ]),
            }
        })
        .collect();

    let wrap = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::Wrap,
            align_items: AlignItems::CENTER,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(14.0 * s),
                height: LengthPercentage::length(10.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(bars),
    };

    card_row(vec![wrap], s)
}

#[allow(clippy::too_many_arguments)]
fn build_job_row(
    theme: &ThemeConfig,
    job: &PrintJob,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let title =
        if job.title.trim().is_empty() { format!("Job #{}", job.id) } else { job.title.clone() };
    let state_label = match job.state {
        JobState::Pending => "Pending",
        JobState::PendingHeld => "Held",
        JobState::Processing => "Printing",
        JobState::ProcessingStopped => "Stopped",
        JobState::Canceled => "Canceled",
        JobState::Aborted => "Aborted",
        JobState::Completed => "Completed",
        JobState::Unknown(_) => "Unknown",
    };
    let user = if job.user.trim().is_empty() { "unknown" } else { job.user.trim() };
    let subtitle = format!("{} · {} · {}", job.printer_name, user, state_label);

    let left = growing_column(
        vec![
            text_node(title, theme, 12.5 * s, true, theme.text),
            text_node(subtitle, theme, 11.0 * s, false, theme.muted),
        ],
        3.0 * s,
    );

    let mut controls = Vec::new();
    if job.state == JobState::PendingHeld {
        controls.push(pill_button(
            theme,
            "Resume",
            false,
            Some(SettingsAction::ResumePrintJob(job.id)),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    } else if matches!(job.state, JobState::Pending | JobState::Processing) {
        controls.push(pill_button(
            theme,
            "Hold",
            false,
            Some(SettingsAction::HoldPrintJob(job.id)),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }

    if job.state == JobState::ProcessingStopped {
        controls.push(pill_button(
            theme,
            "Restart",
            false,
            Some(SettingsAction::RestartPrintJob(job.id)),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }

    controls.push(pill_button(
        theme,
        "Cancel",
        false,
        Some(SettingsAction::CancelPrintJob(job.id)),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    ));

    card_row(vec![left, row_group(controls, 8.0 * s)], s)
}

#[allow(clippy::too_many_arguments)]
fn danger_pill_button(
    theme: &ThemeConfig,
    label: &str,
    action: Option<SettingsAction>,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let is_hovered = action
        .as_ref()
        .is_some_and(|act| is_action_hovered(hovered, act));
    let hit_id = action.map(|act| alloc_hit(next_hit_id, hits, act));

    let fill =
        if is_hovered { fade_rgba(theme.danger, 0.34) } else { fade_rgba(theme.danger, 0.22) };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(30.0 * s),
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
        background: UiBackground::RoundedRect(rounded_style(fill, 8.0 * s, border_w, theme.danger)),
        hit_id,
        content: UiContent::Container(vec![text_node(label, theme, 11.5 * s, true, theme.danger)]),
    }
}

fn row_group(children: Vec<UiNode>, gap_px: f32) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            gap: Size {
                width: LengthPercentage::length(gap_px),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(children),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect_texts(node: &UiNode, out: &mut Vec<String>) {
        match &node.content {
            UiContent::Text(spec) | UiContent::Icon(spec) => out.push(spec.text.clone()),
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

    fn has_rounded_rect_color(node: &UiNode, color: Rgba) -> bool {
        if let UiBackground::RoundedRect(style) = &node.background {
            if style.fill == color {
                return true;
            }
        }
        if let UiContent::Container(children) = &node.content {
            return children.iter().any(|c| has_rounded_rect_color(c, color));
        }
        false
    }

    #[test]
    fn parse_hex_rgb_parses_valid_and_rejects_invalid() {
        assert_eq!(parse_hex_rgb("#00FFFF"), Some(Rgba::rgb(0x00, 0xFF, 0xFF)));
        assert_eq!(parse_hex_rgb("#000000"), Some(Rgba::rgb(0x00, 0x00, 0x00)));
        assert_eq!(parse_hex_rgb("none"), None);
        assert_eq!(parse_hex_rgb(""), None);
    }

    #[test]
    fn printers_page_renders_cards_markers_and_inline_remove_confirm() {
        let theme = ThemeConfig::default();
        let state = PrintersState {
            service_status: PrintersServiceStatus::Available,
            printers: vec![PrinterInfo {
                name: "Office_Laser".into(),
                make_and_model: "Brother HL-L2350DW".into(),
                location: "Desk".into(),
                state: PrinterState::Idle,
                is_default: true,
                is_accepting_jobs: true,
                markers: vec![
                    MarkerSupply {
                        name: "Black".into(),
                        color: "#000000".into(),
                        level: 80,
                        marker_type: "toner".into(),
                    },
                    MarkerSupply {
                        name: "Cyan".into(),
                        color: "#00FFFF".into(),
                        level: 45,
                        marker_type: "ink".into(),
                    },
                    MarkerSupply {
                        name: "Unknown".into(),
                        color: "none".into(),
                        level: -2,
                        marker_type: "ink".into(),
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        };

        let mut hits = HashMap::new();
        let mut next_hit_id = 1000;
        let nodes = build_printers_page(
            &theme,
            &state,
            None,
            None,
            1.0,
            1.0,
            0,
            &mut next_hit_id,
            &mut hits,
        );
        let texts = collect_all_texts(&nodes);
        assert!(texts.iter().any(|t| t == "Office_Laser"));
        assert!(texts.iter().any(|t| t == "Default"));
        assert!(texts.iter().any(|t| t == "Ready"));
        assert!(texts.iter().any(|t| t == "Black 80%"));
        assert!(texts.iter().any(|t| t == "Cyan 45%"));
        assert!(!texts.iter().any(|t| t.contains("Unknown")));
        assert!(nodes
            .iter()
            .any(|n| has_rounded_rect_color(n, Rgba::rgb(0x00, 0xFF, 0xFF))));
        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::RequestRemovePrinter("Office_Laser".into())));
        assert!(!hits
            .values()
            .any(|a| matches!(a, SettingsAction::ConfirmRemovePrinter(_))));

        let mut confirm_hits = HashMap::new();
        let mut confirm_next_hit = 1000;
        let confirm_nodes = build_printers_page(
            &theme,
            &state,
            Some("Office_Laser"),
            None,
            1.0,
            1.0,
            0,
            &mut confirm_next_hit,
            &mut confirm_hits,
        );
        let confirm_texts = collect_all_texts(&confirm_nodes);
        assert!(confirm_texts.iter().any(|t| t == "Confirm Remove"));
        assert!(confirm_texts.iter().any(|t| t == "Cancel"));
        assert!(confirm_hits
            .values()
            .any(|a| *a == SettingsAction::ConfirmRemovePrinter("Office_Laser".into())));
        assert!(confirm_hits
            .values()
            .any(|a| *a == SettingsAction::CancelRemovePrinter));
        assert!(!confirm_hits
            .values()
            .any(|a| matches!(a, SettingsAction::RequestRemovePrinter(_))));
    }

    #[test]
    fn printers_page_jobs_show_restart_only_for_processing_stopped() {
        let theme = ThemeConfig::default();
        let state = PrintersState {
            service_status: PrintersServiceStatus::Available,
            jobs: vec![
                PrintJob {
                    id: 1,
                    printer_name: "Laser".into(),
                    title: "PendingDoc".into(),
                    user: "alice".into(),
                    state: JobState::Pending,
                    ..Default::default()
                },
                PrintJob {
                    id: 2,
                    printer_name: "Laser".into(),
                    title: "HeldDoc".into(),
                    user: "bob".into(),
                    state: JobState::PendingHeld,
                    ..Default::default()
                },
                PrintJob {
                    id: 3,
                    printer_name: "Laser".into(),
                    title: "StoppedDoc".into(),
                    user: "carol".into(),
                    state: JobState::ProcessingStopped,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let mut hits = HashMap::new();
        let mut next_hit_id = 1000;
        let _nodes = build_printers_page(
            &theme,
            &state,
            None,
            None,
            1.0,
            1.0,
            0,
            &mut next_hit_id,
            &mut hits,
        );

        assert!(hits.values().any(|a| *a == SettingsAction::HoldPrintJob(1)));
        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::CancelPrintJob(1)));
        assert!(!hits
            .values()
            .any(|a| *a == SettingsAction::RestartPrintJob(1)));

        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::ResumePrintJob(2)));
        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::CancelPrintJob(2)));
        assert!(!hits
            .values()
            .any(|a| *a == SettingsAction::RestartPrintJob(2)));

        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::RestartPrintJob(3)));
        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::CancelPrintJob(3)));
        assert!(!hits.values().any(|a| *a == SettingsAction::HoldPrintJob(3)));
        assert!(!hits
            .values()
            .any(|a| *a == SettingsAction::ResumePrintJob(3)));
    }

    #[test]
    fn printers_page_renders_cups_unavailable_and_empty_states() {
        let theme = ThemeConfig::default();

        let unavailable = PrintersState {
            service_status: PrintersServiceStatus::CupsUnavailable,
            ..Default::default()
        };
        let mut hits = HashMap::new();
        let mut next_hit_id = 1000;
        let unavail_nodes = build_printers_page(
            &theme,
            &unavailable,
            None,
            None,
            1.0,
            1.0,
            0,
            &mut next_hit_id,
            &mut hits,
        );
        let unavail_texts = collect_all_texts(&unavail_nodes);
        assert!(unavail_texts
            .iter()
            .any(|t| t.contains("CUPS Service Unavailable")));
        assert!(unavail_texts
            .iter()
            .any(|t| t.contains("systemctl start cups")));
        assert!(unavail_texts
            .iter()
            .any(|t| t.contains("http://localhost:631")));
        assert!(!unavail_texts
            .iter()
            .any(|t| t.contains("No printers configured")));

        let empty = PrintersState {
            service_status: PrintersServiceStatus::Available,
            ..Default::default()
        };
        let mut empty_hits = HashMap::new();
        let mut empty_next_hit = 1000;
        let empty_nodes = build_printers_page(
            &theme,
            &empty,
            None,
            None,
            1.0,
            1.0,
            0,
            &mut empty_next_hit,
            &mut empty_hits,
        );
        let empty_texts = collect_all_texts(&empty_nodes);
        assert!(empty_texts
            .iter()
            .any(|t| t.contains("No printers configured")));
    }
}
