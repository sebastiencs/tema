use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    bluetooth::BluetoothState,
    config::ThemeConfig,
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
pub(super) fn build_bluetooth_page(
    theme: &ThemeConfig,
    bt: &BluetoothState,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    if !bt.available {
        return vec![setting_card(
            theme,
            vec![setting_header(
                theme,
                "Bluetooth Unavailable",
                Some("No BlueZ Bluetooth adapter was detected on this system."),
                s,
            )],
            s,
            border_w,
        )];
    }

    let connected_count = bt.devices.iter().filter(|d| d.connected).count();
    let status_subtitle = if !bt.powered {
        "Bluetooth is turned off".to_string()
    } else if connected_count == 1 {
        "1 device connected".to_string()
    } else if connected_count > 1 {
        format!("{connected_count} devices connected")
    } else {
        "No devices connected".to_string()
    };

    let bt_toggle = toggle_switch(
        theme,
        bt.powered,
        SettingsAction::ToggleBluetooth(!bt.powered),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let mut cards =
        vec![setting_row_card(theme, "Bluetooth", Some(&status_subtitle), bt_toggle, s, border_w)];

    if let Some(err) = bt.last_error.as_deref().filter(|e| !e.is_empty()) {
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
                text_node("Bluetooth Error", theme, 12.0 * s, true, theme.danger),
                text_node(err, theme, 11.5 * s, false, theme.text),
            ]),
        });
    }

    if bt.powered {
        let scan_label = if bt.discovering { "Stop Scan" } else { "Scan" };
        let scan_btn = pill_button(
            theme,
            scan_label,
            bt.discovering,
            Some(SettingsAction::ToggleBluetoothScan),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        );
        let mut dev_children = vec![row_with_control(theme, "Devices", None, scan_btn, s)];

        if bt.devices.is_empty() {
            dev_children.push(text_node(
                "No devices found — click Scan to discover",
                theme,
                12.0 * s,
                false,
                theme.muted,
            ));
        } else {
            for dev in &bt.devices {
                let mut parts = Vec::new();
                if !dev.address.is_empty() {
                    parts.push(dev.address.clone());
                }
                if let Some(pct) = dev.battery_pct {
                    parts.push(format!("{pct}%"));
                }
                let state_label = if dev.connected {
                    "Connected"
                } else if dev.paired {
                    "Paired"
                } else {
                    "Available"
                };
                parts.push(state_label.to_string());
                if dev.trusted {
                    parts.push("Trusted".to_string());
                }
                let subtitle = parts.join(" · ");

                let display_name = if dev.name.is_empty() { &dev.address } else { &dev.name };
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
                        text_node(display_name, theme, 13.0 * s, dev.connected, theme.text),
                        text_node(subtitle, theme, 11.0 * s, false, theme.muted),
                    ]),
                };

                let mut controls = Vec::new();
                if let Some(pct) = dev.battery_pct {
                    controls.push(status_badge(
                        theme,
                        &format!("{pct}%"),
                        theme.secondary_text,
                        fade_rgba(theme.accent, 0.25),
                        theme.accent,
                        s,
                        border_w,
                    ));
                }
                if dev.connected {
                    controls.push(status_badge(
                        theme,
                        "Connected",
                        theme.highlight,
                        fade_rgba(theme.highlight, 0.18),
                        theme.highlight,
                        s,
                        border_w,
                    ));
                    controls.push(pill_button(
                        theme,
                        "Disconnect",
                        false,
                        Some(SettingsAction::DisconnectBluetooth(dev.object_path.clone())),
                        hovered,
                        s,
                        border_w,
                        next_hit_id,
                        hits,
                    ));
                } else if dev.paired {
                    controls.push(pill_button(
                        theme,
                        "Connect",
                        false,
                        Some(SettingsAction::ConnectBluetooth(dev.object_path.clone())),
                        hovered,
                        s,
                        border_w,
                        next_hit_id,
                        hits,
                    ));
                } else {
                    controls.push(pill_button(
                        theme,
                        "Pair",
                        false,
                        Some(SettingsAction::PairBluetooth(dev.object_path.clone())),
                        hovered,
                        s,
                        border_w,
                        next_hit_id,
                        hits,
                    ));
                }

                if dev.paired {
                    controls.push(pill_button(
                        theme,
                        if dev.trusted { "Untrust" } else { "Trust" },
                        dev.trusted,
                        Some(SettingsAction::SetBluetoothTrusted {
                            path: dev.object_path.clone(),
                            trusted: !dev.trusted,
                        }),
                        hovered,
                        s,
                        border_w,
                        next_hit_id,
                        hits,
                    ));
                    controls.push(pill_button(
                        theme,
                        "Remove",
                        false,
                        Some(SettingsAction::RemoveBluetooth(dev.object_path.clone())),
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

                let row_border = if dev.connected { theme.highlight } else { theme.accent };
                dev_children.push(UiNode {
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

        cards.push(setting_card(theme, dev_children, s, border_w));
    }

    cards
}

fn status_badge(
    theme: &ThemeConfig,
    label: &str,
    text_color: crate::config::Rgba,
    fill: crate::config::Rgba,
    border_color: crate::config::Rgba,
    s: f32,
    border_w: f32,
) -> UiNode {
    UiNode {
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
            fill,
            999.0 * s,
            border_w,
            border_color,
        )),
        hit_id: None,
        content: UiContent::Container(vec![text_node(label, theme, 11.0 * s, true, text_color)]),
    }
}
