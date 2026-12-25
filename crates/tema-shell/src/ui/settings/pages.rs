use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, Dimension, Display, FlexDirection, FlexWrap, LengthPercentage, Size, Style,
};

use crate::{
    about::SystemAboutInfo,
    audio::AudioState,
    config::{
        AnimationStyle, BarPosition, LauncherLayout, ShellConfig, SwitcherAnimation, SwitcherStyle,
        ThemePreset,
    },
    dbus::DbusSnapshot,
    ui::layout::{HitId, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        pill_button, segmented_pills, setting_card, setting_header, setting_row_card, slider_card,
        theme_swatch_card, toggle_switch,
    },
    CompositorUiData, DesktopUiData, HoverTarget, SettingsAction, SettingsPage, SettingsSlider,
    BAR_HEIGHT_MAX, BAR_HEIGHT_MIN, BAR_RADIUS_MAX, FIRST_CONTENT_HIT_ID, GAP_MAX,
    LAUNCHER_MAX_RESULTS_MAX, LAUNCHER_MAX_RESULTS_MIN, SWITCHER_CARD_WIDTH_MAX,
    SWITCHER_CARD_WIDTH_MIN, TERMINAL_PRESETS,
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
            &compositor.settings,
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
        SettingsPage::Displays => super::displays::build_displays_page(
            theme,
            compositor,
            hovered,
            s,
            border_w,
            &mut next_hit_id,
            hits,
        ),
        SettingsPage::TilingGaps => {
            let outer_ratio = (compositor.settings.outer_gap.min(GAP_MAX) as f32 / GAP_MAX as f32)
                .clamp(0.0, 1.0);
            let inner_ratio = (compositor.settings.inner_gap.min(GAP_MAX) as f32 / GAP_MAX as f32)
                .clamp(0.0, 1.0);
            let outer_gap_card = slider_card(
                theme,
                "Outer Gap",
                Some("Spacing between tiled windows and screen edges (0–64 px)"),
                format!("{} px", compositor.settings.outer_gap),
                SettingsSlider::OuterGap,
                outer_ratio,
                hovered,
                s,
                border_w,
            );
            let inner_gap_card = slider_card(
                theme,
                "Inner Gap",
                Some("Spacing between adjacent tiled windows (0–64 px)"),
                format!("{} px", compositor.settings.inner_gap),
                SettingsSlider::InnerGap,
                inner_ratio,
                hovered,
                s,
                border_w,
            );

            vec![outer_gap_card, inner_gap_card]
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
        SettingsPage::Keyboard => super::keyboard::build_keyboard_page(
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
