use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, BoxSizing, Dimension, Display, FlexDirection, LengthPercentage, Size, Style,
};

use crate::{
    config::{Rgba, ThemeConfig},
    dbus::{SharingCategory, SharingServiceEntry, SharingState},
    ui::layout::{fade_rgba, HitId, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        card_row, copyable_text_button, ghost_button, grouped_card, growing_column, icon_badge,
        icon_leading, mono_text_node, rounded_style, section_group, section_header_row,
        setting_header, status_pill, text_node, toggle_switch_opt, uniform_padding,
    },
    HoverTarget, SettingsAction,
};

fn status_badge_spec(theme: &ThemeConfig, active_state: &str) -> (&'static str, Rgba) {
    match active_state {
        "active" => ("Active", theme.success),
        "activating" => ("Starting...", theme.highlight),
        "deactivating" => ("Stopping...", theme.muted),
        "failed" => ("Failed", theme.danger),
        _ => ("Inactive", theme.muted),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_service_row(
    theme: &ThemeConfig,
    entry: &SharingServiceEntry,
    busy: bool,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let mut left_lines = vec![
        text_node(&entry.display_name, theme, 13.0 * s, entry.active, theme.text),
        text_node(&entry.description, theme, 11.0 * s, false, theme.muted),
    ];

    if entry.active {
        if let Some(endpoint) = entry.endpoint.as_deref().filter(|ep| !ep.trim().is_empty()) {
            left_lines.push(copyable_text_button(
                theme,
                endpoint,
                endpoint.to_string(),
                true,
                false,
                11.5 * s,
                hovered,
                s,
                next_hit_id,
                hits,
            ));
        }
    }

    for share in &entry.share_paths {
        left_lines.push(mono_text_node(share, theme, 11.0 * s, false, theme.secondary_text));
    }

    let glyph = match entry.category {
        SharingCategory::Screen => "\u{f0379}",
        SharingCategory::File => "\u{f024b}",
    };

    let left_col = icon_leading(
        icon_badge(glyph, theme, entry.active, s, border_w),
        growing_column(left_lines, 3.0 * s),
        s,
    );

    let (status_label, status_color) = status_badge_spec(theme, entry.active_state.as_str());
    let pill = status_pill(
        theme,
        status_label,
        status_color,
        fade_rgba(status_color, 0.14),
        fade_rgba(status_color, 0.45),
        s,
        border_w,
    );

    let toggle = toggle_switch_opt(
        theme,
        entry.active,
        if busy {
            None
        } else {
            Some(SettingsAction::ToggleSharingService {
                scope: entry.scope,
                unit_name: entry.unit_name.clone(),
                active: !entry.active,
            })
        },
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );

    card_row(vec![left_col, super::wifi::controls_row(vec![pill, toggle], s)], s)
}

#[allow(clippy::too_many_arguments)]
fn build_service_section(
    theme: &ThemeConfig,
    title: &str,
    entries: &[&SharingServiceEntry],
    busy: bool,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let rows = entries
        .iter()
        .map(|entry| build_service_row(theme, entry, busy, hovered, s, border_w, next_hit_id, hits))
        .collect();
    section_group(
        section_header_row(theme, title, None, s),
        grouped_card(theme, rows, s, border_w),
        s,
    )
}

fn build_notice_card(theme: &ThemeConfig, message: &str, s: f32, border_w: f32) -> UiNode {
    grouped_card(
        theme,
        vec![card_row(vec![text_node(message, theme, 12.0 * s, false, theme.muted)], s)],
        s,
        border_w,
    )
}

/// Build the DESKTOP -> Sharing settings page nodes.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_sharing_page(
    theme: &ThemeConfig,
    sharing: &SharingState,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    let mut cards = Vec::new();

    let any_active = sharing.services.iter().any(|svc| svc.active);
    let header_subtitle = if sharing.busy {
        "Updating sharing services...".to_string()
    } else if !sharing.initialized {
        "Checking installed sharing services...".to_string()
    } else if !sharing.systemd_available {
        "Systemd is unavailable".to_string()
    } else {
        match sharing.services.iter().filter(|svc| svc.active).count() {
            0 => "No active sharing services".to_string(),
            1 => "1 sharing service active".to_string(),
            n => format!("{n} sharing services active"),
        }
    };

    let refresh_btn = ghost_button(
        theme,
        "Refresh",
        false,
        if sharing.busy { None } else { Some(SettingsAction::RefreshSharing) },
        hovered,
        s,
        next_hit_id,
        hits,
    );
    let header_row = card_row(
        vec![
            icon_leading(
                icon_badge("\u{f0497}", theme, any_active, s, border_w),
                growing_column(
                    vec![setting_header(theme, "Sharing", Some(&header_subtitle), s)],
                    0.0,
                ),
                s,
            ),
            refresh_btn,
        ],
        s,
    );
    cards.push(grouped_card(theme, vec![header_row], s, border_w));

    if let Some(err) = sharing
        .last_error
        .as_deref()
        .filter(|e| !e.trim().is_empty())
    {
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
                text_node("Sharing Error", theme, 12.0 * s, true, theme.danger),
                text_node(err, theme, 11.5 * s, false, theme.text),
            ]),
        });
    }

    if !sharing.initialized || (sharing.busy && sharing.services.is_empty()) {
        cards.push(build_notice_card(theme, "Checking installed sharing services...", s, border_w));
        return cards;
    }

    if !sharing.systemd_available {
        cards.push(build_notice_card(
            theme,
            "Systemd is not available; sharing service controls are disabled.",
            s,
            border_w,
        ));
        return cards;
    }

    if sharing.services.is_empty() {
        if sharing
            .last_error
            .as_deref()
            .is_some_and(|e| !e.trim().is_empty())
        {
            return cards;
        }
        let empty_row = card_row(
            vec![icon_leading(
                icon_badge("\u{f0497}", theme, false, s, border_w),
                growing_column(
                    vec![
                        setting_header(
                            theme,
                            "No Sharing Services Installed",
                            Some("No supported screen sharing (wayvnc, Sunshine, krfb, RustDesk)"),
                            s,
                        ),
                        text_node(
                            "or file sharing (Samba, WebDAV) services were found.",
                            theme,
                            11.5 * s,
                            false,
                            theme.muted,
                        ),
                    ],
                    2.0 * s,
                ),
                s,
            )],
            s,
        );
        cards.push(grouped_card(theme, vec![empty_row], s, border_w));
        return cards;
    }

    let screen_services: Vec<&SharingServiceEntry> = sharing
        .services
        .iter()
        .filter(|svc| svc.category == SharingCategory::Screen)
        .collect();
    if !screen_services.is_empty() {
        cards.push(build_service_section(
            theme,
            "Screen Sharing",
            &screen_services,
            sharing.busy,
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }

    let file_services: Vec<&SharingServiceEntry> = sharing
        .services
        .iter()
        .filter(|svc| svc.category == SharingCategory::File)
        .collect();
    if !file_services.is_empty() {
        cards.push(build_service_section(
            theme,
            "File Sharing",
            &file_services,
            sharing.busy,
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }

    cards
}

#[cfg(test)]
mod tests {
    use {super::*, crate::dbus::SharingUnitScope};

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
    fn sharing_page_hides_sections_and_shows_empty_state_when_none_installed() {
        let theme = ThemeConfig::default();

        // 1. Initialized with systemd available but no installed services -> empty state, no sections.
        let empty_state = SharingState {
            initialized: true,
            busy: false,
            systemd_available: true,
            services: Vec::new(),
            last_error: None,
        };
        let mut hits = HashMap::new();
        let mut next_hit_id = 1000;
        let nodes =
            build_sharing_page(&theme, &empty_state, None, 1.0, 1.0, &mut next_hit_id, &mut hits);
        let texts = collect_all_texts(&nodes);

        assert!(texts.iter().any(|t| t == "Sharing"));
        assert!(texts.iter().any(|t| t == "Refresh"));
        assert!(texts.iter().any(|t| t == "No Sharing Services Installed"));
        assert!(texts.iter().any(|t| t.contains("wayvnc")));
        assert!(texts.iter().any(|t| t.contains("Samba")));
        assert!(!texts.iter().any(|t| t == "Screen Sharing"));
        assert!(!texts.iter().any(|t| t == "File Sharing"));
        assert!(hits.values().any(|a| *a == SettingsAction::RefreshSharing));

        // 2. Loading state when uninitialized, and busy disables Refresh hit emission.
        let loading_state = SharingState {
            initialized: false,
            busy: true,
            systemd_available: false,
            services: Vec::new(),
            last_error: None,
        };
        let mut loading_hits = HashMap::new();
        let mut next_loading = 1000;
        let loading_nodes = build_sharing_page(
            &theme,
            &loading_state,
            None,
            1.0,
            1.0,
            &mut next_loading,
            &mut loading_hits,
        );
        let loading_texts = collect_all_texts(&loading_nodes);
        assert!(loading_texts
            .iter()
            .any(|t| t == "Checking installed sharing services..."));
        assert!(!loading_texts.iter().any(|t| t == "Screen Sharing"));
        assert!(!loading_texts.iter().any(|t| t == "File Sharing"));
        assert!(!loading_hits
            .values()
            .any(|a| *a == SettingsAction::RefreshSharing));

        // 3. Non-systemd state shows disabled message and hides sections.
        let no_systemd = SharingState {
            initialized: true,
            busy: false,
            systemd_available: false,
            services: Vec::new(),
            last_error: Some("dbus error".to_string()),
        };
        let mut no_sd_hits = HashMap::new();
        let mut next_sd = 1000;
        let no_sd_nodes =
            build_sharing_page(&theme, &no_systemd, None, 1.0, 1.0, &mut next_sd, &mut no_sd_hits);
        let no_sd_texts = collect_all_texts(&no_sd_nodes);
        assert!(no_sd_texts.iter().any(|t| t == "Sharing Error"));
        assert!(no_sd_texts.iter().any(|t| t == "dbus error"));
        assert!(no_sd_texts
            .iter()
            .any(|t| t == "Systemd is not available; sharing service controls are disabled."));
        assert!(!no_sd_texts.iter().any(|t| t == "Screen Sharing"));
        assert!(!no_sd_texts.iter().any(|t| t == "File Sharing"));
    }

    #[test]
    fn sharing_page_renders_screen_and_file_toggles_and_copyable_endpoint() {
        let theme = ThemeConfig::default();
        let state = SharingState {
            initialized: true,
            busy: false,
            systemd_available: true,
            services: vec![
                SharingServiceEntry {
                    id: "wayvnc".to_string(),
                    display_name: "WayVNC".to_string(),
                    description: "VNC server via wlroots screencopy".to_string(),
                    category: SharingCategory::Screen,
                    scope: SharingUnitScope::User,
                    unit_name: "wayvnc.service".to_string(),
                    active: true,
                    active_state: "active".to_string(),
                    endpoint: Some("vnc://workstation:5900".to_string()),
                    share_paths: Vec::new(),
                },
                SharingServiceEntry {
                    id: "krfb".to_string(),
                    display_name: "Krfb".to_string(),
                    description: "Portal-based VNC desktop sharing".to_string(),
                    category: SharingCategory::Screen,
                    scope: SharingUnitScope::User,
                    unit_name: "krfb.service".to_string(),
                    active: false,
                    active_state: "inactive".to_string(),
                    endpoint: Some("vnc://workstation:5900".to_string()),
                    share_paths: Vec::new(),
                },
                SharingServiceEntry {
                    id: "smb".to_string(),
                    display_name: "Samba (SMB)".to_string(),
                    description: "Windows & macOS local network file sharing".to_string(),
                    category: SharingCategory::File,
                    scope: SharingUnitScope::System,
                    unit_name: "smb.service".to_string(),
                    active: false,
                    active_state: "failed".to_string(),
                    endpoint: Some("smb://workstation:445".to_string()),
                    share_paths: vec!["Public: /srv/samba/public".to_string()],
                },
            ],
            last_error: None,
        };

        let mut hits = HashMap::new();
        let mut next_hit_id = 1000;
        let nodes = build_sharing_page(&theme, &state, None, 1.0, 1.0, &mut next_hit_id, &mut hits);
        let texts = collect_all_texts(&nodes);

        for expected in [
            "Screen Sharing",
            "File Sharing",
            "WayVNC",
            "Active",
            "vnc://workstation:5900",
            "Krfb",
            "Inactive",
            "Samba (SMB)",
            "Failed",
            "Public: /srv/samba/public",
        ] {
            assert!(
                texts.iter().any(|t| t == expected),
                "missing expected text {expected:?} in {texts:?}"
            );
        }

        // Inactive SMB endpoint must NOT be rendered or copyable.
        assert!(!texts.iter().any(|t| t == "smb://workstation:445"));

        // Active WayVNC endpoint emits CopyToClipboard.
        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::CopyToClipboard("vnc://workstation:5900".to_string())));

        // Toggle actions emit inverted active flags for each service.
        assert!(hits.values().any(|a| {
            *a == SettingsAction::ToggleSharingService {
                scope: SharingUnitScope::User,
                unit_name: "wayvnc.service".to_string(),
                active: false,
            }
        }));
        assert!(hits.values().any(|a| {
            *a == SettingsAction::ToggleSharingService {
                scope: SharingUnitScope::User,
                unit_name: "krfb.service".to_string(),
                active: true,
            }
        }));
        assert!(hits.values().any(|a| {
            *a == SettingsAction::ToggleSharingService {
                scope: SharingUnitScope::System,
                unit_name: "smb.service".to_string(),
                active: true,
            }
        }));

        // Screen-only hides File Sharing section.
        let screen_only =
            SharingState { services: vec![state.services[0].clone()], ..state.clone() };
        let mut s_hits = HashMap::new();
        let mut s_next = 1000;
        let s_nodes =
            build_sharing_page(&theme, &screen_only, None, 1.0, 1.0, &mut s_next, &mut s_hits);
        let s_texts = collect_all_texts(&s_nodes);
        assert!(s_texts.iter().any(|t| t == "Screen Sharing"));
        assert!(!s_texts.iter().any(|t| t == "File Sharing"));
    }

    #[test]
    fn sharing_busy_disables_service_toggles_and_refresh() {
        let theme = ThemeConfig::default();
        let state = SharingState {
            initialized: true,
            busy: true,
            systemd_available: true,
            services: vec![
                SharingServiceEntry {
                    id: "wayvnc".to_string(),
                    display_name: "WayVNC".to_string(),
                    description: "VNC server via wlroots screencopy".to_string(),
                    category: SharingCategory::Screen,
                    scope: SharingUnitScope::User,
                    unit_name: "wayvnc.service".to_string(),
                    active: true,
                    active_state: "activating".to_string(),
                    endpoint: Some("vnc://workstation:5900".to_string()),
                    share_paths: Vec::new(),
                },
                SharingServiceEntry {
                    id: "smb".to_string(),
                    display_name: "Samba (SMB)".to_string(),
                    description: "Windows & macOS local network file sharing".to_string(),
                    category: SharingCategory::File,
                    scope: SharingUnitScope::System,
                    unit_name: "smb.service".to_string(),
                    active: false,
                    active_state: "inactive".to_string(),
                    endpoint: Some("smb://workstation:445".to_string()),
                    share_paths: Vec::new(),
                },
            ],
            last_error: None,
        };

        let mut hits = HashMap::new();
        let mut next_hit_id = 1000;
        let _nodes =
            build_sharing_page(&theme, &state, None, 1.0, 1.0, &mut next_hit_id, &mut hits);

        assert!(
            !hits
                .values()
                .any(|a| matches!(a, SettingsAction::ToggleSharingService { .. })),
            "busy sharing page should not emit ToggleSharingService hits: {hits:?}"
        );
        assert!(
            !hits.values().any(|a| *a == SettingsAction::RefreshSharing),
            "busy sharing page should not emit RefreshSharing hit: {hits:?}"
        );
    }

    #[test]
    fn sharing_error_with_empty_services_hides_not_installed_card() {
        let theme = ThemeConfig::default();
        let state = SharingState {
            initialized: true,
            busy: false,
            systemd_available: true,
            services: Vec::new(),
            last_error: Some("Failed to query sharing services: timeout".to_string()),
        };

        let mut hits = HashMap::new();
        let mut next_hit_id = 1000;
        let nodes = build_sharing_page(&theme, &state, None, 1.0, 1.0, &mut next_hit_id, &mut hits);
        let texts = collect_all_texts(&nodes);

        assert!(texts.iter().any(|t| t == "Sharing Error"));
        assert!(texts
            .iter()
            .any(|t| t == "Failed to query sharing services: timeout"));
        assert!(!texts.iter().any(|t| t == "No Sharing Services Installed"));
    }
}
