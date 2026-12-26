use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, BoxSizing, Dimension, Display, FlexDirection, FlexWrap, LengthPercentage,
    Size, Style,
};

use crate::{
    config::{ShellConfig, ThemeConfig},
    ui::layout::{HitId, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        card_row, grouped_card, growing_column, icon_badge, icon_leading, pill_button,
        section_group, section_header_row, setting_header, text_node, toggle_switch,
    },
    DesktopUiData, HoverTarget, SettingsAction,
};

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
    let notifications_card = if let Some(dnd) = desktop.dnd {
        let toggle = toggle_switch(
            theme,
            dnd,
            SettingsAction::SetDnd(!dnd),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        );
        let row = card_row(
            vec![
                icon_leading(
                    icon_badge("\u{f009a}", theme, dnd, s, border_w),
                    growing_column(
                        vec![setting_header(
                            theme,
                            "Do Not Disturb",
                            Some("Silence notification popups in tema-shell"),
                            s,
                        )],
                        0.0,
                    ),
                    s,
                ),
                toggle,
            ],
            s,
        );
        grouped_card(theme, vec![row], s, border_w)
    } else {
        let row = card_row(
            vec![icon_leading(
                icon_badge("\u{f009a}", theme, false, s, border_w),
                growing_column(
                    vec![setting_header(
                        theme,
                        "Notifications",
                        Some("tema-shell is not running — Do Not Disturb is unavailable."),
                        s,
                    )],
                    0.0,
                ),
                s,
            )],
            s,
        );
        grouped_card(theme, vec![row], s, border_w)
    };

    vec![notifications_card]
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
