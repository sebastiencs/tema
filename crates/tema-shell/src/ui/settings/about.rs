use std::collections::HashMap;

use taffy::{
    AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent, Size, Style,
};

use crate::{
    about::SystemAboutInfo,
    config::ThemeConfig,
    ui::layout::{fade_rgba, HitId, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        card_row, ghost_button, grouped_card, growing_column, kv_row, mono_text_node,
        rounded_style, section_group, section_header_row, text_node, uniform_padding,
    },
    HoverTarget, SettingsAction,
};

/// Build the DESKTOP → Users & About settings page nodes.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_about_page(
    theme: &ThemeConfig,
    about: &SystemAboutInfo,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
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

    let user_meta = growing_column(
        vec![
            text_node(&about.display_name, theme, 15.0 * s, true, theme.text),
            mono_text_node(
                format!("@{}", about.username),
                theme,
                12.0 * s,
                false,
                theme.secondary_text,
            ),
        ],
        3.0 * s,
    );

    let user_row = card_row(vec![avatar_badge, user_meta], s);
    let user_section = section_group(
        section_header_row(theme, "Current User", None, s),
        grouped_card(theme, vec![user_row], s, border_w),
        s,
    );

    let rows = [
        ("Hostname", about.hostname.as_str(), true),
        ("Operating System", about.os_name.as_str(), false),
        ("Kernel", about.kernel.as_str(), true),
        ("Processor", about.cpu_model.as_str(), false),
        ("Memory", about.memory_total.as_str(), true),
        ("Tema Shell", about.shell_version.as_str(), true),
    ];

    let system_rows = rows
        .into_iter()
        .map(|(label, value, mono)| {
            kv_row(theme, label, value, None, mono, hovered, s, next_hit_id, hits)
        })
        .collect();
    let copy_all_text = rows
        .iter()
        .filter(|(_, v, _)| !v.trim().is_empty())
        .map(|(k, v, _)| format!("{k}: {v}"))
        .collect::<Vec<_>>()
        .join("\n");
    let copy_all_btn = (!copy_all_text.is_empty()).then(|| {
        ghost_button(
            theme,
            "Copy All",
            false,
            Some(SettingsAction::CopyToClipboard(copy_all_text)),
            hovered,
            s,
            next_hit_id,
            hits,
        )
    });
    let system_section = section_group(
        section_header_row(theme, "About System", copy_all_btn, s),
        grouped_card(theme, system_rows, s, border_w),
        s,
    );

    vec![user_section, system_section]
}

fn monogram_initial(display_name: &str, username: &str) -> String {
    display_name
        .chars()
        .chain(username.chars())
        .find(|c| !c.is_whitespace())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".to_string())
}
