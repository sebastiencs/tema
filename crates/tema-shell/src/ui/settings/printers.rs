use std::collections::{BTreeMap, HashMap};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, FlexWrap,
    JustifyContent, LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    config::{Rgba, ThemeConfig},
    printers::{
        uri_supports_everywhere, DiscoveredDevice, JobState, MarkerSupply, PpdEntry, PrintJob,
        PrinterInfo, PrinterOptions, PrinterState, PrintersServiceStatus, PrintersState,
    },
    ui::{
        layout::{fade_rgba, HitId, UiBackground, UiContent, UiNode},
        text_input::TextInput,
    },
};

use super::{
    widgets::{
        alloc_hit, card_row, grouped_card, growing_column, icon_badge, icon_leading,
        is_action_hovered, modal_input_content, pill_button, recessed_input_fill, rounded_style,
        row_with_control, section_group, section_header_row, setting_header, status_pill,
        text_node, toggle_switch, uniform_padding, zero_rgba,
    },
    AddPrinterField, HoverTarget, PrinterDetailsField, SettingsAction, FIRST_MODAL_BODY_HIT_ID,
    FIRST_MODAL_HIT_ID, HIT_MODAL_BACKDROP, HIT_MODAL_BODY_SLOT, HIT_MODAL_CARD,
};

pub const MAX_VISIBLE_PPD_ROWS: usize = 40;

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

fn can_mutate_printers(state: &PrintersState) -> bool {
    let read_only = state.cups_pk_helper_available == Some(false);
    !state.busy && !read_only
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
    let can_mutate = can_mutate_printers(state);
    let mut cards = Vec::new();

    cards.push(build_header_card(
        theme,
        state,
        can_mutate,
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
                state.busy,
                can_mutate,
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
            .map(|job| {
                build_job_row(theme, job, can_mutate, hovered, s, border_w, next_hit_id, hits)
            })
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
    can_mutate: bool,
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
        (!state.busy).then_some(SettingsAction::RefreshPrinters),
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
        can_mutate.then_some(SettingsAction::OpenAddPrinterModal),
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
    busy: bool,
    can_mutate: bool,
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
            can_mutate.then(|| SettingsAction::SetDefaultPrinter(printer.name.clone())),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }

    if printer.state == PrinterState::Stopped || !printer.is_accepting_jobs {
        actions.push(pill_button(
            theme,
            "Resume",
            false,
            can_mutate.then(|| SettingsAction::SetPrinterEnabled {
                name: printer.name.clone(),
                enabled: true,
            }),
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
            can_mutate.then(|| SettingsAction::SetPrinterEnabled {
                name: printer.name.clone(),
                enabled: false,
            }),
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
        (!busy).then(|| SettingsAction::PrintTestPage(printer.name.clone())),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    ));

    actions.push(pill_button(
        theme,
        "Options",
        false,
        can_mutate.then(|| SettingsAction::OpenPrinterOptions(printer.name.clone())),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    ));

    actions.push(pill_button(
        theme,
        "Details",
        false,
        can_mutate.then(|| SettingsAction::OpenPrinterDetails(printer.name.clone())),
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
            can_mutate.then(|| SettingsAction::ConfirmRemovePrinter(printer.name.clone())),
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
            can_mutate.then(|| SettingsAction::RequestRemovePrinter(printer.name.clone())),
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
    can_mutate: bool,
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
            can_mutate.then_some(SettingsAction::ResumePrintJob(job.id)),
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
            can_mutate.then_some(SettingsAction::HoldPrintJob(job.id)),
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
            can_mutate.then_some(SettingsAction::RestartPrintJob(job.id)),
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
        can_mutate.then_some(SettingsAction::CancelPrintJob(job.id)),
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

pub fn sanitize_queue_name(raw: &str) -> String {
    let replaced: String = raw
        .chars()
        .map(|c| if c.is_whitespace() || matches!(c, '/' | '#' | '?') { '_' } else { c })
        .collect();
    let trimmed = replaced.trim_matches('_');
    let truncated: String = trimmed.chars().take(64).collect();
    let final_name = truncated.trim_matches('_');
    if final_name.is_empty() {
        "printer".to_string()
    } else {
        final_name.to_string()
    }
}

#[allow(clippy::too_many_arguments)]
fn build_modal_shell(
    theme: &ThemeConfig,
    header_row: UiNode,
    footer_row: UiNode,
    error: Option<&str>,
    max_width_logical: f32,
    max_height_logical: f32,
    w: f32,
    h: f32,
    s: f32,
    border_w: f32,
) -> UiNode {
    let body_slot = UiNode {
        style: Style {
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            min_size: Size {
                width: LengthPercentageAuto::length(0.0),
                height: LengthPercentageAuto::length(0.0),
            },
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: Some(HIT_MODAL_BODY_SLOT),
        content: UiContent::Container(Vec::new()),
    };

    let mut card_children = vec![header_row, body_slot];
    if let Some(err) = error.filter(|e| !e.trim().is_empty()) {
        card_children.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                flex_shrink: 0.0,
                box_sizing: BoxSizing::BorderBox,
                size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                padding: uniform_padding(10.0 * s),
                border: uniform_padding(border_w),
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                fade_rgba(theme.danger, 0.14),
                8.0 * s,
                border_w,
                fade_rgba(theme.danger, 0.65),
            )),
            hit_id: None,
            content: UiContent::Container(vec![text_node(
                err,
                theme,
                11.5 * s,
                false,
                theme.danger,
            )]),
        });
    }
    card_children.push(footer_row);

    let card = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length((max_width_logical * s).min((w - 32.0 * s).max(1.0))),
                height: Dimension::length((max_height_logical * s).min((h - 32.0 * s).max(1.0))),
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

fn build_modal_footer(buttons: Vec<UiNode>, s: f32) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::FLEX_END,
            flex_shrink: 0.0,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(buttons),
    }
}

fn build_modal_body(sections: Vec<UiNode>, s: f32) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            padding: taffy::Rect {
                left: LengthPercentage::ZERO,
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(10.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(sections),
    }
}

/// Format an IPP option value into a concise human-readable label for the Printing Options modal.
pub fn format_option_value_label(key: &str, value: &str) -> String {
    match key {
        "media" => match value {
            "iso_a4_210x297mm" => "A4".to_string(),
            "iso_a5_148x210mm" => "A5".to_string(),
            "iso_a3_297x420mm" => "A3".to_string(),
            "na_letter_8.5x11in" => "Letter".to_string(),
            "na_legal_8.5x14in" => "Legal".to_string(),
            "na_executive_7.25x10.5in" => "Executive".to_string(),
            "na_index-4x6_4x6in" => "4×6 in".to_string(),
            _ => value.to_string(),
        },
        "sides" => match value {
            "one-sided" => "Off".to_string(),
            "two-sided-long-edge" => "Long Edge".to_string(),
            "two-sided-short-edge" => "Short Edge".to_string(),
            _ => value.to_string(),
        },
        "print-color-mode" => match value {
            "color" => "Color".to_string(),
            "monochrome" => "Monochrome".to_string(),
            "auto" => "Auto".to_string(),
            _ => value.to_string(),
        },
        "orientation-requested" => match value {
            "3" => "Portrait".to_string(),
            "4" => "Landscape".to_string(),
            "5" => "Reverse Landscape".to_string(),
            "6" => "Reverse Portrait".to_string(),
            _ => value.to_string(),
        },
        "print-quality" => match value {
            "3" => "Draft".to_string(),
            "4" => "Normal".to_string(),
            "5" => "High".to_string(),
            _ => value.to_string(),
        },
        _ => value.to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_printer_options_modal(
    theme: &ThemeConfig,
    printer_name: &str,
    pending: &BTreeMap<String, String>,
    error: Option<&str>,
    state: &PrintersState,
    hovered: Option<&HoverTarget>,
    w: f32,
    h: f32,
    s: f32,
    border_w: f32,
    spinner_frame: u8,
    modal_hits: &mut HashMap<HitId, SettingsAction>,
    body_hits: &mut HashMap<HitId, SettingsAction>,
) -> (UiNode, UiNode) {
    modal_hits.insert(HIT_MODAL_BACKDROP, SettingsAction::CancelModal);
    let mut next_shell_hit = FIRST_MODAL_HIT_ID;
    let mut next_body_hit = FIRST_MODAL_BODY_HIT_ID;

    let header_row = setting_header(theme, "Printing Options", Some(printer_name), s);

    let cancel_btn = pill_button(
        theme,
        "Cancel",
        false,
        Some(SettingsAction::CancelModal),
        hovered,
        s,
        border_w,
        &mut next_shell_hit,
        modal_hits,
    );
    let can_mutate = can_mutate_printers(state);
    let save_btn = pill_button(
        theme,
        "Save Options",
        true,
        can_mutate.then_some(SettingsAction::SubmitPrinterOptions),
        hovered,
        s,
        border_w,
        &mut next_shell_hit,
        modal_hits,
    );
    let footer_row = build_modal_footer(vec![cancel_btn, save_btn], s);
    let modal_shell =
        build_modal_shell(theme, header_row, footer_row, error, 500.0, 520.0, w, h, s, border_w);

    let mut body_sections = Vec::new();
    let loading = state.options_loading_for.as_deref() == Some(printer_name)
        && !state.loaded_options.contains_key(printer_name);

    if loading {
        let glyph = SPINNER_FRAMES[(spinner_frame as usize) % SPINNER_FRAMES.len()];
        body_sections.push(grouped_card(
            theme,
            vec![card_row(
                vec![text_node(
                    format!("{glyph} Loading printing options..."),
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
    } else {
        let opts: Option<&PrinterOptions> = state.loaded_options.get(printer_name);
        let groups: [(&str, &str, &[String], Option<&str>); 6] = match opts {
            Some(o) => [
                ("Paper Size", "media", &o.media_supported, o.media_default.as_deref()),
                ("Two-Sided", "sides", &o.sides_supported, o.sides_default.as_deref()),
                (
                    "Color Mode",
                    "print-color-mode",
                    &o.color_mode_supported,
                    o.color_mode_default.as_deref(),
                ),
                (
                    "Orientation",
                    "orientation-requested",
                    &o.orientation_supported,
                    o.orientation_default.as_deref(),
                ),
                (
                    "Print Quality",
                    "print-quality",
                    &o.quality_supported,
                    o.quality_default.as_deref(),
                ),
                (
                    "Resolution",
                    "printer-resolution",
                    &o.resolution_supported,
                    o.resolution_default.as_deref(),
                ),
            ],
            None => [
                ("Paper Size", "media", &[], None),
                ("Two-Sided", "sides", &[], None),
                ("Color Mode", "print-color-mode", &[], None),
                ("Orientation", "orientation-requested", &[], None),
                ("Print Quality", "print-quality", &[], None),
                ("Resolution", "printer-resolution", &[], None),
            ],
        };

        let mut any_group = false;
        for (title, key, supported, default) in groups {
            if supported.is_empty() {
                continue;
            }
            any_group = true;
            let active_val = pending.get(key).map(String::as_str).or(default);
            let pills: Vec<UiNode> = supported
                .iter()
                .map(|val| {
                    let is_active = active_val == Some(val.as_str());
                    let label = format_option_value_label(key, val);
                    pill_button(
                        theme,
                        &label,
                        is_active,
                        Some(SettingsAction::SelectPrinterOption {
                            key: key.to_string(),
                            value: val.clone(),
                        }),
                        hovered,
                        s,
                        border_w,
                        &mut next_body_hit,
                        body_hits,
                    )
                })
                .collect();

            let pills_wrap = UiNode {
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
                content: UiContent::Container(pills),
            };

            body_sections.push(section_group(
                section_header_row(theme, title, None, s),
                grouped_card(theme, vec![card_row(vec![pills_wrap], s)], s, border_w),
                s,
            ));
        }

        if !any_group {
            body_sections.push(grouped_card(
                theme,
                vec![card_row(
                    vec![text_node(
                        "This printer does not report configurable IPP options.",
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
    }

    (modal_shell, build_modal_body(body_sections, s))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_add_printer_modal(
    theme: &ThemeConfig,
    state: &PrintersState,
    uri: &TextInput,
    name: &TextInput,
    location: &TextInput,
    ppd_search: &TextInput,
    selected_ppd: Option<&str>,
    focused: AddPrinterField,
    error: Option<&str>,
    hovered: Option<&HoverTarget>,
    w: f32,
    h: f32,
    s: f32,
    border_w: f32,
    spinner_frame: u8,
    shell_hits: &mut HashMap<HitId, SettingsAction>,
    body_hits: &mut HashMap<HitId, SettingsAction>,
) -> (UiNode, UiNode) {
    shell_hits.insert(HIT_MODAL_BACKDROP, SettingsAction::CancelModal);
    let mut next_shell_hit = FIRST_MODAL_HIT_ID;
    let mut next_body_hit = FIRST_MODAL_BODY_HIT_ID;

    let scan_label = if state.discovering {
        let glyph = SPINNER_FRAMES[(spinner_frame as usize) % SPINNER_FRAMES.len()];
        format!("{glyph} Scan Again")
    } else {
        "Scan Again".to_string()
    };
    let scan_btn = pill_button(
        theme,
        &scan_label,
        false,
        (!state.discovering).then_some(SettingsAction::DiscoverPrinters),
        hovered,
        s,
        border_w,
        &mut next_shell_hit,
        shell_hits,
    );
    let header_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            flex_shrink: 0.0,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(12.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            growing_column(
                vec![setting_header(
                    theme,
                    "Add Printer",
                    Some("Select a discovered printer or enter a printer URI."),
                    s,
                )],
                0.0,
            ),
            scan_btn,
        ]),
    };

    let cancel_btn = pill_button(
        theme,
        "Cancel",
        false,
        Some(SettingsAction::CancelModal),
        hovered,
        s,
        border_w,
        &mut next_shell_hit,
        shell_hits,
    );
    let can_mutate = can_mutate_printers(state);
    let add_btn = pill_button(
        theme,
        "Add Printer",
        true,
        can_mutate.then_some(SettingsAction::SubmitAddPrinter),
        hovered,
        s,
        border_w,
        &mut next_shell_hit,
        shell_hits,
    );
    let footer_row = build_modal_footer(vec![cancel_btn, add_btn], s);
    let modal_shell =
        build_modal_shell(theme, header_row, footer_row, error, 500.0, 520.0, w, h, s, border_w);

    let mut body_sections = Vec::new();
    body_sections.push(section_header_row(theme, "Discovered Printers", None, s));

    if state.discovering {
        body_sections.push(grouped_card(
            theme,
            vec![card_row(
                vec![text_node(
                    "Scanning for local and network printers...",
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

    if let Some(err) = state
        .discovery_error
        .as_deref()
        .filter(|e| !e.trim().is_empty())
    {
        body_sections.push(build_notice_card(
            theme,
            "Discovery Unavailable",
            &format!("{err} — you can still enter a printer URI manually below."),
            WARNING_AMBER,
            fade_rgba(WARNING_AMBER, 0.14),
            WARNING_AMBER,
            s,
            border_w,
        ));
    }

    if !state.discovered.is_empty() {
        let current_uri = uri.text().trim();
        let rows: Vec<UiNode> = state
            .discovered
            .iter()
            .map(|dev| {
                build_discovered_device_row(
                    theme,
                    dev,
                    current_uri,
                    hovered,
                    s,
                    border_w,
                    &mut next_body_hit,
                    body_hits,
                )
            })
            .collect();
        body_sections.push(grouped_card(theme, rows, s, border_w));
    } else if !state.discovering && state.discovery_error.is_none() {
        body_sections.push(grouped_card(
            theme,
            vec![card_row(
                vec![text_node(
                    "No printers discovered yet — click Scan Again or enter a URI below.",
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

    body_sections.push(section_header_row(theme, "Manual Setup", None, s));
    body_sections.push(build_labeled_text_input(
        theme,
        "Printer URI",
        "ipp://192.168.1.50/ipp/print",
        uri,
        focused == AddPrinterField::Uri,
        SettingsAction::FocusAddPrinterField(AddPrinterField::Uri),
        hovered,
        s,
        border_w,
        &mut next_body_hit,
        body_hits,
    ));
    body_sections.push(build_labeled_text_input(
        theme,
        "Queue Name",
        "Office_Printer",
        name,
        focused == AddPrinterField::Name,
        SettingsAction::FocusAddPrinterField(AddPrinterField::Name),
        hovered,
        s,
        border_w,
        &mut next_body_hit,
        body_hits,
    ));
    body_sections.push(build_labeled_text_input(
        theme,
        "Location (optional)",
        "Desk / Home Office",
        location,
        focused == AddPrinterField::Location,
        SettingsAction::FocusAddPrinterField(AddPrinterField::Location),
        hovered,
        s,
        border_w,
        &mut next_body_hit,
        body_hits,
    ));

    let trimmed_uri = uri.text().trim();
    let supports_everywhere = uri_supports_everywhere(trimmed_uri);
    body_sections.push(section_header_row(theme, "Driver / PPD", None, s));
    if supports_everywhere && selected_ppd.is_none() {
        body_sections.push(text_node(
            "Using IPP Everywhere (automatic) — or choose a specific driver below",
            theme,
            11.5 * s,
            false,
            theme.muted,
        ));
    } else if !trimmed_uri.is_empty() && !supports_everywhere && selected_ppd.is_none() {
        body_sections.push(text_node(
            "Non-IPP URI requires selecting a driver/PPD below",
            theme,
            11.5 * s,
            false,
            WARNING_AMBER,
        ));
    }
    body_sections.extend(build_ppd_picker_section(
        theme,
        state,
        ppd_search,
        focused == AddPrinterField::PpdSearch,
        SettingsAction::FocusAddPrinterField(AddPrinterField::PpdSearch),
        selected_ppd,
        SettingsAction::SelectAddPrinterPpd,
        "Clear selection",
        supports_everywhere,
        hovered,
        s,
        border_w,
        spinner_frame,
        &mut next_body_hit,
        body_hits,
    ));

    (modal_shell, build_modal_body(body_sections, s))
}

/// Filter `entries` by case-insensitive whitespace-separated terms matching
/// `make_and_model` or `name`, returning `(visible_slice_refs, total_match_count)`.
pub fn filter_ppds<'a>(
    entries: &'a [PpdEntry],
    query: &str,
    max_results: usize,
) -> (Vec<&'a PpdEntry>, usize) {
    let terms: Vec<String> = query
        .split_ascii_whitespace()
        .map(str::to_lowercase)
        .collect();
    let mut visible = Vec::new();
    let mut total = 0;

    for entry in entries {
        let matches = if terms.is_empty() {
            true
        } else {
            let model_lower = entry.make_and_model.to_lowercase();
            let name_lower = entry.name.to_lowercase();
            terms
                .iter()
                .all(|term| model_lower.contains(term) || name_lower.contains(term))
        };
        if matches {
            total += 1;
            if visible.len() < max_results {
                visible.push(entry);
            }
        }
    }

    (visible, total)
}

#[allow(clippy::too_many_arguments)]
fn build_ppd_picker_section(
    theme: &ThemeConfig,
    state: &PrintersState,
    ppd_search: &TextInput,
    is_search_focused: bool,
    focus_search_action: SettingsAction,
    selected_ppd: Option<&str>,
    select_ppd_action: fn(Option<String>) -> SettingsAction,
    clear_label: &str,
    show_everywhere_shortcut: bool,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    spinner_frame: u8,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    let mut nodes = Vec::new();

    nodes.push(build_labeled_text_input(
        theme,
        "Driver / PPD Search",
        "Search drivers...",
        ppd_search,
        is_search_focused,
        focus_search_action,
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    ));

    let mut action_pills = Vec::new();
    if state.ppds.entries.is_empty() && !state.ppds_loading {
        action_pills.push(pill_button(
            theme,
            "Load Drivers",
            false,
            Some(SettingsAction::LoadPrinterPpds),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }
    if show_everywhere_shortcut {
        action_pills.push(pill_button(
            theme,
            "IPP Everywhere (driverless)",
            selected_ppd == Some("everywhere"),
            Some(select_ppd_action(Some("everywhere".to_string()))),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }
    if selected_ppd.is_some() {
        action_pills.push(pill_button(
            theme,
            clear_label,
            false,
            Some(select_ppd_action(None)),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }

    if !action_pills.is_empty() {
        nodes.push(UiNode {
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
            content: UiContent::Container(action_pills),
        });
    }

    if let Some(ppd) = selected_ppd {
        nodes.push(text_node(
            format!("Selected driver: {ppd}"),
            theme,
            11.5 * s,
            false,
            theme.highlight,
        ));
    }

    if state.ppds_loading {
        let glyph = SPINNER_FRAMES[(spinner_frame as usize) % SPINNER_FRAMES.len()];
        nodes.push(grouped_card(
            theme,
            vec![card_row(
                vec![text_node(
                    format!("{glyph} Loading printer drivers..."),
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

    if let Some(err) = state.ppds_error.as_deref().filter(|e| !e.trim().is_empty()) {
        nodes.push(build_notice_card(
            theme,
            "Driver List Unavailable",
            err,
            WARNING_AMBER,
            fade_rgba(WARNING_AMBER, 0.14),
            WARNING_AMBER,
            s,
            border_w,
        ));
    }

    if !state.ppds.entries.is_empty() {
        let (visible, total) =
            filter_ppds(&state.ppds.entries, ppd_search.text(), MAX_VISIBLE_PPD_ROWS);
        if total == 0 {
            nodes.push(grouped_card(
                theme,
                vec![card_row(
                    vec![text_node(
                        "No matching drivers found.",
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
        } else {
            let shown = visible.len();
            let rows: Vec<UiNode> = visible
                .into_iter()
                .map(|ppd| {
                    let is_selected = selected_ppd == Some(ppd.name.as_str());
                    let action = select_ppd_action(Some(ppd.name.clone()));
                    let is_hovered = is_action_hovered(hovered, &action);
                    let hit_id = alloc_hit(next_hit_id, hits, action);

                    let title = if ppd.make_and_model.trim().is_empty() {
                        ppd.name.as_str()
                    } else {
                        ppd.make_and_model.trim()
                    };

                    let fill = if is_selected {
                        fade_rgba(theme.highlight, 0.14)
                    } else if is_hovered {
                        fade_rgba(theme.text, 0.06)
                    } else {
                        zero_rgba()
                    };

                    let mut row_children = vec![growing_column(
                        vec![
                            text_node(title, theme, 12.0 * s, is_selected, theme.text),
                            text_node(&ppd.name, theme, 10.5 * s, false, theme.muted),
                        ],
                        2.0 * s,
                    )];
                    if is_selected {
                        row_children.push(status_pill(
                            theme,
                            "Selected",
                            theme.highlight,
                            fade_rgba(theme.highlight, 0.2),
                            theme.highlight,
                            s,
                            border_w,
                        ));
                    }

                    let mut row = card_row(row_children, s);
                    row.background =
                        UiBackground::RoundedRect(rounded_style(fill, 0.0, 0.0, zero_rgba()));
                    row.hit_id = Some(hit_id);
                    row
                })
                .collect();

            nodes.push(grouped_card(theme, rows, s, border_w));
            if total > shown {
                nodes.push(text_node(
                    format!("Showing first {shown} of {total} matching drivers — type to refine"),
                    theme,
                    11.0 * s,
                    false,
                    theme.muted,
                ));
            }
        }
    }

    nodes
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_printer_details_modal(
    theme: &ThemeConfig,
    state: &PrintersState,
    printer_name: &str,
    info: &TextInput,
    location: &TextInput,
    device_uri: &TextInput,
    shared: bool,
    ppd_search: &TextInput,
    selected_ppd: Option<&str>,
    focused: PrinterDetailsField,
    error: Option<&str>,
    hovered: Option<&HoverTarget>,
    w: f32,
    h: f32,
    s: f32,
    border_w: f32,
    spinner_frame: u8,
    shell_hits: &mut HashMap<HitId, SettingsAction>,
    body_hits: &mut HashMap<HitId, SettingsAction>,
) -> (UiNode, UiNode) {
    shell_hits.insert(HIT_MODAL_BACKDROP, SettingsAction::CancelModal);
    let mut next_shell_hit = FIRST_MODAL_HIT_ID;
    let mut next_body_hit = FIRST_MODAL_BODY_HIT_ID;

    let header_row = setting_header(theme, "Printer Details", Some(printer_name), s);
    let cancel_btn = pill_button(
        theme,
        "Cancel",
        false,
        Some(SettingsAction::CancelModal),
        hovered,
        s,
        border_w,
        &mut next_shell_hit,
        shell_hits,
    );
    let can_mutate = can_mutate_printers(state);
    let save_btn = pill_button(
        theme,
        "Save Details",
        true,
        can_mutate.then_some(SettingsAction::SubmitPrinterDetails),
        hovered,
        s,
        border_w,
        &mut next_shell_hit,
        shell_hits,
    );
    let footer_row = build_modal_footer(vec![cancel_btn, save_btn], s);
    let modal_shell =
        build_modal_shell(theme, header_row, footer_row, error, 520.0, 540.0, w, h, s, border_w);

    let mut body_sections = Vec::new();
    body_sections.push(build_labeled_text_input(
        theme,
        "Description",
        "Printer description",
        info,
        focused == PrinterDetailsField::Info,
        SettingsAction::FocusPrinterDetailsField(PrinterDetailsField::Info),
        hovered,
        s,
        border_w,
        &mut next_body_hit,
        body_hits,
    ));
    body_sections.push(build_labeled_text_input(
        theme,
        "Location",
        "Desk / Room",
        location,
        focused == PrinterDetailsField::Location,
        SettingsAction::FocusPrinterDetailsField(PrinterDetailsField::Location),
        hovered,
        s,
        border_w,
        &mut next_body_hit,
        body_hits,
    ));
    body_sections.push(build_labeled_text_input(
        theme,
        "Device URI",
        "ipp://192.168.1.50/ipp/print",
        device_uri,
        focused == PrinterDetailsField::DeviceUri,
        SettingsAction::FocusPrinterDetailsField(PrinterDetailsField::DeviceUri),
        hovered,
        s,
        border_w,
        &mut next_body_hit,
        body_hits,
    ));

    let share_toggle = toggle_switch(
        theme,
        shared,
        SettingsAction::TogglePrinterDetailsShared,
        hovered,
        s,
        border_w,
        &mut next_body_hit,
        body_hits,
    );
    body_sections.push(grouped_card(
        theme,
        vec![card_row(
            vec![row_with_control(
                theme,
                "Share on local network",
                Some("Allow other devices on the network to print to this printer."),
                share_toggle,
                s,
            )],
            s,
        )],
        s,
        border_w,
    ));

    body_sections.push(section_header_row(theme, "Driver / PPD", None, s));
    body_sections.extend(build_ppd_picker_section(
        theme,
        state,
        ppd_search,
        focused == PrinterDetailsField::PpdSearch,
        SettingsAction::FocusPrinterDetailsField(PrinterDetailsField::PpdSearch),
        selected_ppd,
        SettingsAction::SelectPrinterDetailsPpd,
        "Keep current driver",
        true,
        hovered,
        s,
        border_w,
        spinner_frame,
        &mut next_body_hit,
        body_hits,
    ));

    (modal_shell, build_modal_body(body_sections, s))
}

#[allow(clippy::too_many_arguments)]
fn build_discovered_device_row(
    theme: &ThemeConfig,
    device: &DiscoveredDevice,
    current_uri: &str,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let title = if !device.info.trim().is_empty() {
        device.info.trim()
    } else if !device.make_and_model.trim().is_empty() {
        device.make_and_model.trim()
    } else {
        device.uri.as_str()
    };

    let selected = !current_uri.is_empty() && current_uri == device.uri.trim();
    let info = if device.info.trim().is_empty() {
        device.make_and_model.clone()
    } else {
        device.info.clone()
    };
    let action = SettingsAction::SelectDiscoveredPrinter {
        uri: device.uri.clone(),
        info,
        location: device.location.clone(),
    };
    let is_hovered = is_action_hovered(hovered, &action);
    let hit_id = alloc_hit(next_hit_id, hits, action);

    let mut sub_parts = Vec::new();
    if !device.make_and_model.trim().is_empty() && device.make_and_model.trim() != title {
        sub_parts.push(device.make_and_model.trim());
    }
    if !device.location.trim().is_empty() {
        sub_parts.push(device.location.trim());
    }
    if device.uri != title {
        sub_parts.push(device.uri.as_str());
    }
    let subtitle = if sub_parts.is_empty() { device.uri.clone() } else { sub_parts.join(" · ") };

    let badge = if selected {
        status_pill(
            theme,
            "Selected",
            theme.highlight,
            fade_rgba(theme.highlight, 0.2),
            theme.highlight,
            s,
            border_w,
        )
    } else if device.supports_everywhere() {
        status_pill(
            theme,
            "IPP Everywhere",
            theme.secondary_text,
            fade_rgba(theme.text, 0.05),
            fade_rgba(theme.text, 0.12),
            s,
            border_w,
        )
    } else {
        status_pill(
            theme,
            "Requires driver",
            theme.secondary_text,
            fade_rgba(theme.text, 0.05),
            fade_rgba(theme.text, 0.12),
            s,
            border_w,
        )
    };

    let fill = if selected {
        fade_rgba(theme.highlight, 0.14)
    } else if is_hovered {
        fade_rgba(theme.text, 0.06)
    } else {
        zero_rgba()
    };

    let mut row = card_row(
        vec![
            growing_column(
                vec![
                    text_node(title, theme, 12.5 * s, selected, theme.text),
                    text_node(subtitle, theme, 11.0 * s, false, theme.muted),
                ],
                3.0 * s,
            ),
            badge,
        ],
        s,
    );
    row.background = UiBackground::RoundedRect(rounded_style(fill, 0.0, 0.0, zero_rgba()));
    row.hit_id = Some(hit_id);
    row
}

#[allow(clippy::too_many_arguments)]
fn build_labeled_text_input(
    theme: &ThemeConfig,
    label: &str,
    placeholder: &str,
    input: &TextInput,
    is_focused: bool,
    focus_action: SettingsAction,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let is_hovered = is_action_hovered(hovered, &focus_action);
    let hit_id = alloc_hit(next_hit_id, hits, focus_action);

    let border_color = if is_focused {
        theme.highlight
    } else if is_hovered {
        fade_rgba(theme.highlight, 0.55)
    } else {
        theme.accent
    };
    let input_border_w = if is_focused { (1.5 * s).max(1.5) } else { border_w };

    let label_node = text_node(
        label,
        theme,
        11.5 * s,
        is_focused,
        if is_focused { theme.text } else { theme.secondary_text },
    );

    let input_box = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(36.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(12.0 * s),
                right: LengthPercentage::length(12.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(input_border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            recessed_input_fill(theme.background),
            8.0 * s,
            input_border_w,
            border_color,
        )),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![modal_input_content(
            theme,
            input,
            placeholder,
            is_focused,
            false,
            s,
        )]),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(4.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![label_node, input_box]),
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
        assert!(texts.iter().any(|t| t == "Options"));
        assert!(texts.iter().any(|t| t == "Details"));
        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::OpenPrinterOptions("Office_Laser".into())));
        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::OpenPrinterDetails("Office_Laser".into())));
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

    #[test]
    fn sanitize_queue_name_cleans_invalid_cups_chars() {
        assert_eq!(sanitize_queue_name("Office Laser"), "Office_Laser");
        assert_eq!(sanitize_queue_name("HP/Laser#2?"), "HP_Laser_2");
        assert_eq!(sanitize_queue_name("  _foo / bar_  "), "foo___bar");
        assert_eq!(sanitize_queue_name(""), "printer");
        assert_eq!(sanitize_queue_name("///###???   "), "printer");
        let long = "a".repeat(80);
        assert_eq!(sanitize_queue_name(&long).chars().count(), 64);
    }

    #[test]
    fn add_printer_modal_renders_ipp_clickable_and_non_ipp_muted() {
        let theme = ThemeConfig::default();
        let state = PrintersState {
            discovered: vec![
                DiscoveredDevice {
                    uri: "ipp://192.168.1.50/ipp/print".into(),
                    info: "Brother HL-L2350DW".into(),
                    make_and_model: "Brother HL-L2350DW series".into(),
                    location: "Study".into(),
                    ..Default::default()
                },
                DiscoveredDevice {
                    uri: "socket://192.168.1.99:9100".into(),
                    info: "Legacy JetDirect".into(),
                    ..Default::default()
                },
            ],
            discovery_error: Some("Polkit cancelled".into()),
            ..Default::default()
        };
        let mut uri = TextInput::new(256);
        uri.set_text("socket://192.168.1.88:9100");
        let name = TextInput::new(64);
        let location = TextInput::new(128);
        let ppd_search = TextInput::new(128);
        let mut shell_hits = HashMap::new();
        let mut body_hits = HashMap::new();

        let (shell, body) = build_add_printer_modal(
            &theme,
            &state,
            &uri,
            &name,
            &location,
            &ppd_search,
            None,
            AddPrinterField::Uri,
            Some("Invalid URI"),
            None,
            920.0,
            640.0,
            1.0,
            1.0,
            0,
            &mut shell_hits,
            &mut body_hits,
        );

        let shell_texts = collect_all_texts(&[shell]);
        let body_texts = collect_all_texts(&[body]);
        assert!(shell_texts.iter().any(|t| t == "Add Printer"));
        assert!(shell_texts.iter().any(|t| t == "Invalid URI"));
        assert!(body_texts
            .iter()
            .any(|t| t
                .contains("Polkit cancelled — you can still enter a printer URI manually below.")));
        assert!(body_texts.iter().any(|t| t == "IPP Everywhere"));
        assert!(body_texts.iter().any(|t| t == "Requires driver"));
        assert!(body_texts
            .iter()
            .any(|t| t == "Non-IPP URI requires selecting a driver/PPD below"));

        assert!(body_hits.values().any(|a| {
            matches!(
                a,
                SettingsAction::SelectDiscoveredPrinter { uri, .. }
                    if uri == "ipp://192.168.1.50/ipp/print"
            )
        }));
        assert!(body_hits.values().any(|a| {
            matches!(
                a,
                SettingsAction::SelectDiscoveredPrinter { uri, .. }
                    if uri == "socket://192.168.1.99:9100"
            )
        }));
        assert!(body_hits
            .values()
            .any(|a| *a == SettingsAction::FocusAddPrinterField(AddPrinterField::Uri)));
        assert!(body_hits
            .values()
            .any(|a| *a == SettingsAction::FocusAddPrinterField(AddPrinterField::Name)));
        assert!(body_hits
            .values()
            .any(|a| *a == SettingsAction::FocusAddPrinterField(AddPrinterField::Location)));
        assert!(body_hits
            .values()
            .any(|a| *a == SettingsAction::FocusAddPrinterField(AddPrinterField::PpdSearch)));
        assert!(body_hits
            .values()
            .any(|a| *a == SettingsAction::LoadPrinterPpds));
    }

    #[test]
    fn format_option_value_label_formats_known_ipp_values() {
        assert_eq!(format_option_value_label("media", "iso_a4_210x297mm"), "A4");
        assert_eq!(format_option_value_label("media", "iso_a5_148x210mm"), "A5");
        assert_eq!(format_option_value_label("media", "iso_a3_297x420mm"), "A3");
        assert_eq!(format_option_value_label("media", "na_letter_8.5x11in"), "Letter");
        assert_eq!(format_option_value_label("media", "na_legal_8.5x14in"), "Legal");
        assert_eq!(format_option_value_label("media", "na_executive_7.25x10.5in"), "Executive");
        assert_eq!(format_option_value_label("media", "na_index-4x6_4x6in"), "4×6 in");
        assert_eq!(format_option_value_label("media", "custom_size"), "custom_size");

        assert_eq!(format_option_value_label("sides", "one-sided"), "Off");
        assert_eq!(format_option_value_label("sides", "two-sided-long-edge"), "Long Edge");
        assert_eq!(format_option_value_label("sides", "two-sided-short-edge"), "Short Edge");

        assert_eq!(format_option_value_label("print-color-mode", "color"), "Color");
        assert_eq!(format_option_value_label("print-color-mode", "monochrome"), "Monochrome");
        assert_eq!(format_option_value_label("print-color-mode", "auto"), "Auto");

        assert_eq!(format_option_value_label("orientation-requested", "3"), "Portrait");
        assert_eq!(format_option_value_label("orientation-requested", "4"), "Landscape");
        assert_eq!(format_option_value_label("orientation-requested", "5"), "Reverse Landscape");
        assert_eq!(format_option_value_label("orientation-requested", "6"), "Reverse Portrait");

        assert_eq!(format_option_value_label("print-quality", "3"), "Draft");
        assert_eq!(format_option_value_label("print-quality", "4"), "Normal");
        assert_eq!(format_option_value_label("print-quality", "5"), "High");

        assert_eq!(format_option_value_label("printer-resolution", "600dpi"), "600dpi");
    }

    #[test]
    fn printer_options_modal_renders_loading_empty_and_option_groups() {
        let theme = ThemeConfig::default();

        // 1. Loading state shows spinner message.
        let loading_state = PrintersState {
            options_loading_for: Some("Office_Laser".into()),
            ..Default::default()
        };
        let mut modal_hits = HashMap::new();
        let mut body_hits = HashMap::new();
        let (_shell, loading_body) = build_printer_options_modal(
            &theme,
            "Office_Laser",
            &BTreeMap::new(),
            None,
            &loading_state,
            None,
            920.0,
            640.0,
            1.0,
            1.0,
            0,
            &mut modal_hits,
            &mut body_hits,
        );
        let loading_texts = collect_all_texts(&[loading_body]);
        assert!(loading_texts
            .iter()
            .any(|t| t.contains("Loading printing options...")));

        // 2. Empty supported options shows fallback message.
        let mut empty_state = PrintersState::default();
        empty_state
            .loaded_options
            .insert("Office_Laser".into(), PrinterOptions::default());
        modal_hits.clear();
        body_hits.clear();
        let (_shell, empty_body) = build_printer_options_modal(
            &theme,
            "Office_Laser",
            &BTreeMap::new(),
            None,
            &empty_state,
            None,
            920.0,
            640.0,
            1.0,
            1.0,
            0,
            &mut modal_hits,
            &mut body_hits,
        );
        let empty_texts = collect_all_texts(&[empty_body]);
        assert!(empty_texts
            .iter()
            .any(|t| t == "This printer does not report configurable IPP options."));

        // 3. Populated options render group headers, formatted labels, error banner, and hit actions.
        let mut populated = PrintersState::default();
        populated.loaded_options.insert(
            "Office_Laser".into(),
            PrinterOptions {
                printer_name: "Office_Laser".into(),
                media_supported: vec!["iso_a4_210x297mm".into(), "na_letter_8.5x11in".into()],
                media_default: Some("iso_a4_210x297mm".into()),
                sides_supported: vec!["one-sided".into(), "two-sided-long-edge".into()],
                sides_default: Some("one-sided".into()),
                ..Default::default()
            },
        );
        let mut pending = BTreeMap::new();
        pending.insert("sides".into(), "two-sided-long-edge".into());
        modal_hits.clear();
        body_hits.clear();
        let (shell, body) = build_printer_options_modal(
            &theme,
            "Office_Laser",
            &pending,
            Some("Save failed"),
            &populated,
            None,
            920.0,
            640.0,
            1.0,
            1.0,
            0,
            &mut modal_hits,
            &mut body_hits,
        );
        let shell_texts = collect_all_texts(&[shell]);
        let body_texts = collect_all_texts(&[body]);
        assert!(shell_texts.iter().any(|t| t == "Printing Options"));
        assert!(shell_texts.iter().any(|t| t == "Save failed"));
        assert!(shell_texts.iter().any(|t| t == "Save Options"));
        assert!(body_texts.iter().any(|t| t == "Paper Size"));
        assert!(body_texts.iter().any(|t| t == "Two-Sided"));
        assert!(!body_texts.iter().any(|t| t == "Color Mode"));
        assert!(body_texts.iter().any(|t| t == "A4"));
        assert!(body_texts.iter().any(|t| t == "Long Edge"));
        assert!(modal_hits
            .values()
            .any(|a| *a == SettingsAction::SubmitPrinterOptions));
        assert!(modal_hits
            .values()
            .any(|a| *a == SettingsAction::CancelModal));
        assert!(body_hits.values().any(|a| {
            *a == SettingsAction::SelectPrinterOption {
                key: "media".into(),
                value: "na_letter_8.5x11in".into(),
            }
        }));
    }

    #[test]
    fn filter_ppds_matches_multi_term_case_insensitive_and_caps_results() {
        let entries: Vec<PpdEntry> = (0..55)
            .map(|i| PpdEntry {
                name: format!("drv:///sample.drv/brother_hl_{i:02}.ppd"),
                make_and_model: if i < 45 {
                    format!("Brother HL-L2350DW Series #{i:02}")
                } else {
                    format!("HP LaserJet Pro #{i:02}")
                },
                ..Default::default()
            })
            .collect();

        // Multi-term case-insensitive match across make_and_model and name, capped to 40.
        let (visible, total) = filter_ppds(&entries, "brother   HL_1", MAX_VISIBLE_PPD_ROWS);
        assert_eq!(total, 10);
        assert_eq!(visible.len(), 10);
        assert!(visible.iter().all(|e| e.name.contains("brother_hl_1")));

        // Empty query returns all 55 in total count, capped at MAX_VISIBLE_PPD_ROWS.
        let (all_visible, all_total) = filter_ppds(&entries, "   ", MAX_VISIBLE_PPD_ROWS);
        assert_eq!(all_total, 55);
        assert_eq!(all_visible.len(), MAX_VISIBLE_PPD_ROWS);

        // No match returns empty + 0.
        let (none_visible, none_total) =
            filter_ppds(&entries, "epson stylus", MAX_VISIBLE_PPD_ROWS);
        assert!(none_visible.is_empty());
        assert_eq!(none_total, 0);
    }

    #[test]
    fn printer_details_modal_renders_fields_toggle_and_ppd_picker() {
        use std::sync::Arc;

        let theme = ThemeConfig::default();
        let mut info = TextInput::new(128);
        info.set_text("Front Desk Laser");
        let mut location = TextInput::new(128);
        location.set_text("Reception");
        let mut device_uri = TextInput::new(256);
        device_uri.set_text("ipp://192.168.1.50/ipp/print");
        let mut ppd_search = TextInput::new(128);

        // 1. Empty PPD catalog exposes Load Drivers button.
        let empty_state = PrintersState::default();
        let mut shell_hits = HashMap::new();
        let mut body_hits = HashMap::new();
        let (shell, body) = build_printer_details_modal(
            &theme,
            &empty_state,
            "Office_Laser",
            &info,
            &location,
            &device_uri,
            true,
            &ppd_search,
            None,
            PrinterDetailsField::Info,
            None,
            None,
            920.0,
            640.0,
            1.0,
            1.0,
            0,
            &mut shell_hits,
            &mut body_hits,
        );
        let shell_texts = collect_all_texts(&[shell]);
        let body_texts = collect_all_texts(&[body]);
        assert!(shell_texts.iter().any(|t| t == "Printer Details"));
        assert!(shell_texts.iter().any(|t| t == "Save Details"));
        assert!(body_texts.iter().any(|t| t == "Load Drivers"));
        assert!(body_texts
            .iter()
            .any(|t| t == "IPP Everywhere (driverless)"));
        assert!(body_texts.iter().any(|t| t == "Share on local network"));
        assert!(body_hits
            .values()
            .any(|a| *a == SettingsAction::LoadPrinterPpds));
        assert!(body_hits
            .values()
            .any(|a| *a == SettingsAction::TogglePrinterDetailsShared));
        assert!(body_hits.values().any(|a| {
            *a == SettingsAction::SelectPrinterDetailsPpd(Some("everywhere".to_string()))
        }));
        assert!(shell_hits
            .values()
            .any(|a| *a == SettingsAction::SubmitPrinterDetails));

        // 2. Populated >40 PPDs caps visible rows and shows cap notice + Keep current driver.
        let ppds: Vec<PpdEntry> = (0..50)
            .map(|i| PpdEntry {
                name: format!("drv:///sample.drv/model_{i:02}.ppd"),
                make_and_model: format!("Sample Model {i:02}"),
                ..Default::default()
            })
            .collect();
        let populated_state = PrintersState {
            ppds: crate::printers::PpdCatalog { generation: 1, entries: Arc::new(ppds) },
            ppds_error: Some("Partial driver list".into()),
            ..Default::default()
        };
        shell_hits.clear();
        body_hits.clear();
        let (_shell, cap_body) = build_printer_details_modal(
            &theme,
            &populated_state,
            "Office_Laser",
            &info,
            &location,
            &device_uri,
            false,
            &ppd_search,
            Some("drv:///sample.drv/model_01.ppd"),
            PrinterDetailsField::PpdSearch,
            Some("Invalid URI"),
            None,
            920.0,
            640.0,
            1.0,
            1.0,
            0,
            &mut shell_hits,
            &mut body_hits,
        );
        let cap_texts = collect_all_texts(&[cap_body]);
        assert!(cap_texts.iter().any(|t| t == "Keep current driver"));
        assert!(cap_texts
            .iter()
            .any(|t| t == "Showing first 40 of 50 matching drivers — type to refine"));
        assert!(cap_texts.iter().any(|t| t == "Partial driver list"));
        assert!(body_hits
            .values()
            .any(|a| *a == SettingsAction::SelectPrinterDetailsPpd(None)));

        // 3. Unmatched search query shows No matching drivers found.
        ppd_search.set_text("nonexistent_driver");
        shell_hits.clear();
        body_hits.clear();
        let (_shell, no_match_body) = build_printer_details_modal(
            &theme,
            &populated_state,
            "Office_Laser",
            &info,
            &location,
            &device_uri,
            false,
            &ppd_search,
            None,
            PrinterDetailsField::PpdSearch,
            None,
            None,
            920.0,
            640.0,
            1.0,
            1.0,
            0,
            &mut shell_hits,
            &mut body_hits,
        );
        let no_match_texts = collect_all_texts(&[no_match_body]);
        assert!(no_match_texts
            .iter()
            .any(|t| t == "No matching drivers found."));
    }

    #[test]
    fn printers_page_disables_mutations_when_busy_or_read_only() {
        let theme = ThemeConfig::default();
        let printers = vec![
            PrinterInfo {
                name: "Default_Laser".into(),
                is_default: true,
                state: PrinterState::Idle,
                is_accepting_jobs: true,
                ..Default::default()
            },
            PrinterInfo {
                name: "Secondary_Inkjet".into(),
                is_default: false,
                state: PrinterState::Stopped,
                is_accepting_jobs: false,
                ..Default::default()
            },
        ];
        let jobs = vec![
            PrintJob {
                id: 10,
                printer_name: "Default_Laser".into(),
                title: "PendingDoc".into(),
                state: JobState::Pending,
                ..Default::default()
            },
            PrintJob {
                id: 11,
                printer_name: "Default_Laser".into(),
                title: "HeldDoc".into(),
                state: JobState::PendingHeld,
                ..Default::default()
            },
            PrintJob {
                id: 12,
                printer_name: "Default_Laser".into(),
                title: "StoppedDoc".into(),
                state: JobState::ProcessingStopped,
                ..Default::default()
            },
        ];

        // 1. Busy locks all controls including Refresh and Test Page.
        let busy_state = PrintersState {
            service_status: PrintersServiceStatus::Available,
            cups_pk_helper_available: Some(true),
            busy: true,
            discovering: true,
            printers: printers.clone(),
            jobs: jobs.clone(),
            ..Default::default()
        };
        let mut busy_hits = HashMap::new();
        let mut next_hit = 1000;
        let _nodes = build_printers_page(
            &theme,
            &busy_state,
            Some("Default_Laser"),
            None,
            1.0,
            1.0,
            0,
            &mut next_hit,
            &mut busy_hits,
        );
        assert!(busy_hits
            .values()
            .all(|a| *a == SettingsAction::CancelRemovePrinter));
        assert!(busy_hits.contains_key(&HitId(1000)));
        assert!(!busy_hits
            .values()
            .any(|a| *a == SettingsAction::RefreshPrinters));
        assert!(!busy_hits
            .values()
            .any(|a| *a == SettingsAction::OpenAddPrinterModal));
        assert!(!busy_hits
            .values()
            .any(|a| matches!(a, SettingsAction::PrintTestPage(_))));
        assert!(!busy_hits
            .values()
            .any(|a| matches!(a, SettingsAction::ConfirmRemovePrinter(_))));

        // 2. Read-only mode locks helper mutations and job actions, but keeps Refresh and Test Page enabled.
        let read_only_state = PrintersState {
            service_status: PrintersServiceStatus::Available,
            cups_pk_helper_available: Some(false),
            busy: false,
            printers,
            jobs,
            ..Default::default()
        };
        let mut ro_hits = HashMap::new();
        next_hit = 1000;
        let _nodes = build_printers_page(
            &theme,
            &read_only_state,
            Some("Default_Laser"),
            None,
            1.0,
            1.0,
            0,
            &mut next_hit,
            &mut ro_hits,
        );
        assert!(ro_hits
            .values()
            .any(|a| *a == SettingsAction::RefreshPrinters));
        assert!(ro_hits
            .values()
            .any(|a| *a == SettingsAction::PrintTestPage("Default_Laser".into())));
        assert!(ro_hits
            .values()
            .any(|a| *a == SettingsAction::PrintTestPage("Secondary_Inkjet".into())));
        assert!(ro_hits
            .values()
            .any(|a| *a == SettingsAction::CancelRemovePrinter));
        assert!(!ro_hits
            .values()
            .any(|a| *a == SettingsAction::OpenAddPrinterModal));
        assert!(!ro_hits
            .values()
            .any(|a| matches!(a, SettingsAction::SetDefaultPrinter(_))));
        assert!(!ro_hits
            .values()
            .any(|a| matches!(a, SettingsAction::SetPrinterEnabled { .. })));
        assert!(!ro_hits
            .values()
            .any(|a| matches!(a, SettingsAction::OpenPrinterOptions(_))));
        assert!(!ro_hits
            .values()
            .any(|a| matches!(a, SettingsAction::OpenPrinterDetails(_))));
        assert!(!ro_hits
            .values()
            .any(|a| matches!(a, SettingsAction::RequestRemovePrinter(_))));
        assert!(!ro_hits
            .values()
            .any(|a| matches!(a, SettingsAction::ConfirmRemovePrinter(_))));
        assert!(!ro_hits
            .values()
            .any(|a| matches!(a, SettingsAction::HoldPrintJob(_))));
        assert!(!ro_hits
            .values()
            .any(|a| matches!(a, SettingsAction::ResumePrintJob(_))));
        assert!(!ro_hits
            .values()
            .any(|a| matches!(a, SettingsAction::RestartPrintJob(_))));
        assert!(!ro_hits
            .values()
            .any(|a| matches!(a, SettingsAction::CancelPrintJob(_))));

        // 3. Modals disable Scan Again while discovering and disable Submit while busy or read-only.
        let uri = TextInput::new(256);
        let name = TextInput::new(64);
        let location = TextInput::new(128);
        let ppd_search = TextInput::new(128);
        let info = TextInput::new(128);
        let device_uri = TextInput::new(256);

        for locked in [&busy_state, &read_only_state] {
            let mut shell_hits = HashMap::new();
            let mut body_hits = HashMap::new();
            let _ = build_add_printer_modal(
                &theme,
                locked,
                &uri,
                &name,
                &location,
                &ppd_search,
                None,
                AddPrinterField::Uri,
                None,
                None,
                920.0,
                640.0,
                1.0,
                1.0,
                0,
                &mut shell_hits,
                &mut body_hits,
            );
            assert!(!shell_hits
                .values()
                .any(|a| *a == SettingsAction::SubmitAddPrinter));
            if locked.discovering {
                assert!(!shell_hits
                    .values()
                    .any(|a| *a == SettingsAction::DiscoverPrinters));
            } else {
                assert!(shell_hits
                    .values()
                    .any(|a| *a == SettingsAction::DiscoverPrinters));
            }

            shell_hits.clear();
            body_hits.clear();
            let _ = build_printer_options_modal(
                &theme,
                "Default_Laser",
                &BTreeMap::new(),
                None,
                locked,
                None,
                920.0,
                640.0,
                1.0,
                1.0,
                0,
                &mut shell_hits,
                &mut body_hits,
            );
            assert!(!shell_hits
                .values()
                .any(|a| *a == SettingsAction::SubmitPrinterOptions));

            shell_hits.clear();
            body_hits.clear();
            let _ = build_printer_details_modal(
                &theme,
                locked,
                "Default_Laser",
                &info,
                &location,
                &device_uri,
                false,
                &ppd_search,
                None,
                PrinterDetailsField::Info,
                None,
                None,
                920.0,
                640.0,
                1.0,
                1.0,
                0,
                &mut shell_hits,
                &mut body_hits,
            );
            assert!(!shell_hits
                .values()
                .any(|a| *a == SettingsAction::SubmitPrinterDetails));
        }
    }
}
