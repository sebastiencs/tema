use std::collections::{BTreeMap, HashMap};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, Size, Style,
};

use crate::{
    audio::AudioState,
    config::{ShellConfig, ThemeConfig},
    dbus::{AppPermissionEntry, PermissionCategory, PermissionDecision, PermissionsState},
    launcher::desktop::find_desktop_entry_by_app_id,
    ui::layout::{fade_rgba, HitId, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        card_row, ghost_button, grouped_card, growing_column, icon_badge, icon_leading,
        rounded_style, row_with_control, section_group, section_header_row, segmented_pills_opt,
        setting_header, status_pill, text_node, toggle_switch, toggle_switch_opt, uniform_padding,
    },
    DesktopUiData, HoverTarget, SettingsAction,
};

#[allow(clippy::too_many_arguments)]
pub(super) fn build_privacy_page(
    config: &ShellConfig,
    permissions: &PermissionsState,
    audio: &AudioState,
    desktop: &DesktopUiData,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    let theme = &config.theme;
    let mut sections = Vec::new();

    let mic_control = if let Some(src) = audio.default_source() {
        toggle_switch(
            theme,
            src.muted,
            SettingsAction::SetAudioNodeMute { node_id: src.id, muted: !src.muted },
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        )
    } else {
        status_pill(
            theme,
            "No input device",
            theme.secondary_text,
            fade_rgba(theme.text, 0.05),
            fade_rgba(theme.text, 0.10),
            s,
            border_w,
        )
    };
    let mic_row = card_row(
        vec![row_with_control(
            theme,
            "Global Microphone Mute",
            Some("Mute the default PipeWire microphone input"),
            mic_control,
            s,
        )],
        s,
    );

    let clipboard_toggle = toggle_switch(
        theme,
        config.clipboard.clear_on_lock,
        SettingsAction::SetClipboardClearOnLock(!config.clipboard.clear_on_lock),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let clipboard_row = card_row(
        vec![row_with_control(
            theme,
            "Clear Clipboard on Lock",
            Some("Clear clipboard history and selection when the session locks"),
            clipboard_toggle,
            s,
        )],
        s,
    );

    let mut desktop_rows = vec![mic_row, clipboard_row];
    if permissions.available {
        let camera_toggle = toggle_switch_opt(
            theme,
            !permissions.portal_camera_denied,
            (!permissions.busy).then_some(SettingsAction::SetPortalCameraDenied(
                !permissions.portal_camera_denied,
            )),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        );
        desktop_rows.push(card_row(
            vec![row_with_control(
                theme,
                "Portal Camera Access (host apps)",
                Some(
                    "Controls camera permission for unsandboxed host apps using xdg-desktop-portal",
                ),
                camera_toggle,
                s,
            )],
            s,
        ));
    }

    sections.push(section_group(
        section_header_row(theme, "Desktop Privacy", None, s),
        grouped_card(theme, desktop_rows, s, border_w),
        s,
    ));

    if !permissions.initialized {
        sections.push(grouped_card(
            theme,
            vec![card_row(
                vec![text_node(
                    "Loading portal permissions...",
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
    } else if !permissions.available {
        let unavailable_row = card_row(
            vec![icon_leading(
                icon_badge("\u{f0483}", theme, false, s, border_w),
                growing_column(
                    vec![setting_header(
                        theme,
                        "Portal permission store unavailable",
                        Some("xdg-desktop-portal is not running on the session bus."),
                        s,
                    )],
                    0.0,
                ),
                s,
            )],
            s,
        );
        sections.push(grouped_card(theme, vec![unavailable_row], s, border_w));
    }

    if let Some(err) = permissions.last_error.as_deref().filter(|e| !e.is_empty()) {
        sections.push(build_error_banner(
            theme,
            err,
            permissions.busy,
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }

    if permissions.available {
        let token_count = permissions.screencast_token_ids.len();
        let token_summary = format!("{token_count} saved screen-share session(s)");
        let mut screencast_children = vec![growing_column(
            vec![setting_header(theme, "Saved Screen-Share Sessions", Some(&token_summary), s)],
            0.0,
        )];
        if token_count > 0 {
            screencast_children.push(ghost_button(
                theme,
                "Revoke Saved Sessions",
                true,
                (!permissions.busy).then_some(SettingsAction::RevokeScreencastTokens),
                hovered,
                s,
                next_hit_id,
                hits,
            ));
        }
        sections.push(section_group(
            section_header_row(theme, "Screen Sharing", None, s),
            grouped_card(theme, vec![card_row(screencast_children, s)], s, border_w),
            s,
        ));

        let mut by_app: BTreeMap<&str, Vec<&AppPermissionEntry>> = BTreeMap::new();
        for entry in &permissions.entries {
            by_app.entry(entry.app_id.as_str()).or_default().push(entry);
        }

        if by_app.is_empty() {
            sections.push(section_group(
                section_header_row(theme, "App Permissions", None, s),
                grouped_card(
                    theme,
                    vec![card_row(
                        vec![text_node(
                            "No app permissions recorded yet",
                            theme,
                            12.0 * s,
                            false,
                            theme.muted,
                        )],
                        s,
                    )],
                    s,
                    border_w,
                ),
                s,
            ));
        } else {
            sections.push(section_header_row(theme, "App Permissions", None, s));
            for (app_id, mut entries) in by_app {
                entries.sort_by_key(|entry| category_rank(entry.category));
                sections.push(build_app_permissions_card(
                    theme,
                    app_id,
                    &entries,
                    permissions.busy,
                    desktop,
                    hovered,
                    s,
                    border_w,
                    next_hit_id,
                    hits,
                ));
            }
        }
    }

    sections
}

fn category_rank(category: PermissionCategory) -> usize {
    PermissionCategory::ALL
        .iter()
        .position(|&c| c == category)
        .unwrap_or(usize::MAX)
}

#[allow(clippy::too_many_arguments)]
fn build_error_banner(
    theme: &ThemeConfig,
    err: &str,
    busy: bool,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let retry_btn = ghost_button(
        theme,
        "Retry",
        false,
        (!busy).then_some(SettingsAction::RefreshPermissions),
        hovered,
        s,
        next_hit_id,
        hits,
    );
    let err_col = growing_column(
        vec![
            text_node("Portal Permissions Error", theme, 12.0 * s, true, theme.danger),
            text_node(err, theme, 11.5 * s, false, theme.text),
        ],
        4.0 * s,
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
            fade_rgba(theme.danger, 0.14),
            10.0 * s,
            border_w,
            fade_rgba(theme.danger, 0.65),
        )),
        hit_id: None,
        content: UiContent::Container(vec![err_col, retry_btn]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_app_permissions_card(
    theme: &ThemeConfig,
    app_id: &str,
    entries: &[&AppPermissionEntry],
    busy: bool,
    desktop: &DesktopUiData,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let resolved_name = find_desktop_entry_by_app_id(&desktop.installed_apps, app_id)
        .map(|entry| entry.name.as_str())
        .filter(|name| !name.is_empty());
    let (title, subtitle) = match resolved_name {
        Some(name) if name != app_id => (name, Some(app_id)),
        _ => (app_id, None),
    };

    let mut rows = Vec::with_capacity(entries.len() + 1);
    rows.push(card_row(
        vec![growing_column(vec![setting_header(theme, title, subtitle, s)], 0.0)],
        s,
    ));

    for entry in entries {
        let make_option = |label: &'static str, decision: PermissionDecision| {
            (
                label,
                entry.decision == decision,
                (!busy).then(|| SettingsAction::SetAppPermission {
                    app_id: entry.app_id.clone(),
                    category: entry.category,
                    decision,
                }),
            )
        };
        let options = if entry.category == PermissionCategory::Notifications {
            vec![
                make_option("Allow", PermissionDecision::Allow),
                make_option("Deny", PermissionDecision::Deny),
            ]
        } else {
            vec![
                make_option("Allow", PermissionDecision::Allow),
                make_option("Ask", PermissionDecision::Ask),
                make_option("Deny", PermissionDecision::Deny),
            ]
        };
        let pills = segmented_pills_opt(theme, &options, hovered, s, border_w, next_hit_id, hits);
        rows.push(card_row(
            vec![row_with_control(theme, entry.category.label(), None, pills, s)],
            s,
        ));
    }

    grouped_card(theme, rows, s, border_w)
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{audio::AudioDevice, launcher::desktop::DesktopEntry},
    };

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
    fn privacy_page_shows_unavailable_fallback_and_desktop_toggles() {
        let mut config = ShellConfig::default();
        config.clipboard.clear_on_lock = false;
        let audio = AudioState::default();
        let desktop = DesktopUiData::default();

        // Uninitialized state shows loading card and still renders desktop toggles.
        let loading_perms = PermissionsState::default();
        let mut loading_hits = HashMap::new();
        let mut next_hit_id = 1000;
        let loading_nodes = build_privacy_page(
            &config,
            &loading_perms,
            &audio,
            &desktop,
            None,
            1.0,
            1.0,
            &mut next_hit_id,
            &mut loading_hits,
        );
        let loading_texts = collect_all_texts(&loading_nodes);
        assert!(loading_texts
            .iter()
            .any(|t| t == "Loading portal permissions..."));
        assert!(!loading_texts
            .iter()
            .any(|t| t == "Portal permission store unavailable"));
        assert!(loading_texts.iter().any(|t| t == "No input device"));
        assert!(loading_hits
            .values()
            .any(|a| *a == SettingsAction::SetClipboardClearOnLock(true)));
        assert!(!loading_hits
            .values()
            .any(|a| matches!(a, SettingsAction::SetAudioNodeMute { .. })));

        // Initialized but unavailable state shows unavailable fallback, error banner + Retry, and hides portal sections.
        let unavailable_perms = PermissionsState {
            initialized: true,
            available: false,
            last_error: Some("Session bus error".to_string()),
            ..PermissionsState::default()
        };
        let mut hits = HashMap::new();
        let mut next_hit_id = 1000;
        let nodes = build_privacy_page(
            &config,
            &unavailable_perms,
            &audio,
            &desktop,
            None,
            1.0,
            1.0,
            &mut next_hit_id,
            &mut hits,
        );
        let texts = collect_all_texts(&nodes);
        assert!(texts
            .iter()
            .any(|t| t == "Portal permission store unavailable"));
        assert!(texts.iter().any(|t| t == "Session bus error"));
        assert!(texts.iter().any(|t| t == "Retry"));
        assert!(texts.iter().any(|t| t == "No input device"));
        assert!(!texts
            .iter()
            .any(|t| t == "Portal Camera Access (host apps)"));
        assert!(!texts.iter().any(|t| t == "Saved Screen-Share Sessions"));
        assert!(!texts.iter().any(|t| t == "App Permissions"));
        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::SetClipboardClearOnLock(true)));
        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::RefreshPermissions));
        assert!(!hits
            .values()
            .any(|a| matches!(a, SettingsAction::SetPortalCameraDenied(_))));
        assert!(!hits
            .values()
            .any(|a| *a == SettingsAction::RevokeScreencastTokens));
    }

    #[test]
    fn privacy_page_emits_app_permission_camera_and_revoke_actions() {
        let mut config = ShellConfig::default();
        config.clipboard.clear_on_lock = true;

        let audio = AudioState {
            available: true,
            initial_sync_done: true,
            default_source_name: Some("alsa_input.mic".to_string()),
            sources: vec![AudioDevice {
                id: 42,
                name: "alsa_input.mic".to_string(),
                description: "Built-in Mic".to_string(),
                is_sink: false,
                volume_pct: 80,
                muted: true,
                channels: 1,
                ..AudioDevice::default()
            }],
            ..AudioState::default()
        };

        let desktop = DesktopUiData {
            installed_apps: vec![DesktopEntry {
                id: "org.mozilla.firefox".to_string(),
                name: "Firefox".to_string(),
                generic_name: None,
                comment: None,
                icon: None,
                exec: "firefox".to_string(),
                working_dir: None,
                terminal: false,
                keywords: Vec::new(),
                categories: Vec::new(),
                startup_wm_class: None,
                actions: Vec::new(),
            }],
            ..DesktopUiData::default()
        };

        let permissions = PermissionsState {
            initialized: true,
            available: true,
            busy: false,
            portal_camera_denied: false,
            entries: vec![
                AppPermissionEntry {
                    app_id: "org.mozilla.firefox".to_string(),
                    category: PermissionCategory::Camera,
                    decision: PermissionDecision::Allow,
                },
                AppPermissionEntry {
                    app_id: "org.mozilla.firefox".to_string(),
                    category: PermissionCategory::Microphone,
                    decision: PermissionDecision::Ask,
                },
                AppPermissionEntry {
                    app_id: "com.unknown.App".to_string(),
                    category: PermissionCategory::Location,
                    decision: PermissionDecision::Deny,
                },
            ],
            screencast_token_ids: vec!["tok-1".to_string(), "tok-2".to_string()],
            last_error: None,
        };

        let mut hits = HashMap::new();
        let mut next_hit_id = 1000;
        let nodes = build_privacy_page(
            &config,
            &permissions,
            &audio,
            &desktop,
            None,
            1.0,
            1.0,
            &mut next_hit_id,
            &mut hits,
        );
        let texts = collect_all_texts(&nodes);

        assert!(texts.iter().any(|t| t == "Firefox"));
        assert!(texts.iter().any(|t| t == "org.mozilla.firefox"));
        assert!(texts.iter().any(|t| t == "com.unknown.App"));
        assert!(texts.iter().any(|t| t == "2 saved screen-share session(s)"));
        assert!(texts.iter().any(|t| t == "Revoke Saved Sessions"));
        assert!(texts
            .iter()
            .any(|t| t == "Portal Camera Access (host apps)"));
        assert!(texts.iter().any(|t| t == "Camera"));
        assert!(texts.iter().any(|t| t == "Microphone"));
        assert!(texts.iter().any(|t| t == "Location"));

        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::SetAudioNodeMute { node_id: 42, muted: false }));
        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::SetClipboardClearOnLock(false)));
        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::SetPortalCameraDenied(true)));
        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::RevokeScreencastTokens));
        assert!(hits.values().any(|a| {
            *a == SettingsAction::SetAppPermission {
                app_id: "org.mozilla.firefox".to_string(),
                category: PermissionCategory::Camera,
                decision: PermissionDecision::Deny,
            }
        }));
        assert!(hits.values().any(|a| {
            *a == SettingsAction::SetAppPermission {
                app_id: "com.unknown.App".to_string(),
                category: PermissionCategory::Location,
                decision: PermissionDecision::Allow,
            }
        }));

        // Empty permissions & zero saved tokens shows empty state without revoke button.
        let empty_perms = PermissionsState {
            initialized: true,
            available: true,
            ..PermissionsState::default()
        };
        let mut empty_hits = HashMap::new();
        let mut empty_next_hit = 1000;
        let empty_nodes = build_privacy_page(
            &config,
            &empty_perms,
            &audio,
            &desktop,
            None,
            1.0,
            1.0,
            &mut empty_next_hit,
            &mut empty_hits,
        );
        let empty_texts = collect_all_texts(&empty_nodes);
        assert!(empty_texts
            .iter()
            .any(|t| t == "No app permissions recorded yet"));
        assert!(empty_texts
            .iter()
            .any(|t| t == "0 saved screen-share session(s)"));
        assert!(!empty_texts.iter().any(|t| t == "Revoke Saved Sessions"));
        assert!(!empty_hits
            .values()
            .any(|a| *a == SettingsAction::RevokeScreencastTokens));
    }

    #[test]
    fn privacy_page_disables_controls_while_busy() {
        let config = ShellConfig::default();
        let audio = AudioState::default();
        let desktop = DesktopUiData::default();
        let permissions = PermissionsState {
            initialized: true,
            available: true,
            busy: true,
            portal_camera_denied: false,
            entries: vec![AppPermissionEntry {
                app_id: "org.mozilla.firefox".to_string(),
                category: PermissionCategory::Camera,
                decision: PermissionDecision::Allow,
            }],
            screencast_token_ids: vec!["tok-1".to_string()],
            last_error: Some("Transient timeout".to_string()),
        };

        let mut hits = HashMap::new();
        let mut next_hit_id = 1000;
        let nodes = build_privacy_page(
            &config,
            &permissions,
            &audio,
            &desktop,
            None,
            1.0,
            1.0,
            &mut next_hit_id,
            &mut hits,
        );
        let texts = collect_all_texts(&nodes);

        assert!(texts.iter().any(|t| t == "Revoke Saved Sessions"));
        assert!(texts.iter().any(|t| t == "Retry"));
        assert!(texts.iter().any(|t| t == "Allow"));
        assert!(texts.iter().any(|t| t == "Ask"));
        assert!(texts.iter().any(|t| t == "Deny"));

        assert!(!hits
            .values()
            .any(|a| matches!(a, SettingsAction::SetPortalCameraDenied(_))));
        assert!(!hits
            .values()
            .any(|a| *a == SettingsAction::RevokeScreencastTokens));
        assert!(!hits
            .values()
            .any(|a| *a == SettingsAction::RefreshPermissions));
        assert!(!hits
            .values()
            .any(|a| matches!(a, SettingsAction::SetAppPermission { .. })));
    }

    #[test]
    fn privacy_page_omits_ask_for_notifications_and_labels_host_camera() {
        let config = ShellConfig::default();
        let audio = AudioState::default();
        let desktop = DesktopUiData::default();
        let permissions = PermissionsState {
            initialized: true,
            available: true,
            busy: false,
            portal_camera_denied: false,
            entries: vec![AppPermissionEntry {
                app_id: "org.example.NotifyApp".to_string(),
                category: PermissionCategory::Notifications,
                decision: PermissionDecision::Allow,
            }],
            screencast_token_ids: Vec::new(),
            last_error: None,
        };

        let mut hits = HashMap::new();
        let mut next_hit_id = 1000;
        let nodes = build_privacy_page(
            &config,
            &permissions,
            &audio,
            &desktop,
            None,
            1.0,
            1.0,
            &mut next_hit_id,
            &mut hits,
        );
        let texts = collect_all_texts(&nodes);

        assert!(texts
            .iter()
            .any(|t| t == "Portal Camera Access (host apps)"));
        assert!(texts.iter().any(|t| {
            t == "Controls camera permission for unsandboxed host apps using xdg-desktop-portal"
        }));
        assert!(texts.iter().any(|t| t == "Notifications"));
        assert!(texts.iter().any(|t| t == "Allow"));
        assert!(texts.iter().any(|t| t == "Deny"));
        assert!(!texts.iter().any(|t| t == "Ask"));

        assert!(hits.values().any(|a| {
            *a == SettingsAction::SetAppPermission {
                app_id: "org.example.NotifyApp".to_string(),
                category: PermissionCategory::Notifications,
                decision: PermissionDecision::Allow,
            }
        }));
        assert!(hits.values().any(|a| {
            *a == SettingsAction::SetAppPermission {
                app_id: "org.example.NotifyApp".to_string(),
                category: PermissionCategory::Notifications,
                decision: PermissionDecision::Deny,
            }
        }));
        assert!(!hits.values().any(|a| {
            matches!(
                a,
                SettingsAction::SetAppPermission {
                    category: PermissionCategory::Notifications,
                    decision: PermissionDecision::Ask,
                    ..
                }
            )
        }));
    }
}
