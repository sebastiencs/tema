use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    about::SystemAboutInfo,
    config::ThemeConfig,
    ui::layout::{fade_rgba, TextSpec, UiBackground, UiContent, UiNode},
};

use super::widgets::{rounded_style, setting_card, setting_header, text_node, uniform_padding};

/// Build the DESKTOP → Users & About settings page nodes.
pub(super) fn build_about_page(
    theme: &ThemeConfig,
    about: &SystemAboutInfo,
    s: f32,
    border_w: f32,
) -> Vec<UiNode> {
    let initial = monogram_initial(&about.display_name, &about.username);
    let avatar_badge = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(48.0 * s),
                height: Dimension::length(48.0 * s),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.highlight, 0.22),
            999.0 * s,
            border_w,
            theme.highlight,
        )),
        hit_id: None,
        content: UiContent::Container(vec![text_node(initial, theme, 18.0 * s, true, theme.text)]),
    };

    let user_meta = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            min_size: Size {
                width: LengthPercentageAuto::length(0.0),
                height: LengthPercentageAuto::auto(),
            },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(3.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(&about.display_name, theme, 15.0 * s, true, theme.text),
            text_node(format!("@{}", about.username), theme, 12.0 * s, false, theme.secondary_text),
        ]),
    };

    let user_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(14.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![avatar_badge, user_meta]),
    };

    let user_card = setting_card(
        theme,
        vec![setting_header(theme, "Current User", None, s), user_row],
        s,
        border_w,
    );

    let rows = [
        ("Hostname", about.hostname.as_str()),
        ("Operating System", about.os_name.as_str()),
        ("Kernel", about.kernel.as_str()),
        ("Processor", about.cpu_model.as_str()),
        ("Memory", about.memory_total.as_str()),
        ("Tema Shell", about.shell_version.as_str()),
    ];

    let mut system_children = vec![setting_header(theme, "About System", None, s)];
    for (label, value) in rows {
        system_children.push(info_row(theme, label, value, s, border_w));
    }
    let system_card = setting_card(theme, system_children, s, border_w);

    vec![user_card, system_card]
}

fn monogram_initial(display_name: &str, username: &str) -> String {
    display_name
        .chars()
        .chain(username.chars())
        .find(|c| !c.is_whitespace())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".to_string())
}

fn info_row(theme: &ThemeConfig, label: &str, value: &str, s: f32, border_w: f32) -> UiNode {
    let key_node = UiNode {
        style: Style { flex_shrink: 0.0, ..Default::default() },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Text(TextSpec {
            text: label.to_string(),
            font_family: theme.font.clone(),
            font_size_px: 12.0 * s,
            bold: false,
            color: theme.secondary_text,
        }),
    };
    let val_node = UiNode {
        style: Style {
            flex_shrink: 1.0,
            min_size: Size {
                width: LengthPercentageAuto::length(0.0),
                height: LengthPercentageAuto::auto(),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Text(TextSpec {
            text: value.to_string(),
            font_family: theme.font.clone(),
            font_size_px: 12.5 * s,
            bold: true,
            color: theme.text,
        }),
    };
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            padding: taffy::Rect {
                left: LengthPercentage::length(12.0 * s),
                right: LengthPercentage::length(12.0 * s),
                top: LengthPercentage::length(10.0 * s),
                bottom: LengthPercentage::length(10.0 * s),
            },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::length(16.0 * s),
                height: LengthPercentage::ZERO,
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
        content: UiContent::Container(vec![key_node, val_node]),
    }
}
