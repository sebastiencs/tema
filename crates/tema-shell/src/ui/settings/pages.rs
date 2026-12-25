use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, BoxSizing, Dimension, Display, FlexDirection, FlexWrap, LengthPercentage,
    Size, Style,
};

use crate::{
    about::SystemAboutInfo,
    audio::AudioState,
    config::{
        AnimationStyle, BarPosition, LauncherLayout, ShellConfig, SwitcherAnimation, SwitcherStyle,
        ThemePreset,
    },
    dbus::DbusSnapshot,
    settings::kdl_edit::{OutputScaleSetting, VrrMode, MAX_NIGHT_BRIGHTNESS, MIN_NIGHT_BRIGHTNESS},
    ui::layout::{fade_rgba, HitId, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        pill_button, rounded_style, row_with_control, segmented_pills, setting_card,
        setting_header, setting_row_card, slider_block, slider_card, text_node, theme_swatch_card,
        toggle_switch, uniform_padding,
    },
    CompositorUiData, DesktopUiData, HoverTarget, SettingsAction, SettingsPage, SettingsSlider,
    BAR_HEIGHT_MAX, BAR_HEIGHT_MIN, BAR_RADIUS_MAX, FIRST_CONTENT_HIT_ID, GAP_MAX,
    LAUNCHER_MAX_RESULTS_MAX, LAUNCHER_MAX_RESULTS_MIN, NIGHT_TEMP_MAX, NIGHT_TEMP_MIN,
    SWITCHER_CARD_WIDTH_MAX, SWITCHER_CARD_WIDTH_MIN, TERMINAL_PRESETS,
};

#[allow(clippy::too_many_arguments)]
pub(super) fn build_page_content(
    page: SettingsPage,
    config: &ShellConfig,
    compositor: &CompositorUiData,
    dbus: &DbusSnapshot,
    audio: &AudioState,
    about: &SystemAboutInfo,
    desktop: &DesktopUiData,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    let theme = &config.theme;
    let mut next_hit_id = FIRST_CONTENT_HIT_ID;

    match page {
        SettingsPage::Wifi => super::wifi::build_wifi_page(
            theme,
            &dbus.wifi,
            hovered,
            s,
            border_w,
            &mut next_hit_id,
            hits,
        ),
        SettingsPage::Bluetooth => super::bluetooth::build_bluetooth_page(
            theme,
            &dbus.bluetooth,
            hovered,
            s,
            border_w,
            &mut next_hit_id,
            hits,
        ),
        SettingsPage::Sound => super::sound::build_sound_page(
            theme,
            audio,
            hovered,
            s,
            border_w,
            &mut next_hit_id,
            hits,
        ),
        SettingsPage::Power => super::power::build_power_page(
            theme,
            &dbus.battery,
            &dbus.brightness,
            &dbus.power_profile,
            hovered,
            s,
            border_w,
            &mut next_hit_id,
            hits,
        ),
        SettingsPage::Appearance => {
            let presets = [
                (ThemePreset::ClearNavy, "Clear Navy"),
                (ThemePreset::GraphiteIce, "Graphite Ice"),
                (ThemePreset::TokyoNight, "Tokyo Night"),
            ];
            let cards: Vec<UiNode> = presets
                .into_iter()
                .map(|(preset, label)| {
                    theme_swatch_card(
                        preset,
                        label,
                        theme,
                        hovered,
                        s,
                        border_w,
                        &mut next_hit_id,
                        hits,
                    )
                })
                .collect();

            let theme_row = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                    gap: Size {
                        width: LengthPercentage::length(12.0 * s),
                        height: LengthPercentage::ZERO,
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(cards),
            };

            let theme_card = setting_card(
                theme,
                vec![
                    setting_header(
                        theme,
                        "Theme Preset",
                        Some("Applies live to both Tema Settings and the desktop shell"),
                        s,
                    ),
                    theme_row,
                ],
                s,
                border_w,
            );

            let anim_pills = segmented_pills(
                theme,
                &[
                    (
                        "Smooth",
                        config.animations.style == AnimationStyle::Smooth,
                        SettingsAction::SetAnimationStyle(AnimationStyle::Smooth),
                    ),
                    (
                        "Spring",
                        config.animations.style == AnimationStyle::Spring,
                        SettingsAction::SetAnimationStyle(AnimationStyle::Spring),
                    ),
                ],
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );

            let bar_pos_pills = segmented_pills(
                theme,
                &[
                    (
                        "Top",
                        config.bar.position == BarPosition::Top,
                        SettingsAction::SetBarPosition(BarPosition::Top),
                    ),
                    (
                        "Bottom",
                        config.bar.position == BarPosition::Bottom,
                        SettingsAction::SetBarPosition(BarPosition::Bottom),
                    ),
                ],
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );

            vec![
                theme_card,
                setting_row_card(
                    theme,
                    "Animations",
                    Some("Motion curve used across popups and overlays"),
                    anim_pills,
                    s,
                    border_w,
                ),
                setting_row_card(
                    theme,
                    "Bar Position",
                    Some("Quick toggle for the panel screen edge"),
                    bar_pos_pills,
                    s,
                    border_w,
                ),
            ]
        }
        SettingsPage::Bar => {
            let pos_pills = segmented_pills(
                theme,
                &[
                    (
                        "Top",
                        config.bar.position == BarPosition::Top,
                        SettingsAction::SetBarPosition(BarPosition::Top),
                    ),
                    (
                        "Bottom",
                        config.bar.position == BarPosition::Bottom,
                        SettingsAction::SetBarPosition(BarPosition::Bottom),
                    ),
                ],
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );

            let height_ratio = ((config.bar.height as f32 - BAR_HEIGHT_MIN as f32)
                / (BAR_HEIGHT_MAX - BAR_HEIGHT_MIN) as f32)
                .clamp(0.0, 1.0);
            let height_card = slider_card(
                theme,
                "Height",
                Some("Panel thickness in logical pixels (24–96 px)"),
                format!("{} px", config.bar.height),
                SettingsSlider::BarHeight,
                height_ratio,
                hovered,
                s,
                border_w,
            );

            let radius_ratio = (config.bar.radius as f32 / BAR_RADIUS_MAX as f32).clamp(0.0, 1.0);
            let radius_card = slider_card(
                theme,
                "Corner Radius",
                Some("Outer corner rounding of the bar surface (0–32 px)"),
                format!("{} px", config.bar.radius),
                SettingsSlider::BarRadius,
                radius_ratio,
                hovered,
                s,
                border_w,
            );

            vec![
                setting_row_card(
                    theme,
                    "Position",
                    Some("Screen edge where the status bar anchors"),
                    pos_pills,
                    s,
                    border_w,
                ),
                height_card,
                radius_card,
            ]
        }
        SettingsPage::Launcher => {
            let layout_pills = segmented_pills(
                theme,
                &[
                    (
                        "Palette",
                        config.launcher.layout == LauncherLayout::Palette,
                        SettingsAction::SetLauncherLayout(LauncherLayout::Palette),
                    ),
                    (
                        "Split",
                        config.launcher.layout == LauncherLayout::Split,
                        SettingsAction::SetLauncherLayout(LauncherLayout::Split),
                    ),
                    (
                        "Bento",
                        config.launcher.layout == LauncherLayout::Bento,
                        SettingsAction::SetLauncherLayout(LauncherLayout::Bento),
                    ),
                    (
                        "Minimal",
                        config.launcher.layout == LauncherLayout::Minimal,
                        SettingsAction::SetLauncherLayout(LauncherLayout::Minimal),
                    ),
                ],
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );

            let max_results_ratio = ((config.launcher.max_results as f32
                - LAUNCHER_MAX_RESULTS_MIN as f32)
                / (LAUNCHER_MAX_RESULTS_MAX - LAUNCHER_MAX_RESULTS_MIN) as f32)
                .clamp(0.0, 1.0);
            let max_results_card = slider_card(
                theme,
                "Max Results",
                Some("Maximum search results shown in the launcher (1–50)"),
                format!("{}", config.launcher.max_results),
                SettingsSlider::LauncherMaxResults,
                max_results_ratio,
                hovered,
                s,
                border_w,
            );

            let toggle = toggle_switch(
                theme,
                config.launcher.show_actions,
                SettingsAction::SetLauncherShowActions(!config.launcher.show_actions),
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );

            let mut terminal_options: Vec<(&str, bool, SettingsAction)> = vec![(
                "Auto-Detect",
                config.launcher.terminal.is_none(),
                SettingsAction::SetLauncherTerminal(None),
            )];
            for &preset in &TERMINAL_PRESETS {
                terminal_options.push((
                    preset,
                    config.launcher.terminal.as_deref() == Some(preset),
                    SettingsAction::SetLauncherTerminal(Some(preset.to_string())),
                ));
            }

            let mut terminal_pill_nodes: Vec<UiNode> = terminal_options
                .into_iter()
                .map(|(label, active, action)| {
                    pill_button(
                        theme,
                        label,
                        active,
                        Some(action),
                        hovered,
                        s,
                        border_w,
                        &mut next_hit_id,
                        hits,
                    )
                })
                .collect();

            if let Some(custom) = config
                .launcher
                .terminal
                .as_deref()
                .filter(|cmd| !TERMINAL_PRESETS.contains(cmd))
            {
                terminal_pill_nodes.push(pill_button(
                    theme,
                    &format!("Custom: {custom}"),
                    true,
                    None,
                    hovered,
                    s,
                    border_w,
                    &mut next_hit_id,
                    hits,
                ));
            }

            let terminal_group = UiNode {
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
                content: UiContent::Container(terminal_pill_nodes),
            };

            let terminal_card = setting_card(
                theme,
                vec![
                    setting_header(
                        theme,
                        "Terminal",
                        Some("Command prefix used when launching terminal desktop entries"),
                        s,
                    ),
                    terminal_group,
                ],
                s,
                border_w,
            );

            vec![
                setting_card(
                    theme,
                    vec![
                        setting_header(
                            theme,
                            "Layout",
                            Some("Visual arrangement of the application launcher"),
                            s,
                        ),
                        layout_pills,
                    ],
                    s,
                    border_w,
                ),
                max_results_card,
                setting_row_card(
                    theme,
                    "Show System Actions",
                    Some("Include lock, suspend, reboot, and power actions in results"),
                    toggle,
                    s,
                    border_w,
                ),
                terminal_card,
            ]
        }
        SettingsPage::WindowSwitcher => {
            let style_pills = segmented_pills(
                theme,
                &[
                    (
                        "Thumbnail Strip",
                        config.switcher.style == SwitcherStyle::Strip,
                        SettingsAction::SetSwitcherStyle(SwitcherStyle::Strip),
                    ),
                    (
                        "Icon Dock",
                        config.switcher.style == SwitcherStyle::Dock,
                        SettingsAction::SetSwitcherStyle(SwitcherStyle::Dock),
                    ),
                    (
                        "Focus Carousel",
                        config.switcher.style == SwitcherStyle::Carousel,
                        SettingsAction::SetSwitcherStyle(SwitcherStyle::Carousel),
                    ),
                ],
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );

            let animation_pills = segmented_pills(
                theme,
                &[
                    (
                        "Lift & Pop",
                        config.switcher.animation == SwitcherAnimation::Lift,
                        SettingsAction::SetSwitcherAnimation(SwitcherAnimation::Lift),
                    ),
                    (
                        "Gliding Frame",
                        config.switcher.animation == SwitcherAnimation::Glide,
                        SettingsAction::SetSwitcherAnimation(SwitcherAnimation::Glide),
                    ),
                    (
                        "Lift + Glide",
                        config.switcher.animation == SwitcherAnimation::Both,
                        SettingsAction::SetSwitcherAnimation(SwitcherAnimation::Both),
                    ),
                ],
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );

            let width_ratio = ((config.switcher.card_width as f32
                - SWITCHER_CARD_WIDTH_MIN as f32)
                / (SWITCHER_CARD_WIDTH_MAX - SWITCHER_CARD_WIDTH_MIN) as f32)
                .clamp(0.0, 1.0);
            let card_width_card = slider_card(
                theme,
                "Strip Card Width",
                Some("Thumbnail card width in logical pixels for Thumbnail Strip (140–360 px)"),
                format!("{} px", config.switcher.card_width),
                SettingsSlider::SwitcherCardWidth,
                width_ratio,
                hovered,
                s,
                border_w,
            );

            vec![
                setting_card(
                    theme,
                    vec![
                        setting_header(
                            theme,
                            "Switcher Layout",
                            Some("Visual style of the Alt+Tab window switcher overlay"),
                            s,
                        ),
                        style_pills,
                    ],
                    s,
                    border_w,
                ),
                setting_card(
                    theme,
                    vec![
                        setting_header(
                            theme,
                            "Selection Animation",
                            Some("Transition style when cycling windows in Thumbnail Strip"),
                            s,
                        ),
                        animation_pills,
                    ],
                    s,
                    border_w,
                ),
                card_width_card,
            ]
        }
        SettingsPage::DisplaysGaps => {
            struct DisplayRow {
                name: String,
                status: String,
                live_scale: Option<f64>,
            }

            let mut display_rows: Vec<DisplayRow> = compositor
                .outputs
                .iter()
                .map(|output| {
                    let status = if output.enabled && output.width > 0 && output.height > 0 {
                        format!(
                            "{}x{} @ {}Hz",
                            output.width,
                            output.height,
                            (output.refresh_mhz + 500) / 1000
                        )
                    } else {
                        "Disabled".to_string()
                    };
                    let live_scale =
                        (output.scale.is_finite() && output.scale > 0.0).then_some(output.scale);
                    DisplayRow { name: output.name.clone(), status, live_scale }
                })
                .collect();

            for name in compositor.settings.output_scales.keys() {
                if !compositor.outputs.iter().any(|o| o.name == *name) {
                    display_rows.push(DisplayRow {
                        name: name.clone(),
                        status: "Disconnected".to_string(),
                        live_scale: None,
                    });
                }
            }

            let mut display_children = vec![setting_header(
                theme,
                "Connected Displays",
                Some("Per-output scaling written to ~/.config/tema/config.kdl"),
                s,
            )];

            if display_rows.is_empty() {
                display_children.push(text_node(
                    "No connected outputs detected",
                    theme,
                    12.0 * s,
                    false,
                    theme.muted,
                ));
            } else {
                let scale_options = [
                    ("Auto", OutputScaleSetting::Auto),
                    ("1x", OutputScaleSetting::Factor(1.0)),
                    ("1.25x", OutputScaleSetting::Factor(1.25)),
                    ("1.5x", OutputScaleSetting::Factor(1.5)),
                    ("1.75x", OutputScaleSetting::Factor(1.75)),
                    ("2x", OutputScaleSetting::Factor(2.0)),
                ];
                for row in display_rows {
                    let configured = compositor
                        .settings
                        .output_scales
                        .get(&row.name)
                        .copied()
                        .unwrap_or(OutputScaleSetting::Auto);
                    let scale_label = match configured {
                        OutputScaleSetting::Auto => match row.live_scale {
                            Some(live) => format!("Auto ({live:.2}x)"),
                            None => "Auto".to_string(),
                        },
                        OutputScaleSetting::Factor(f) => format!("{f:.2}x"),
                    };
                    let subtitle = format!("{} · Scale: {scale_label}", row.status);
                    let pills: Vec<UiNode> = scale_options
                        .iter()
                        .map(|(label, target)| {
                            pill_button(
                                theme,
                                label,
                                output_scale_matches(configured, *target),
                                Some(SettingsAction::SetOutputScale(row.name.clone(), *target)),
                                hovered,
                                s,
                                border_w,
                                &mut next_hit_id,
                                hits,
                            )
                        })
                        .collect();
                    let pill_row = UiNode {
                        style: Style {
                            display: Display::Flex,
                            flex_direction: FlexDirection::Row,
                            flex_wrap: FlexWrap::Wrap,
                            size: Size {
                                width: Dimension::percent(1.0),
                                height: Dimension::auto(),
                            },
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
                    display_children.push(UiNode {
                        style: Style {
                            display: Display::Flex,
                            flex_direction: FlexDirection::Column,
                            box_sizing: BoxSizing::BorderBox,
                            size: Size {
                                width: Dimension::percent(1.0),
                                height: Dimension::auto(),
                            },
                            padding: uniform_padding(12.0 * s),
                            border: uniform_padding(border_w),
                            gap: Size {
                                width: LengthPercentage::ZERO,
                                height: LengthPercentage::length(10.0 * s),
                            },
                            ..Default::default()
                        },
                        background: UiBackground::RoundedRect(rounded_style(
                            fade_rgba(theme.background, 0.55),
                            8.0 * s,
                            border_w,
                            theme.accent,
                        )),
                        hit_id: None,
                        content: UiContent::Container(vec![
                            setting_header(theme, &row.name, Some(&subtitle), s),
                            pill_row,
                        ]),
                    });
                }
            }

            let displays_card = setting_card(theme, display_children, s, border_w);

            let vrr_pills = segmented_pills(
                theme,
                &[
                    (
                        "Off",
                        compositor.settings.vrr == VrrMode::Off,
                        SettingsAction::SetVrr(VrrMode::Off),
                    ),
                    (
                        "On",
                        compositor.settings.vrr == VrrMode::On,
                        SettingsAction::SetVrr(VrrMode::On),
                    ),
                    (
                        "Auto",
                        compositor.settings.vrr == VrrMode::Auto,
                        SettingsAction::SetVrr(VrrMode::Auto),
                    ),
                ],
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );
            let vrr_card = setting_row_card(
                theme,
                "Variable Refresh Rate (VRR)",
                Some("Adaptive sync mode for supported displays"),
                vrr_pills,
                s,
                border_w,
            );

            let outer_ratio = (compositor.settings.outer_gap.min(GAP_MAX) as f32 / GAP_MAX as f32)
                .clamp(0.0, 1.0);
            let inner_ratio = (compositor.settings.inner_gap.min(GAP_MAX) as f32 / GAP_MAX as f32)
                .clamp(0.0, 1.0);
            let gaps_card = setting_card(
                theme,
                vec![
                    setting_header(
                        theme,
                        "Window Gaps",
                        Some("Spacing around and between tiled windows (0–64 px)"),
                        s,
                    ),
                    slider_block(
                        theme,
                        "Outer Gap",
                        None,
                        format!("{} px", compositor.settings.outer_gap),
                        SettingsSlider::OuterGap,
                        outer_ratio,
                        hovered,
                        s,
                        border_w,
                    ),
                    slider_block(
                        theme,
                        "Inner Gap",
                        None,
                        format!("{} px", compositor.settings.inner_gap),
                        SettingsSlider::InnerGap,
                        inner_ratio,
                        hovered,
                        s,
                        border_w,
                    ),
                ],
                s,
                border_w,
            );

            vec![displays_card, vrr_card, gaps_card]
        }
        SettingsPage::NightLightInput => {
            let nl_subtitle = if compositor.ipc_connected {
                "Live via tema IPC"
            } else {
                "Saved to tema/config.kdl (compositor offline)"
            };
            let nl_toggle = toggle_switch(
                theme,
                compositor.settings.night_light_enabled,
                SettingsAction::SetNightLightEnabled(!compositor.settings.night_light_enabled),
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );
            let nl_header = row_with_control(theme, "Night Light", Some(nl_subtitle), nl_toggle, s);

            let temp_ratio = ((compositor.settings.night_light_temperature as f32
                - NIGHT_TEMP_MIN as f32)
                / (NIGHT_TEMP_MAX - NIGHT_TEMP_MIN) as f32)
                .clamp(0.0, 1.0);
            let temp_block = slider_block(
                theme,
                "Color Temperature",
                Some("Warmth applied while Night Light is enabled (1000–6500 K)"),
                format!("{} K", compositor.settings.night_light_temperature),
                SettingsSlider::NightLightTemperature,
                temp_ratio,
                hovered,
                s,
                border_w,
            );

            let brightness_clamped = compositor
                .settings
                .night_light_brightness
                .clamp(MIN_NIGHT_BRIGHTNESS, MAX_NIGHT_BRIGHTNESS);
            let brightness_ratio = ((brightness_clamped - MIN_NIGHT_BRIGHTNESS)
                / (MAX_NIGHT_BRIGHTNESS - MIN_NIGHT_BRIGHTNESS))
                .clamp(0.0, 1.0);
            let brightness_pct = (brightness_clamped * 100.0).round() as u32;
            let brightness_block = slider_block(
                theme,
                "Night Brightness",
                Some("Screen dimming level during Night Light (10%–100%)"),
                format!("{brightness_pct}%"),
                SettingsSlider::NightLightBrightness,
                brightness_ratio,
                hovered,
                s,
                border_w,
            );

            let night_light_card =
                setting_card(theme, vec![nl_header, temp_block, brightness_block], s, border_w);

            vec![night_light_card]
        }
        SettingsPage::MouseTouchpad => super::input::build_input_page(
            theme,
            compositor,
            hovered,
            s,
            border_w,
            &mut next_hit_id,
            hits,
        ),
        SettingsPage::NotificationsApps => super::desktop::build_notifications_apps_page(
            theme,
            desktop,
            hovered,
            s,
            border_w,
            &mut next_hit_id,
            hits,
        ),
        SettingsPage::DateTime => super::datetime::build_datetime_page(
            theme,
            &config.bar,
            &dbus.datetime,
            hovered,
            s,
            border_w,
            &mut next_hit_id,
            hits,
        ),
        SettingsPage::UsersAbout => super::about::build_about_page(theme, about, s, border_w),
    }
}

fn output_scale_matches(configured: OutputScaleSetting, target: OutputScaleSetting) -> bool {
    match (configured, target) {
        (OutputScaleSetting::Auto, OutputScaleSetting::Auto) => true,
        (OutputScaleSetting::Factor(a), OutputScaleSetting::Factor(b)) => (a - b).abs() < 0.01,
        _ => false,
    }
}
