use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, FlexWrap,
    JustifyContent, LengthPercentage, Size, Style,
};

use crate::{
    config::{Rgba, ThemeConfig},
    dbus::{FingerprintEnrollPhase, FingerprintState},
    fprintd::{finger_display_name, FPRINT_FINGERS},
    ui::layout::{fade_rgba, HitId, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        alloc_hit, card_row, ghost_button, grouped_card, growing_column, icon_badge, icon_leading,
        is_action_hovered, mono_text_node, pill_button, rounded_style, section_group,
        section_header_row, select_row, setting_header, status_pill, text_node, uniform_padding,
        zero_rgba,
    },
    DropdownId, DropdownOption, DropdownRegistry, HoverTarget, SettingsAction,
};

/// Build the Fingerprint Authentication section for the `Users & About` page, or `None` when
/// no fingerprint sensor is available.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_fingerprint_section(
    fp: &FingerprintState,
    selected_finger: &str,
    theme: &ThemeConfig,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    open_dropdown: Option<DropdownId>,
    dropdowns: &mut DropdownRegistry,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Option<UiNode> {
    if !fp.available {
        return None;
    }

    let count_label = if fp.enrolled_fingers.is_empty() {
        "No fingerprints enrolled".to_string()
    } else {
        format!("{} enrolled", fp.enrolled_fingers.len())
    };
    let scan_label = fp.scan_type.trim();
    let subtitle =
        if scan_label.is_empty() { count_label } else { format!("{count_label} · {scan_label}") };

    let mut rows = Vec::new();

    if !fp.enrolled_fingers.is_empty() {
        let badges: Vec<UiNode> = fp
            .enrolled_fingers
            .iter()
            .map(|id| {
                status_pill(
                    theme,
                    finger_display_name(id),
                    theme.text,
                    fade_rgba(theme.highlight, 0.14),
                    fade_rgba(theme.highlight, 0.35),
                    s,
                    border_w,
                )
            })
            .collect();
        let badges_wrap = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                flex_wrap: FlexWrap::Wrap,
                align_items: AlignItems::CENTER,
                size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                gap: Size {
                    width: LengthPercentage::length(6.0 * s),
                    height: LengthPercentage::length(6.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(badges),
        };
        rows.push(card_row(
            vec![icon_leading(
                icon_badge("\u{f0237}", theme, true, s, border_w),
                growing_column(
                    vec![
                        text_node("Enrolled Fingerprints", theme, 12.5 * s, true, theme.text),
                        badges_wrap,
                    ],
                    6.0 * s,
                ),
                s,
            )],
            s,
        ));
    }

    match &fp.enroll {
        FingerprintEnrollPhase::Enrolling {
            finger,
            completed_stages,
            total_stages,
            status_message,
        } => {
            let denom = (*total_stages).max(1) as f32;
            let ratio = (*completed_stages as f32 / denom).clamp(0.0, 1.0);
            let finger_name = finger_display_name(finger);
            let stage_text = format!("{completed_stages} / {total_stages}");

            let top_row = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    justify_content: JustifyContent::SPACE_BETWEEN,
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
                    text_node(
                        format!("Enrolling {finger_name}"),
                        theme,
                        13.0 * s,
                        true,
                        theme.text,
                    ),
                    UiNode {
                        style: Style {
                            display: Display::Flex,
                            flex_direction: FlexDirection::Row,
                            align_items: AlignItems::CENTER,
                            flex_shrink: 0.0,
                            gap: Size {
                                width: LengthPercentage::length(8.0 * s),
                                height: LengthPercentage::ZERO,
                            },
                            ..Default::default()
                        },
                        background: UiBackground::None,
                        hit_id: None,
                        content: UiContent::Container(vec![
                            mono_text_node(stage_text, theme, 12.0 * s, true, theme.highlight),
                            ghost_button(
                                theme,
                                "Cancel",
                                false,
                                Some(SettingsAction::CancelFingerprintEnroll),
                                hovered,
                                s,
                                next_hit_id,
                                hits,
                            ),
                        ]),
                    },
                ]),
            };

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
                    theme.highlight,
                    999.0 * s,
                    0.0,
                    zero_rgba(),
                )),
                hit_id: None,
                content: UiContent::Container(Vec::new()),
            };

            let progress_track = UiNode {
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

            rows.push(card_row(
                vec![growing_column(
                    vec![
                        top_row,
                        progress_track,
                        text_node(status_message, theme, 11.5 * s, false, theme.secondary_text),
                    ],
                    8.0 * s,
                )],
                s,
            ));
        }
        FingerprintEnrollPhase::Idle
        | FingerprintEnrollPhase::Completed { .. }
        | FingerprintEnrollPhase::Failed { .. } => {
            if let FingerprintEnrollPhase::Completed { finger } = &fp.enroll {
                rows.push(card_row(
                    vec![status_banner(
                        theme,
                        "Enrollment Complete",
                        &format!("{} enrolled successfully.", finger_display_name(finger)),
                        theme.success,
                        s,
                        border_w,
                    )],
                    s,
                ));
            } else if let FingerprintEnrollPhase::Failed { finger, message } = &fp.enroll {
                rows.push(card_row(
                    vec![status_banner(
                        theme,
                        &format!("Enrollment Failed ({})", finger_display_name(finger)),
                        message,
                        theme.danger,
                        s,
                        border_w,
                    )],
                    s,
                ));
            }

            if let Some(err) = fp.error.as_deref().filter(|e| !e.is_empty()) {
                rows.push(card_row(
                    vec![status_banner(theme, "Fingerprint Error", err, theme.danger, s, border_w)],
                    s,
                ));
            }

            let current_finger_label = finger_display_name(selected_finger);
            if fp.busy {
                rows.push(card_row(
                    vec![
                        setting_header(
                            theme,
                            "Finger to Enroll",
                            Some("Select which finger to register with the sensor"),
                            s,
                        ),
                        status_pill(
                            theme,
                            current_finger_label,
                            theme.secondary_text,
                            fade_rgba(theme.text, 0.05),
                            fade_rgba(theme.text, 0.12),
                            s,
                            border_w,
                        ),
                    ],
                    s,
                ));
            } else {
                let mut finger_options: Vec<DropdownOption> = FPRINT_FINGERS
                    .iter()
                    .map(|(id, label)| DropdownOption {
                        label: (*label).to_string(),
                        subtitle: fp
                            .enrolled_fingers
                            .iter()
                            .any(|enrolled| enrolled == id)
                            .then(|| "Enrolled".to_string()),
                        selected: *id == selected_finger,
                        action: SettingsAction::SelectFingerprintFinger((*id).to_string()),
                    })
                    .collect();
                if !FPRINT_FINGERS.iter().any(|(id, _)| *id == selected_finger) {
                    finger_options.push(DropdownOption {
                        label: current_finger_label.to_string(),
                        subtitle: None,
                        selected: true,
                        action: SettingsAction::SelectFingerprintFinger(
                            selected_finger.to_string(),
                        ),
                    });
                }

                rows.push(select_row(
                    "Finger to Enroll",
                    Some("Select which finger to register with the sensor"),
                    current_finger_label,
                    DropdownId::FingerprintFinger,
                    finger_options,
                    open_dropdown,
                    hovered,
                    theme,
                    s,
                    border_w,
                    next_hit_id,
                    hits,
                    dropdowns,
                ));
            }

            let enroll_label = if fp.busy { "Working…" } else { "Enroll Fingerprint" };
            let enroll_action = (!fp.busy)
                .then(|| SettingsAction::StartFingerprintEnroll(selected_finger.to_string()));
            let mut action_buttons = vec![pill_button(
                theme,
                enroll_label,
                true,
                enroll_action,
                hovered,
                s,
                border_w,
                next_hit_id,
                hits,
            )];
            if !fp.enrolled_fingers.is_empty() {
                let delete_action = (!fp.busy).then_some(SettingsAction::DeleteAllFingerprints);
                action_buttons.push(danger_pill_button(
                    theme,
                    "Delete All Fingerprints",
                    delete_action,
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
                content: UiContent::Container(action_buttons),
            };
            rows.push(card_row(vec![actions_wrap], s));
        }
    }

    Some(section_group(
        section_header_row(
            theme,
            "Fingerprint Authentication",
            Some(text_node(subtitle, theme, 11.0 * s, false, theme.muted)),
            s,
        ),
        grouped_card(theme, rows, s, border_w),
        s,
    ))
}

fn status_banner(
    theme: &ThemeConfig,
    title: &str,
    message: &str,
    accent: Rgba,
    s: f32,
    border_w: f32,
) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            padding: uniform_padding(12.0 * s),
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(4.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(accent, 0.14),
            10.0 * s,
            border_w,
            fade_rgba(accent, 0.65),
        )),
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(title, theme, 12.0 * s, true, accent),
            text_node(message, theme, 11.5 * s, false, theme.text),
        ]),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn collect_texts(node: &UiNode, out: &mut Vec<String>) {
        if let UiContent::Text(spec) = &node.content {
            out.push(spec.text.clone());
        } else if let UiContent::Container(children) = &node.content {
            for child in children {
                collect_texts(child, out);
            }
        }
    }

    #[test]
    fn fingerprint_busy_shows_working_and_disables_controls() {
        let theme = ThemeConfig::default();
        let fp = FingerprintState {
            probed: true,
            available: true,
            scan_type: "press".to_string(),
            num_enroll_stages: 5,
            enrolled_fingers: vec!["right-index-finger".to_string()],
            enroll: FingerprintEnrollPhase::Idle,
            busy: true,
            error: None,
        };
        let mut dropdowns = HashMap::new();
        let mut hits = HashMap::new();
        let mut next_hit_id = 1;

        let node = build_fingerprint_section(
            &fp,
            "left-thumb",
            &theme,
            None,
            1.0,
            1.0,
            None,
            &mut dropdowns,
            &mut next_hit_id,
            &mut hits,
        )
        .expect("fingerprint section should render when available");

        let mut texts = Vec::new();
        collect_texts(&node, &mut texts);
        assert!(texts.iter().any(|t| t == "Working…"), "expected Working… label: {texts:?}");
        assert!(!texts.iter().any(|t| t == "Enroll Fingerprint"));
        assert!(texts.iter().any(|t| t == "Left Thumb"));
        assert!(dropdowns.is_empty());
        assert!(!hits.values().any(|a| matches!(
            a,
            SettingsAction::StartFingerprintEnroll(_)
                | SettingsAction::DeleteAllFingerprints
                | SettingsAction::ToggleDropdown(_)
        )));
    }
}
