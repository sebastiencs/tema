use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, LengthPercentage,
    LengthPercentageAuto, Size, Style,
};

use crate::{
    about::SystemAboutInfo,
    audio::AudioState,
    config::{
        AnimationStyle, BarPosition, BarWorkspacesPosition, LauncherLayout, ShellConfig,
        SwitcherAnimation, SwitcherStyle, ThemePreset, WallpaperMode,
    },
    dbus::DbusSnapshot,
    ddc::DdcSnapshot,
    ui::layout::{HitId, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        card_row, ghost_button, grouped_card, growing_column, kv_row, pill_button,
        row_with_control, section_group, section_header_row, segmented_pills, select_row,
        setting_header, slider_block, text_node, theme_swatch_card, toggle_switch,
    },
    CompositorUiData, DesktopUiData, DropdownId, DropdownOption, DropdownRegistry, HoverTarget,
    SettingsAction, SettingsPage, SettingsSlider, BAR_HEIGHT_MAX, BAR_HEIGHT_MIN, BAR_RADIUS_MAX,
    FIRST_CONTENT_HIT_ID, GAP_MAX, LAUNCHER_MAX_RESULTS_MAX, LAUNCHER_MAX_RESULTS_MIN,
    SWITCHER_CARD_WIDTH_MAX, SWITCHER_CARD_WIDTH_MIN, TERMINAL_PRESETS,
};

#[allow(clippy::too_many_arguments)]
#[cfg(test)]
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
    let mut dropdowns = HashMap::new();
    let ddc = DdcSnapshot::default();
    build_page_content_with_options(
        page,
        config,
        compositor,
        dbus,
        &ddc,
        audio,
        about,
        desktop,
        hovered,
        s,
        border_w,
        None,
        0,
        None,
        None,
        false,
        "right-index-finger",
        None,
        None,
        &mut dropdowns,
        hits,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_page_content_with_options(
    page: SettingsPage,
    config: &ShellConfig,
    compositor: &CompositorUiData,
    dbus: &DbusSnapshot,
    ddc: &DdcSnapshot,
    audio: &AudioState,
    about: &SystemAboutInfo,
    desktop: &DesktopUiData,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    wifi_list_height_px: Option<f32>,
    spinner_frame: u8,
    confirming_remove_printer: Option<&str>,
    confirm_remove_vpn: Option<&str>,
    tailscale_peers_expanded: bool,
    selected_enroll_finger: &str,
    selected_firewall_zone: Option<&str>,
    open_dropdown: Option<DropdownId>,
    dropdowns: &mut DropdownRegistry,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    let theme = &config.theme;
    let mut next_hit_id = FIRST_CONTENT_HIT_ID;

    match page {
        SettingsPage::Wifi => {
            let mut nodes = super::wifi::build_wifi_page(
                theme,
                &dbus.wifi,
                &dbus.vpn,
                hovered,
                s,
                border_w,
                wifi_list_height_px,
                spinner_frame,
                confirm_remove_vpn,
                tailscale_peers_expanded,
                &mut next_hit_id,
                hits,
            );
            nodes.extend(super::firewall::build_firewall_sections(
                &dbus.firewall,
                selected_firewall_zone,
                theme,
                hovered,
                s,
                border_w,
                open_dropdown,
                dropdowns,
                &mut next_hit_id,
                hits,
            ));
            nodes
        }
        SettingsPage::Bluetooth => super::bluetooth::build_bluetooth_page(
            theme,
            &dbus.bluetooth,
            hovered,
            s,
            border_w,
            spinner_frame,
            &mut next_hit_id,
            hits,
        ),
        SettingsPage::Sound => super::sound::build_sound_page(
            theme,
            audio,
            hovered,
            s,
            border_w,
            open_dropdown,
            dropdowns,
            &mut next_hit_id,
            hits,
        ),
        SettingsPage::Power => super::power::build_power_page(
            theme,
            &dbus.battery,
            &dbus.power_profile,
            &compositor.settings,
            &config.power,
            &dbus.upower_root,
            dbus.power_capabilities,
            hovered,
            s,
            border_w,
            open_dropdown,
            dropdowns,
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

            let padded_theme_row = padded_column(
                vec![
                    text_node(
                        "Applies live to both Tema Settings and the desktop shell",
                        theme,
                        11.0 * s,
                        false,
                        theme.muted,
                    ),
                    theme_row,
                ],
                s,
            );
            let theme_section = section_group(
                section_header_row(theme, "Theme Preset", None, s),
                grouped_card(theme, vec![padded_theme_row], s, border_w),
                s,
            );

            let is_theme_default_wp =
                config.wallpaper == WallpaperMode::for_preset(config.theme.preset);
            let (wp_title, wp_sub) = if is_theme_default_wp {
                ("Theme Default", "Follows the active theme preset gradient".to_string())
            } else {
                match &config.wallpaper {
                    WallpaperMode::Image(path) => ("Custom Image", path.display().to_string()),
                    WallpaperMode::Directory(path) => {
                        ("Wallpaper Folder", path.display().to_string())
                    }
                    WallpaperMode::Gradient(_) => {
                        ("Custom Gradient", "Configured in config.kdl".to_string())
                    }
                }
            };
            let mut wp_controls = vec![
                pill_button(
                    theme,
                    "Image...",
                    false,
                    Some(SettingsAction::PickWallpaperImage),
                    hovered,
                    s,
                    border_w,
                    &mut next_hit_id,
                    hits,
                ),
                pill_button(
                    theme,
                    "Folder...",
                    false,
                    Some(SettingsAction::PickWallpaperDirectory),
                    hovered,
                    s,
                    border_w,
                    &mut next_hit_id,
                    hits,
                ),
            ];
            if !is_theme_default_wp {
                wp_controls.push(ghost_button(
                    theme,
                    "Reset",
                    false,
                    Some(SettingsAction::ResetWallpaperDefault),
                    hovered,
                    s,
                    &mut next_hit_id,
                    hits,
                ));
            }
            let wp_controls_row = UiNode {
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
                content: UiContent::Container(wp_controls),
            };
            let mut wp_sub_node = text_node(&wp_sub, theme, 11.5 * s, false, theme.muted);
            wp_sub_node.style.max_size = Size {
                width: LengthPercentageAuto::length(340.0 * s),
                height: LengthPercentageAuto::auto(),
            };
            let wp_left = growing_column(
                vec![text_node(wp_title, theme, 13.0 * s, true, theme.text), wp_sub_node],
                3.0 * s,
            );
            let wallpaper_section = section_group(
                section_header_row(theme, "Wallpaper", None, s),
                grouped_card(theme, vec![card_row(vec![wp_left, wp_controls_row], s)], s, border_w),
                s,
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

            let animations_row = row_with_control(
                theme,
                "Animations",
                Some("Motion curve used across popups and overlays"),
                anim_pills,
                s,
            );
            let bar_pos_row = row_with_control(
                theme,
                "Bar Position",
                Some("Quick toggle for the panel screen edge"),
                bar_pos_pills,
                s,
            );
            let motion_section = section_group(
                section_header_row(theme, "Motion & Shell", None, s),
                grouped_card(
                    theme,
                    vec![card_row(vec![animations_row], s), card_row(vec![bar_pos_row], s)],
                    s,
                    border_w,
                ),
                s,
            );

            vec![theme_section, wallpaper_section, motion_section]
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
            let position_row = row_with_control(
                theme,
                "Position",
                Some("Screen edge where the status bar anchors"),
                pos_pills,
                s,
            );

            let ws_pos = config.bar.workspaces_position();
            let ws_pos_pills = segmented_pills(
                theme,
                &[
                    (
                        "Left",
                        ws_pos == BarWorkspacesPosition::Left,
                        SettingsAction::SetBarWorkspacesPosition(BarWorkspacesPosition::Left),
                    ),
                    (
                        "Center",
                        ws_pos == BarWorkspacesPosition::Center,
                        SettingsAction::SetBarWorkspacesPosition(BarWorkspacesPosition::Center),
                    ),
                ],
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );
            let workspaces_pos_row = row_with_control(
                theme,
                "Workspaces",
                Some("Horizontal placement of the workspace strip"),
                ws_pos_pills,
                s,
            );

            let height_ratio = ((config.bar.height as f32 - BAR_HEIGHT_MIN as f32)
                / (BAR_HEIGHT_MAX - BAR_HEIGHT_MIN) as f32)
                .clamp(0.0, 1.0);
            let height_slider = slider_block(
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
            let corner_radius_slider = slider_block(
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

            vec![section_group(
                section_header_row(theme, "Panel", None, s),
                grouped_card(
                    theme,
                    vec![
                        card_row(vec![position_row], s),
                        card_row(vec![workspaces_pos_row], s),
                        card_row(vec![height_slider], s),
                        card_row(vec![corner_radius_slider], s),
                    ],
                    s,
                    border_w,
                ),
                s,
            )]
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
            let max_results_slider = slider_block(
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

            let mut terminal_options = vec![DropdownOption {
                label: "Auto-Detect".to_string(),
                subtitle: None,
                selected: config.launcher.terminal.is_none(),
                action: SettingsAction::SetLauncherTerminal(None),
            }];
            for &preset in &TERMINAL_PRESETS {
                terminal_options.push(DropdownOption {
                    label: preset.to_string(),
                    subtitle: None,
                    selected: config.launcher.terminal.as_deref() == Some(preset),
                    action: SettingsAction::SetLauncherTerminal(Some(preset.to_string())),
                });
            }
            if let Some(custom) = config
                .launcher
                .terminal
                .as_deref()
                .filter(|cmd| !TERMINAL_PRESETS.contains(cmd))
            {
                terminal_options.push(DropdownOption {
                    label: format!("Custom: {custom}"),
                    subtitle: None,
                    selected: true,
                    action: SettingsAction::SetLauncherTerminal(Some(custom.to_string())),
                });
            }
            let current_terminal_label = match config.launcher.terminal.as_deref() {
                None => "Auto-Detect".to_string(),
                Some(cmd) if TERMINAL_PRESETS.contains(&cmd) => cmd.to_string(),
                Some(custom) => format!("Custom: {custom}"),
            };

            let padded_layout_row = padded_column(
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
            );
            let system_actions_row = row_with_control(
                theme,
                "Show System Actions",
                Some("Include lock, suspend, reboot, and power actions in results"),
                toggle,
                s,
            );
            let terminal_row = select_row(
                "Terminal",
                Some("Command used for terminal entries"),
                &current_terminal_label,
                DropdownId::LauncherTerminal,
                terminal_options,
                open_dropdown,
                hovered,
                theme,
                s,
                border_w,
                &mut next_hit_id,
                hits,
                dropdowns,
            );

            vec![section_group(
                section_header_row(theme, "Launcher", None, s),
                grouped_card(
                    theme,
                    vec![
                        padded_layout_row,
                        card_row(vec![max_results_slider], s),
                        card_row(vec![system_actions_row], s),
                        terminal_row,
                    ],
                    s,
                    border_w,
                ),
                s,
            )]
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
            let card_width_slider = slider_block(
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

            let padded_layout_row = padded_column(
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
            );
            let padded_animation_row = padded_column(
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
            );

            vec![section_group(
                section_header_row(theme, "Window Switcher", None, s),
                grouped_card(
                    theme,
                    vec![
                        padded_layout_row,
                        padded_animation_row,
                        card_row(vec![card_width_slider], s),
                    ],
                    s,
                    border_w,
                ),
                s,
            )]
        }
        SettingsPage::Displays => super::displays::build_displays_page(
            theme,
            compositor,
            &dbus.brightness,
            ddc,
            hovered,
            s,
            border_w,
            open_dropdown,
            dropdowns,
            &mut next_hit_id,
            hits,
        ),
        SettingsPage::TilingGaps => {
            let outer_ratio = (compositor.settings.outer_gap.min(GAP_MAX) as f32 / GAP_MAX as f32)
                .clamp(0.0, 1.0);
            let inner_ratio = (compositor.settings.inner_gap.min(GAP_MAX) as f32 / GAP_MAX as f32)
                .clamp(0.0, 1.0);
            let outer_gap_slider = slider_block(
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
            let inner_gap_slider = slider_block(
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

            vec![section_group(
                section_header_row(theme, "Window Gaps", None, s),
                grouped_card(
                    theme,
                    vec![card_row(vec![outer_gap_slider], s), card_row(vec![inner_gap_slider], s)],
                    s,
                    border_w,
                ),
                s,
            )]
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
            open_dropdown,
            dropdowns,
            &mut next_hit_id,
            hits,
        ),
        SettingsPage::Printers => super::printers::build_printers_page(
            theme,
            &dbus.printers,
            confirming_remove_printer,
            hovered,
            s,
            border_w,
            spinner_frame,
            &mut next_hit_id,
            hits,
        ),
        SettingsPage::Devices => {
            build_devices_page(config, hovered, s, border_w, &mut next_hit_id, hits)
        }
        SettingsPage::Firmware => super::firmware::build_firmware_page(
            &dbus.firmware,
            spinner_frame,
            theme,
            hovered,
            s,
            border_w,
            &mut next_hit_id,
            hits,
        ),
        SettingsPage::Notifications => super::desktop::build_notifications_page(
            config,
            desktop,
            hovered,
            s,
            border_w,
            open_dropdown,
            dropdowns,
            &mut next_hit_id,
            hits,
        ),
        SettingsPage::Privacy => super::privacy::build_privacy_page(
            config,
            &dbus.permissions,
            audio,
            desktop,
            hovered,
            s,
            border_w,
            &mut next_hit_id,
            hits,
        ),
        SettingsPage::DefaultApps => super::desktop::build_default_apps_page(
            &config.theme,
            desktop,
            hovered,
            s,
            border_w,
            open_dropdown,
            dropdowns,
            &mut next_hit_id,
            hits,
        ),
        SettingsPage::StartupApps => super::autostart::build_autostart_page(
            theme,
            desktop,
            hovered,
            s,
            border_w,
            open_dropdown,
            dropdowns,
            &mut next_hit_id,
            hits,
        ),
        SettingsPage::DateTime => super::datetime::build_datetime_page(
            theme,
            &config.bar,
            &config.weather,
            &dbus.datetime,
            hovered,
            s,
            border_w,
            open_dropdown,
            dropdowns,
            &mut next_hit_id,
            hits,
        ),
        SettingsPage::Locale => super::locale::build_locale_page(
            theme,
            &dbus.locale,
            hovered,
            s,
            border_w,
            open_dropdown,
            dropdowns,
            &mut next_hit_id,
            hits,
        ),
        SettingsPage::Sharing => super::sharing::build_sharing_page(
            theme,
            &dbus.sharing,
            hovered,
            s,
            border_w,
            &mut next_hit_id,
            hits,
        ),
        SettingsPage::UsersAbout => {
            let mut sections = super::about::build_about_page(
                theme,
                about,
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );
            if let Some(fp_section) = super::fingerprint::build_fingerprint_section(
                &dbus.fingerprint,
                selected_enroll_finger,
                theme,
                hovered,
                s,
                border_w,
                open_dropdown,
                dropdowns,
                &mut next_hit_id,
                hits,
            ) {
                sections.push(fp_section);
            }
            sections
        }
    }
}

fn padded_column(children: Vec<UiNode>, s: f32) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            align_items: AlignItems::FLEX_START,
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
        content: UiContent::Container(children),
    }
}

#[allow(clippy::too_many_arguments)]
fn device_toggle_row(
    config: &ShellConfig,
    title: &str,
    subtitle: &str,
    enabled: bool,
    action: SettingsAction,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let theme = &config.theme;
    let toggle = toggle_switch(theme, enabled, action, hovered, s, border_w, next_hit_id, hits);
    card_row(vec![row_with_control(theme, title, Some(subtitle), toggle, s)], s)
}

fn build_devices_page(
    config: &ShellConfig,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    let theme = &config.theme;
    let d = &config.devices;

    let storage_rows = vec![
        device_toggle_row(
            config,
            "Auto-mount removable drives",
            "Automatically mount newly plugged USB drives and SD cards",
            d.auto_mount,
            SettingsAction::SetDevicesAutoMount(!d.auto_mount),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ),
        device_toggle_row(
            config,
            "Auto-open on mount",
            "Open the file manager when a removable volume mounts",
            d.auto_open,
            SettingsAction::SetDevicesAutoOpen(!d.auto_open),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ),
        device_toggle_row(
            config,
            "Storage notifications",
            "Show toast notifications with mount and eject actions",
            d.notify_storage,
            SettingsAction::SetDevicesNotifyStorage(!d.notify_storage),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ),
    ];
    let storage_section = section_group(
        section_header_row(theme, "Removable Storage", None, s),
        grouped_card(theme, storage_rows, s, border_w),
        s,
    );

    let hotplug_rows = vec![
        device_toggle_row(
            config,
            "External displays",
            "Notify when external monitors are connected or disconnected",
            d.notify_monitors,
            SettingsAction::SetDevicesNotifyMonitors(!d.notify_monitors),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ),
        device_toggle_row(
            config,
            "USB audio devices",
            "Notify when USB headsets, DACs, or speakers are plugged in",
            d.notify_usb_audio,
            SettingsAction::SetDevicesNotifyUsbAudio(!d.notify_usb_audio),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ),
        device_toggle_row(
            config,
            "Auto-switch to USB audio",
            "Automatically route audio output to newly plugged USB audio",
            d.auto_switch_usb_audio,
            SettingsAction::SetDevicesAutoSwitchUsbAudio(!d.auto_switch_usb_audio),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ),
        device_toggle_row(
            config,
            "Phones & cameras (MTP/PTP)",
            "Notify when Android phones or PTP cameras are connected",
            d.notify_mtp,
            SettingsAction::SetDevicesNotifyMtp(!d.notify_mtp),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ),
        device_toggle_row(
            config,
            "Game controllers",
            "Notify when USB or Bluetooth gamepads connect",
            d.notify_gamepads,
            SettingsAction::SetDevicesNotifyGamepads(!d.notify_gamepads),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ),
    ];
    let hotplug_section = section_group(
        section_header_row(theme, "Hotplug Notifications", None, s),
        grouped_card(theme, hotplug_rows, s, border_w),
        s,
    );

    let count_label = match d.rules.len() {
        0 => "No rules configured".to_string(),
        1 => "1 rule".to_string(),
        n => format!("{n} rules"),
    };
    let rule_rows = if d.rules.is_empty() {
        vec![card_row(
            vec![text_node(
                "Edit shell { devices { rule { ... } } } in config.kdl",
                theme,
                12.0 * s,
                false,
                theme.muted,
            )],
            s,
        )]
    } else {
        d.rules
            .iter()
            .map(|rule| {
                let mut match_parts = Vec::new();
                if let Some(cat) = rule.category {
                    match_parts.push(cat.as_str().to_string());
                }
                if let Some(vp) = &rule.vid_pid {
                    match_parts.push(format!("vid-pid:{vp}"));
                }
                if let Some(lbl) = &rule.label {
                    match_parts.push(format!("label:{lbl}"));
                }
                if let Some(uuid) = &rule.uuid {
                    match_parts.push(format!("uuid:{uuid}"));
                }
                let matcher =
                    if match_parts.is_empty() { "any".to_string() } else { match_parts.join(" ") };
                let key = format!("{} · {}", rule.on.as_str(), matcher);
                let val = rule.run.join(" ");
                kv_row(theme, &key, &val, None, true, hovered, s, next_hit_id, hits)
            })
            .collect()
    };
    let rules_section = section_group(
        section_header_row(
            theme,
            "Custom Device Rules",
            Some(text_node(count_label, theme, 11.0 * s, false, theme.muted)),
            s,
        ),
        grouped_card(theme, rule_rows, s, border_w),
        s,
    );

    vec![storage_section, hotplug_section, rules_section]
}
