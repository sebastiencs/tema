use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    config::ThemeConfig,
    network::WifiState,
    ui::layout::{fade_rgba, HitId, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        pill_button, rounded_style, row_with_control, setting_card, setting_header,
        setting_row_card, text_node, toggle_switch, uniform_padding,
    },
    HoverTarget, SettingsAction,
};

#[allow(clippy::too_many_arguments)]
pub(super) fn build_wifi_page(
    theme: &ThemeConfig,
    wifi: &WifiState,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    if !wifi.available {
        return vec![setting_card(
            theme,
            vec![setting_header(
                theme,
                "Wi-Fi Unavailable",
                Some("No NetworkManager Wi-Fi adapter was detected on this system."),
                s,
            )],
            s,
            border_w,
        )];
    }

    let status_subtitle = if !wifi.enabled {
        "Wi-Fi is turned off".to_string()
    } else if let Some(ssid) = &wifi.active_ssid {
        format!("Connected to {ssid}")
    } else {
        "Not connected".to_string()
    };

    let wifi_toggle = toggle_switch(
        theme,
        wifi.enabled,
        SettingsAction::ToggleWifi(!wifi.enabled),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let mut cards =
        vec![setting_row_card(theme, "Wi-Fi", Some(&status_subtitle), wifi_toggle, s, border_w)];

    if let Some(err) = &wifi.last_error {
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
                text_node("Wi-Fi Error", theme, 12.0 * s, true, theme.danger),
                text_node(err, theme, 11.5 * s, false, theme.text),
            ]),
        });
    }

    if wifi.enabled {
        let scan_btn = pill_button(
            theme,
            "Scan",
            false,
            Some(SettingsAction::ScanWifi),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        );
        let mut net_children =
            vec![row_with_control(theme, "Available Networks", None, scan_btn, s)];

        if wifi.access_points.is_empty() {
            net_children.push(text_node(
                "No networks found — click Scan to refresh",
                theme,
                12.0 * s,
                false,
                theme.muted,
            ));
        } else {
            for ap in &wifi.access_points {
                let security_label = if ap.secured { "Secured" } else { "Open" };
                let saved_suffix = if ap.saved { " · Saved" } else { "" };
                let subtitle = format!("{}% · {security_label}{saved_suffix}", ap.strength);

                let left_col = UiNode {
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
                        text_node(&ap.ssid, theme, 13.0 * s, ap.active, theme.text),
                        text_node(subtitle, theme, 11.0 * s, false, theme.muted),
                    ]),
                };

                let mut controls = Vec::new();
                if ap.active {
                    controls.push(UiNode {
                        style: Style {
                            display: Display::Flex,
                            flex_direction: FlexDirection::Row,
                            align_items: AlignItems::CENTER,
                            flex_shrink: 0.0,
                            box_sizing: BoxSizing::BorderBox,
                            padding: taffy::Rect {
                                left: LengthPercentage::length(10.0 * s),
                                right: LengthPercentage::length(10.0 * s),
                                top: LengthPercentage::length(4.0 * s),
                                bottom: LengthPercentage::length(4.0 * s),
                            },
                            border: uniform_padding(border_w),
                            ..Default::default()
                        },
                        background: UiBackground::RoundedRect(rounded_style(
                            fade_rgba(theme.highlight, 0.18),
                            999.0 * s,
                            border_w,
                            theme.highlight,
                        )),
                        hit_id: None,
                        content: UiContent::Container(vec![text_node(
                            "Connected",
                            theme,
                            11.0 * s,
                            true,
                            theme.highlight,
                        )]),
                    });
                    controls.push(pill_button(
                        theme,
                        "Disconnect",
                        false,
                        Some(SettingsAction::DisconnectWifi),
                        hovered,
                        s,
                        border_w,
                        next_hit_id,
                        hits,
                    ));
                } else {
                    controls.push(pill_button(
                        theme,
                        "Connect",
                        false,
                        Some(SettingsAction::ConnectWifi {
                            ssid: ap.ssid.clone(),
                            secured: ap.secured,
                            saved: ap.saved,
                        }),
                        hovered,
                        s,
                        border_w,
                        next_hit_id,
                        hits,
                    ));
                }

                if ap.saved {
                    controls.push(pill_button(
                        theme,
                        "Forget",
                        false,
                        Some(SettingsAction::ForgetWifi(ap.ssid.clone())),
                        hovered,
                        s,
                        border_w,
                        next_hit_id,
                        hits,
                    ));
                }

                let right_row = UiNode {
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

                let row_border = if ap.active { theme.highlight } else { theme.accent };
                net_children.push(UiNode {
                    style: Style {
                        display: Display::Flex,
                        flex_direction: FlexDirection::Row,
                        align_items: AlignItems::CENTER,
                        justify_content: JustifyContent::SPACE_BETWEEN,
                        box_sizing: BoxSizing::BorderBox,
                        size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                        padding: uniform_padding(12.0 * s),
                        border: uniform_padding(border_w),
                        gap: Size {
                            width: LengthPercentage::length(12.0 * s),
                            height: LengthPercentage::ZERO,
                        },
                        ..Default::default()
                    },
                    background: UiBackground::RoundedRect(rounded_style(
                        fade_rgba(theme.background, 0.55),
                        8.0 * s,
                        border_w,
                        row_border,
                    )),
                    hit_id: None,
                    content: UiContent::Container(vec![left_col, right_row]),
                });
            }
        }

        cards.push(setting_card(theme, net_children, s, border_w));
    }

    cards
}
