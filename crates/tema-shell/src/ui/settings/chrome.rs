use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    config::{ShellConfig, ThemeConfig},
    ui::layout::{fade_rgba, HitId, TextSpec, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        alloc_hit, icon_node, is_action_hovered, rounded_style, text_node, uniform_padding,
        zero_rgba, UI_FONT_FAMILY,
    },
    HoverTarget, SettingsAction, SettingsPage, SettingsStatus, FIRST_CHROME_HIT_ID,
    FIRST_SIDEBAR_NAV_HIT_ID, HIT_SIDEBAR_NAV_SLOT,
};

#[allow(clippy::too_many_arguments)]
pub(super) fn build_chrome_tree(
    config: &ShellConfig,
    status: &SettingsStatus,
    active_page: SettingsPage,
    hovered: Option<&HoverTarget>,
    sidebar_w: f32,
    header_h: f32,
    w: f32,
    h: f32,
    s: f32,
    border_w: f32,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let theme = &config.theme;
    let mut next_hit_id = FIRST_CHROME_HIT_ID;

    let brand_hit = alloc_hit(&mut next_hit_id, hits, SettingsAction::DragWindow);
    let brand_badge = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(22.0 * s),
                height: Dimension::length(22.0 * s),
            },
            border: uniform_padding(border_w),
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.highlight, 0.22),
            6.0 * s,
            border_w,
            theme.highlight,
        )),
        hit_id: None,
        content: UiContent::Container(vec![icon_node(
            "\u{f0493}",
            theme,
            12.0 * s,
            theme.highlight,
        )]),
    };
    let brand_header = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(header_h),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(16.0 * s),
                right: LengthPercentage::length(16.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            gap: Size {
                width: LengthPercentage::length(9.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: Some(brand_hit),
        content: UiContent::Container(vec![
            brand_badge,
            text_node("Tema Settings", theme, 14.0 * s, true, theme.text),
        ]),
    };

    let nav_slot = UiNode {
        style: Style {
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            min_size: Size {
                width: LengthPercentageAuto::auto(),
                height: LengthPercentageAuto::length(0.0),
            },
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: Some(HIT_SIDEBAR_NAV_SLOT),
        content: UiContent::Container(Vec::new()),
    };

    let sidebar_inner = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            size: Size { width: Dimension::auto(), height: Dimension::percent(1.0) },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![brand_header, nav_slot]),
    };

    let sidebar_border = UiNode {
        style: Style {
            size: Size {
                width: Dimension::length(border_w),
                height: Dimension::percent(1.0),
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(theme.accent, 0.0, 0.0, zero_rgba())),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };

    let sidebar = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(sidebar_w),
                height: Dimension::percent(1.0),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(theme.surface, 0.0, 0.0, zero_rgba())),
        hit_id: None,
        content: UiContent::Container(vec![sidebar_inner, sidebar_border]),
    };

    let title_drag_hit = alloc_hit(&mut next_hit_id, hits, SettingsAction::DragWindow);
    let title_area = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            size: Size { width: Dimension::auto(), height: Dimension::percent(1.0) },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: Some(title_drag_hit),
        content: UiContent::Container(vec![text_node(
            active_page.title(),
            theme,
            15.0 * s,
            true,
            theme.text,
        )]),
    };

    let mut right_items = Vec::new();
    if let Some(msg) = status.message.as_deref().filter(|m| !m.is_empty()) {
        let pill_color = if status.is_error { theme.danger } else { theme.success };
        let status_dot = UiNode {
            style: Style {
                size: Size {
                    width: Dimension::length(6.0 * s),
                    height: Dimension::length(6.0 * s),
                },
                flex_shrink: 0.0,
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                pill_color,
                999.0 * s,
                0.0,
                zero_rgba(),
            )),
            hit_id: None,
            content: UiContent::Container(Vec::new()),
        };
        right_items.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                box_sizing: BoxSizing::BorderBox,
                padding: taffy::Rect {
                    left: LengthPercentage::length(10.0 * s),
                    right: LengthPercentage::length(10.0 * s),
                    top: LengthPercentage::length(4.0 * s),
                    bottom: LengthPercentage::length(4.0 * s),
                },
                border: uniform_padding(border_w),
                gap: Size {
                    width: LengthPercentage::length(6.0 * s),
                    height: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                fade_rgba(pill_color, 0.12),
                999.0 * s,
                border_w,
                fade_rgba(pill_color, 0.45),
            )),
            hit_id: None,
            content: UiContent::Container(vec![
                status_dot,
                text_node(msg, theme, 11.0 * s, true, pill_color),
            ]),
        });
    }

    let close_hovered = is_action_hovered(hovered, &SettingsAction::CloseWindow);
    let close_hit = alloc_hit(&mut next_hit_id, hits, SettingsAction::CloseWindow);
    let (close_fill, close_border, close_text) = if close_hovered {
        (fade_rgba(theme.danger, 0.22), theme.danger, theme.danger)
    } else {
        (fade_rgba(theme.surface, 0.9), theme.accent, theme.secondary_text)
    };
    let close_btn = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(28.0 * s),
                height: Dimension::length(28.0 * s),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            close_fill,
            8.0 * s,
            border_w,
            close_border,
        )),
        hit_id: Some(close_hit),
        content: UiContent::Container(vec![text_node("×", theme, 15.0 * s, true, close_text)]),
    };
    right_items.push(close_btn);

    let header_right = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            gap: Size {
                width: LengthPercentage::length(10.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(right_items),
    };

    let header_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length((header_h - border_w).max(1.0)),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(24.0 * s),
                right: LengthPercentage::length(18.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            gap: Size {
                width: LengthPercentage::length(12.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![title_area, header_right]),
    };

    let header_border = UiNode {
        style: Style {
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(border_w),
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(theme.accent, 0.0, 0.0, zero_rgba())),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };

    let right_header = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(header_h),
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.surface, 0.45),
            0.0,
            0.0,
            zero_rgba(),
        )),
        hit_id: None,
        content: UiContent::Container(vec![header_row, header_border]),
    };

    let right_column = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            min_size: Size {
                width: LengthPercentageAuto::length(0.0),
                height: LengthPercentageAuto::auto(),
            },
            size: Size { width: Dimension::auto(), height: Dimension::percent(1.0) },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![right_header]),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            size: Size { width: Dimension::length(w), height: Dimension::length(h) },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.background,
            0.0,
            0.0,
            zero_rgba(),
        )),
        hit_id: None,
        content: UiContent::Container(vec![sidebar, right_column]),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_sidebar_nav_tree(
    theme: &ThemeConfig,
    active_page: SettingsPage,
    hovered: Option<&HoverTarget>,
    sidebar_w: f32,
    s: f32,
    border_w: f32,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let mut next_hit_id = FIRST_SIDEBAR_NAV_HIT_ID;
    let nav_w = (sidebar_w - border_w).max(1.0);

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::length(nav_w), height: Dimension::auto() },
            padding: taffy::Rect {
                left: LengthPercentage::length(12.0 * s),
                right: LengthPercentage::length(12.0 * s),
                top: LengthPercentage::length(8.0 * s),
                bottom: LengthPercentage::length(8.0 * s),
            },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(2.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            nav_section_label("SYSTEM", theme, 4.0 * s, s),
            nav_pill(
                "\u{f05a9}",
                "Wi-Fi & Network",
                SettingsPage::Wifi,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_pill(
                "\u{f00af}",
                "Bluetooth",
                SettingsPage::Bluetooth,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_pill(
                "\u{f057e}",
                "Sound",
                SettingsPage::Sound,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_pill(
                "\u{f0079}",
                "Power",
                SettingsPage::Power,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_section_label("HARDWARE", theme, 8.0 * s, s),
            nav_pill(
                "\u{f0379}",
                "Displays",
                SettingsPage::Displays,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_pill(
                "\u{f037d}",
                "Mouse & Touchpad",
                SettingsPage::MouseTouchpad,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_pill(
                "\u{f030c}",
                "Keyboard & Shortcuts",
                SettingsPage::Keyboard,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_pill(
                "\u{f042a}",
                "Printers",
                SettingsPage::Printers,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_pill(
                "\u{f287}",
                "Devices",
                SettingsPage::Devices,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_pill(
                "\u{f035b}",
                "Firmware",
                SettingsPage::Firmware,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_section_label("DESKTOP", theme, 8.0 * s, s),
            nav_pill(
                "\u{f009a}",
                "Notifications",
                SettingsPage::Notifications,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_pill(
                "\u{f0483}",
                "Privacy",
                SettingsPage::Privacy,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_pill(
                "\u{f003b}",
                "Default Applications",
                SettingsPage::DefaultApps,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_pill(
                "\u{f0463}",
                "Startup Applications",
                SettingsPage::StartupApps,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_pill(
                "\u{f0954}",
                "Date & Time",
                SettingsPage::DateTime,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_pill(
                "\u{f059f}",
                "Region & Language",
                SettingsPage::Locale,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_pill(
                "\u{f0497}",
                "Sharing",
                SettingsPage::Sharing,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_pill(
                "\u{f0004}",
                "Users & About",
                SettingsPage::UsersAbout,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_section_label("TEMA", theme, 8.0 * s, s),
            nav_pill(
                "\u{f03d8}",
                "Appearance",
                SettingsPage::Appearance,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_pill(
                "\u{f056e}",
                "Bar",
                SettingsPage::Bar,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_pill(
                "\u{f0349}",
                "Launcher",
                SettingsPage::Launcher,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_pill(
                "\u{f05af}",
                "Window Switcher",
                SettingsPage::WindowSwitcher,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
            nav_pill(
                "\u{f0570}",
                "Tiling & Gaps",
                SettingsPage::TilingGaps,
                active_page,
                hovered,
                theme,
                s,
                &mut next_hit_id,
                hits,
            ),
        ]),
    }
}

fn nav_section_label(label: &str, theme: &ThemeConfig, top_margin: f32, s: f32) -> UiNode {
    UiNode {
        style: Style {
            margin: taffy::Rect {
                left: LengthPercentageAuto::length(8.0 * s),
                right: LengthPercentageAuto::ZERO,
                top: LengthPercentageAuto::length(top_margin),
                bottom: LengthPercentageAuto::length(4.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Text(TextSpec {
            text: label.to_string(),
            font_family: UI_FONT_FAMILY.to_string(),
            font_size_px: 10.0 * s,
            bold: true,
            color: theme.muted,
        }),
    }
}

#[allow(clippy::too_many_arguments)]
fn nav_pill(
    icon: &str,
    label: &str,
    page: SettingsPage,
    active_page: SettingsPage,
    hovered: Option<&HoverTarget>,
    theme: &ThemeConfig,
    s: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let action = SettingsAction::SelectPage(page);
    let active = active_page == page;
    let is_hovered = is_action_hovered(hovered, &action);
    let hit_id = alloc_hit(next_hit_id, hits, action);

    let (fill, text_color) = if active {
        (theme.accent, theme.text)
    } else if is_hovered {
        (fade_rgba(theme.accent, 0.45), theme.text)
    } else {
        (zero_rgba(), theme.secondary_text)
    };

    let indicator_color = if active { theme.highlight } else { zero_rgba() };
    let indicator = UiNode {
        style: Style {
            size: Size {
                width: Dimension::length(3.0 * s),
                height: Dimension::length(16.0 * s),
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            indicator_color,
            999.0 * s,
            0.0,
            zero_rgba(),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };

    let icon_color = if active { theme.highlight } else { text_color };
    let icon_slot = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            size: Size {
                width: Dimension::length(18.0 * s),
                height: Dimension::length(18.0 * s),
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![icon_node(icon, theme, 12.5 * s, icon_color)]),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(26.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(8.0 * s),
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 8.0 * s, 0.0, zero_rgba())),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![
            indicator,
            icon_slot,
            text_node(label, theme, 12.0 * s, active, text_color),
        ]),
    }
}
