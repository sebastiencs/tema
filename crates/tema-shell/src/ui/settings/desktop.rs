use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, FlexWrap,
    LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    config::{
        LockScreenNotificationMode, NotificationAppMode, NotificationAppRule, NotificationMonitor,
        NotificationPosition, NotificationSoundPreset, ShellConfig, ThemeConfig,
    },
    ui::layout::{HitId, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        card_row, ghost_button, grouped_card, pill_button, row_with_control, section_group,
        section_header_row, segmented_pills, setting_header, text_node, toggle_switch,
    },
    DesktopUiData, HoverTarget, SettingsAction,
};

#[allow(clippy::too_many_arguments)]
fn notifications_toggle_row(
    theme: &ThemeConfig,
    title: &str,
    subtitle: Option<&str>,
    value: bool,
    action: SettingsAction,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let toggle = toggle_switch(theme, value, action, hovered, s, border_w, next_hit_id, hits);
    card_row(vec![row_with_control(theme, title, subtitle, toggle, s)], s)
}

#[allow(clippy::too_many_arguments)]
fn notifications_segmented_row(
    theme: &ThemeConfig,
    title: &str,
    subtitle: Option<&str>,
    options: &[(&str, bool, SettingsAction)],
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let pills = segmented_pills(theme, options, hovered, s, border_w, next_hit_id, hits);
    card_row(vec![row_with_control(theme, title, subtitle, pills, s)], s)
}

#[allow(clippy::too_many_arguments)]
fn labeled_wrapped_pills_row(
    theme: &ThemeConfig,
    title: &str,
    subtitle: Option<&str>,
    options: &[(&str, bool, SettingsAction)],
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let header = setting_header(theme, title, subtitle, s);
    let pills: Vec<UiNode> = options
        .iter()
        .map(|(label, active, action)| {
            pill_button(
                theme,
                label,
                *active,
                Some(action.clone()),
                hovered,
                s,
                border_w,
                next_hit_id,
                hits,
            )
        })
        .collect();
    let wrap_row = UiNode {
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
        content: UiContent::Container(pills),
    };
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            padding: taffy::Rect {
                left: LengthPercentage::length(16.0 * s),
                right: LengthPercentage::length(16.0 * s),
                top: LengthPercentage::length(11.0 * s),
                bottom: LengthPercentage::length(11.0 * s),
            },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(8.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![header, wrap_row]),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_notifications_page(
    config: &ShellConfig,
    desktop: &DesktopUiData,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    let theme = &config.theme;
    let notif = &config.notifications;

    // Section 1 — Interruption & Do Not Disturb
    let dnd_control = if let Some(dnd) = desktop.dnd {
        toggle_switch(
            theme,
            dnd,
            SettingsAction::SetDnd(!dnd),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        )
    } else {
        let mut offline_text =
            text_node("tema-shell is not running", theme, 11.5 * s, false, theme.muted);
        offline_text.style.flex_shrink = 0.0;
        offline_text
    };
    let dnd_row = card_row(
        vec![row_with_control(
            theme,
            "Do Not Disturb",
            Some("Silence notification popups in tema-shell"),
            dnd_control,
            s,
        )],
        s,
    );
    let show_popups_row = notifications_toggle_row(
        theme,
        "Show Popups",
        Some("Display floating notification popups on screen"),
        notif.enabled,
        SettingsAction::SetNotificationsEnabled(!notif.enabled),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let silence_fullscreen_row = notifications_toggle_row(
        theme,
        "Silence in Fullscreen",
        Some("Suppress non-critical popups while a window is fullscreen"),
        notif.silence_in_fullscreen,
        SettingsAction::SetNotificationsSilenceInFullscreen(!notif.silence_in_fullscreen),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let critical_bypass_row = notifications_toggle_row(
        theme,
        "Critical Bypasses DND",
        Some("Allow urgent notifications while Do Not Disturb is active"),
        notif.critical_bypass_dnd,
        SettingsAction::SetNotificationsCriticalBypassDnd(!notif.critical_bypass_dnd),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let test_btn = ghost_button(
        theme,
        "Send Test",
        false,
        desktop.dnd.map(|_| SettingsAction::SendTestNotification),
        hovered,
        s,
        next_hit_id,
        hits,
    );
    let preview_row = card_row(
        vec![row_with_control(
            theme,
            "Test Notification",
            Some("Send a sample toast with current settings"),
            test_btn,
            s,
        )],
        s,
    );
    let interruption_section = section_group(
        section_header_row(theme, "Interruption & Do Not Disturb", None, s),
        grouped_card(
            theme,
            vec![
                dnd_row,
                show_popups_row,
                silence_fullscreen_row,
                critical_bypass_row,
                preview_row,
            ],
            s,
            border_w,
        ),
        s,
    );

    // Section 2 — Placement & Appearance
    let position_options = [
        ("Auto", NotificationPosition::Auto),
        ("Top Right", NotificationPosition::TopRight),
        ("Top Left", NotificationPosition::TopLeft),
        ("Top Center", NotificationPosition::TopCenter),
        ("Bottom Right", NotificationPosition::BottomRight),
        ("Bottom Left", NotificationPosition::BottomLeft),
        ("Bottom Center", NotificationPosition::BottomCenter),
    ]
    .map(|(label, pos)| {
        (label, notif.position == pos, SettingsAction::SetNotificationsPosition(pos))
    });
    let position_row = labeled_wrapped_pills_row(
        theme,
        "Position",
        Some("Screen edge or corner for notification popups"),
        &position_options,
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );

    let monitor_options =
        [("Primary", NotificationMonitor::Primary), ("Focused", NotificationMonitor::Focused)].map(
            |(label, mon)| {
                (label, notif.monitor == mon, SettingsAction::SetNotificationsMonitor(mon))
            },
        );
    let monitor_row = notifications_segmented_row(
        theme,
        "Monitor",
        Some("Display used to show notification popups"),
        &monitor_options,
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );

    let width_options = [("Compact", 300), ("Standard", 360), ("Wide", 420)]
        .map(|(label, w)| (label, notif.width == w, SettingsAction::SetNotificationsWidth(w)));
    let width_row = notifications_segmented_row(
        theme,
        "Toast Width",
        Some("Horizontal width of popup notifications"),
        &width_options,
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );

    let max_visible_options = [("2", 2), ("4", 4), ("6", 6), ("8", 8)].map(|(label, n)| {
        (label, notif.max_visible == n, SettingsAction::SetNotificationsMaxVisible(n))
    });
    let max_visible_row = notifications_segmented_row(
        theme,
        "Max Visible",
        Some("Maximum stacked popups shown at once"),
        &max_visible_options,
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );

    let countdown_row = notifications_toggle_row(
        theme,
        "Show Countdown Bar",
        Some("Display remaining time bar on timed popups"),
        notif.show_countdown,
        SettingsAction::SetNotificationsShowCountdown(!notif.show_countdown),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );

    let hide_body_row = notifications_toggle_row(
        theme,
        "Hide Message Body",
        Some("Hide notification body text on floating popups"),
        notif.hide_body,
        SettingsAction::SetNotificationsHideBody(!notif.hide_body),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );

    let lock_screen_options = [
        ("Off", LockScreenNotificationMode::Off),
        ("Private", LockScreenNotificationMode::Private),
        ("Full", LockScreenNotificationMode::Full),
    ]
    .map(|(label, mode)| {
        (label, notif.lock_screen == mode, SettingsAction::SetNotificationsLockScreen(mode))
    });
    let lock_screen_row = notifications_segmented_row(
        theme,
        "Lock Screen",
        Some("Choose what appears on the lock screen"),
        &lock_screen_options,
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );

    let placement_section = section_group(
        section_header_row(theme, "Placement & Appearance", None, s),
        grouped_card(
            theme,
            vec![
                position_row,
                monitor_row,
                width_row,
                max_visible_row,
                countdown_row,
                hide_body_row,
                lock_screen_row,
            ],
            s,
            border_w,
        ),
        s,
    );

    // Section 3 — Timing & History
    let timeout_low_options =
        [("2s", 2_000), ("4s", 4_000), ("6s", 6_000), ("10s", 10_000), ("Never", 0)].map(
            |(label, ms)| {
                (
                    label,
                    notif.timeout_low_ms == ms,
                    SettingsAction::SetNotificationsTimeoutLowMs(ms),
                )
            },
        );
    let timeout_low_row = labeled_wrapped_pills_row(
        theme,
        "Low Urgency Timeout",
        Some("Auto-dismiss duration for low-urgency popups"),
        &timeout_low_options,
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );

    let timeout_normal_options =
        [("3s", 3_000), ("5s", 5_000), ("8s", 8_000), ("10s", 10_000), ("Never", 0)].map(
            |(label, ms)| {
                (
                    label,
                    notif.timeout_normal_ms == ms,
                    SettingsAction::SetNotificationsTimeoutNormalMs(ms),
                )
            },
        );
    let timeout_normal_row = labeled_wrapped_pills_row(
        theme,
        "Normal Urgency Timeout",
        Some("Auto-dismiss duration for normal-urgency popups"),
        &timeout_normal_options,
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );

    let pause_on_hover_row = notifications_toggle_row(
        theme,
        "Pause on Hover",
        Some("Keep timed popups open while the pointer is over them"),
        notif.pause_on_hover,
        SettingsAction::SetNotificationsPauseOnHover(!notif.pause_on_hover),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );

    let history_limit_options =
        [("Off", 0), ("20", 20), ("50", 50), ("100", 100)].map(|(label, n)| {
            (label, notif.history_limit == n, SettingsAction::SetNotificationsHistoryLimit(n))
        });
    let history_limit_row = notifications_segmented_row(
        theme,
        "History Limit",
        Some("Maximum notifications retained in Control Center"),
        &history_limit_options,
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );

    let timing_section = section_group(
        section_header_row(theme, "Timing & History", None, s),
        grouped_card(
            theme,
            vec![timeout_low_row, timeout_normal_row, pause_on_hover_row, history_limit_row],
            s,
            border_w,
        ),
        s,
    );

    // Section 4 — Sound
    let sound_enabled_row = notifications_toggle_row(
        theme,
        "Notification Sound",
        Some("Play a sound when notifications arrive"),
        notif.sound_enabled,
        SettingsAction::SetNotificationsSoundEnabled(!notif.sound_enabled),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );

    let preset_options = [
        ("Subtle", NotificationSoundPreset::Subtle),
        ("Chime", NotificationSoundPreset::Chime),
        ("Pop", NotificationSoundPreset::Pop),
        ("Custom", NotificationSoundPreset::Custom),
    ]
    .map(|(label, preset)| {
        (label, notif.sound_preset == preset, SettingsAction::SetNotificationsSoundPreset(preset))
    });
    let sound_preset_row = notifications_segmented_row(
        theme,
        "Sound Preset",
        Some("Chime style played for incoming notifications"),
        &preset_options,
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );

    let mut sound_rows = vec![sound_enabled_row, sound_preset_row];

    if notif.sound_preset == NotificationSoundPreset::Custom {
        let file_display = notif
            .sound_file
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "No file selected".to_string());
        let mut file_controls = vec![ghost_button(
            theme,
            "Set Path",
            false,
            Some(SettingsAction::OpenNotificationSoundFileModal),
            hovered,
            s,
            next_hit_id,
            hits,
        )];
        if notif.sound_file.is_some() {
            file_controls.push(ghost_button(
                theme,
                "Clear",
                false,
                Some(SettingsAction::SetNotificationsSoundFile(None)),
                hovered,
                s,
                next_hit_id,
                hits,
            ));
        }
        let file_controls_row = UiNode {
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
            content: UiContent::Container(file_controls),
        };
        sound_rows.push(card_row(
            vec![row_with_control(theme, "Sound File", Some(&file_display), file_controls_row, s)],
            s,
        ));
    }

    let volume_options =
        [("25%", 25), ("50%", 50), ("70%", 70), ("100%", 100)].map(|(label, v)| {
            (label, notif.sound_volume == v, SettingsAction::SetNotificationsSoundVolume(v))
        });
    sound_rows.push(notifications_segmented_row(
        theme,
        "Volume",
        Some("Playback volume for notification sounds"),
        &volume_options,
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    ));

    let preview_sound_btn = ghost_button(
        theme,
        "Preview Sound",
        false,
        desktop
            .dnd
            .map(|_| SettingsAction::PreviewNotificationSound),
        hovered,
        s,
        next_hit_id,
        hits,
    );
    sound_rows.push(card_row(
        vec![row_with_control(
            theme,
            "Preview",
            Some("Play the configured notification sound now"),
            preview_sound_btn,
            s,
        )],
        s,
    ));

    let sound_section = section_group(
        section_header_row(theme, "Sound", None, s),
        grouped_card(theme, sound_rows, s, border_w),
        s,
    );

    // Section 5 — Per-Application Rules
    let mut app_entries: Vec<(String, Option<&NotificationAppRule>)> = Vec::new();
    for rule in &notif.app_rules {
        if let Some(existing) = app_entries
            .iter_mut()
            .find(|(name, _)| name.eq_ignore_ascii_case(&rule.app_name))
        {
            *existing = (rule.app_name.clone(), Some(rule));
        } else {
            app_entries.push((rule.app_name.clone(), Some(rule)));
        }
    }
    for seen in &desktop.notification_apps {
        let trimmed = seen.trim();
        if trimmed.is_empty()
            || app_entries
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case(trimmed))
        {
            continue;
        }
        app_entries.push((trimmed.to_string(), None));
    }
    app_entries.sort_by(|a, b| {
        a.0.to_ascii_lowercase()
            .cmp(&b.0.to_ascii_lowercase())
            .then_with(|| a.0.cmp(&b.0))
    });

    let app_rows = if app_entries.is_empty() {
        vec![card_row(
            vec![text_node(
                "No applications seen yet. Click \"+ Add App\" to add a rule.",
                theme,
                12.0 * s,
                false,
                theme.muted,
            )],
            s,
        )]
    } else {
        app_entries
            .into_iter()
            .map(|(app_name, configured_rule)| {
                let mode = configured_rule
                    .map(|r| r.mode)
                    .unwrap_or(NotificationAppMode::Default);
                let bypass_dnd = configured_rule.is_some_and(|r| r.bypass_dnd);
                let sound = configured_rule.and_then(|r| r.sound);

                let name_col = UiNode {
                    style: Style {
                        display: Display::Flex,
                        flex_direction: FlexDirection::Column,
                        flex_grow: 1.0,
                        flex_basis: Dimension::length(0.0),
                        min_size: Size {
                            width: LengthPercentageAuto::length(0.0),
                            height: LengthPercentageAuto::auto(),
                        },
                        ..Default::default()
                    },
                    background: UiBackground::None,
                    hit_id: None,
                    content: UiContent::Container(vec![text_node(
                        &app_name,
                        theme,
                        13.0 * s,
                        true,
                        theme.text,
                    )]),
                };

                let mode_options = [
                    ("Default", NotificationAppMode::Default),
                    ("Silent", NotificationAppMode::Silent),
                    ("Blocked", NotificationAppMode::Blocked),
                ]
                .map(|(label, target)| {
                    (
                        label,
                        mode == target,
                        SettingsAction::SetNotificationAppRule(NotificationAppRule {
                            app_name: app_name.clone(),
                            mode: target,
                            bypass_dnd,
                            sound,
                        }),
                    )
                });
                let mut controls = vec![segmented_pills(
                    theme,
                    &mode_options,
                    hovered,
                    s,
                    border_w,
                    next_hit_id,
                    hits,
                )];
                if mode == NotificationAppMode::Default {
                    controls.push(pill_button(
                        theme,
                        "Bypass DND",
                        bypass_dnd,
                        Some(SettingsAction::SetNotificationAppRule(NotificationAppRule {
                            app_name: app_name.clone(),
                            mode,
                            bypass_dnd: !bypass_dnd,
                            sound,
                        })),
                        hovered,
                        s,
                        border_w,
                        next_hit_id,
                        hits,
                    ));
                    let sound_enabled = sound != Some(false);
                    controls.push(pill_button(
                        theme,
                        "Sound",
                        sound_enabled,
                        Some(SettingsAction::SetNotificationAppRule(NotificationAppRule {
                            app_name: app_name.clone(),
                            mode,
                            bypass_dnd,
                            sound: if sound_enabled { Some(false) } else { None },
                        })),
                        hovered,
                        s,
                        border_w,
                        next_hit_id,
                        hits,
                    ));
                }
                if configured_rule.is_some() {
                    controls.push(ghost_button(
                        theme,
                        "Reset",
                        false,
                        Some(SettingsAction::RemoveNotificationAppRule(app_name)),
                        hovered,
                        s,
                        next_hit_id,
                        hits,
                    ));
                }

                let controls_row = UiNode {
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
                    content: UiContent::Container(controls),
                };

                card_row(vec![name_col, controls_row], s)
            })
            .collect()
    };

    let add_app_btn = ghost_button(
        theme,
        "+ Add App",
        false,
        Some(SettingsAction::OpenAddNotificationAppModal),
        hovered,
        s,
        next_hit_id,
        hits,
    );
    let per_app_section = section_group(
        section_header_row(theme, "Per-Application Rules", Some(add_app_btn), s),
        grouped_card(theme, app_rows, s, border_w),
        s,
    );

    vec![interruption_section, placement_section, timing_section, sound_section, per_app_section]
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_default_apps_page(
    theme: &ThemeConfig,
    desktop: &DesktopUiData,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    let mut default_apps_rows = Vec::with_capacity(desktop.default_apps.categories.len());

    for (category, current_id, candidates) in &desktop.default_apps.categories {
        let cat_header = text_node(category.label(), theme, 12.0 * s, true, theme.secondary_text);
        let body = if candidates.is_empty() {
            text_node("No installed apps found", theme, 12.0 * s, false, theme.muted)
        } else {
            let pills: Vec<UiNode> = candidates
                .iter()
                .map(|c| {
                    let active = current_id.as_deref() == Some(c.desktop_id.as_str());
                    pill_button(
                        theme,
                        &c.name,
                        active,
                        Some(SettingsAction::SetDefaultApp {
                            category: *category,
                            desktop_id: c.desktop_id.clone(),
                        }),
                        hovered,
                        s,
                        border_w,
                        next_hit_id,
                        hits,
                    )
                })
                .collect();
            UiNode {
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
                content: UiContent::Container(pills),
            }
        };

        default_apps_rows.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                box_sizing: BoxSizing::BorderBox,
                size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                padding: taffy::Rect {
                    left: LengthPercentage::length(16.0 * s),
                    right: LengthPercentage::length(16.0 * s),
                    top: LengthPercentage::length(11.0 * s),
                    bottom: LengthPercentage::length(11.0 * s),
                },
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(6.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![cat_header, body]),
        });
    }

    let default_apps_section = section_group(
        section_header_row(theme, "Default Applications", None, s),
        grouped_card(theme, default_apps_rows, s, border_w),
        s,
    );
    vec![default_apps_section]
}
