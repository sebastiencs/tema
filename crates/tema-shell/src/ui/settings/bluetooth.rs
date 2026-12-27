use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, LengthPercentage,
    Size, Style,
};

use crate::{
    bluetooth::BluetoothState,
    config::ThemeConfig,
    ui::layout::{fade_rgba, HitId, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        card_row, ghost_button, grouped_card, growing_column, icon_badge, icon_leading,
        mono_text_node, pill_button, rounded_style, section_group, section_header_row,
        setting_header, status_pill, text_node, toggle_switch, uniform_padding,
    },
    wifi::spinner_pill,
    HoverTarget, SettingsAction,
};

fn device_icon_glyph(icon: Option<&str>) -> &'static str {
    match icon {
        Some("audio-headphones" | "audio-headset") => "\u{f02cb}",
        Some("audio-card" | "audio-speakers") => "\u{f057e}",
        Some("input-keyboard") => "\u{f030c}",
        Some("input-mouse") => "\u{f037d}",
        Some("input-gaming") => "\u{f0297}",
        _ => "\u{f00af}",
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_bluetooth_page(
    theme: &ThemeConfig,
    bt: &BluetoothState,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    spinner_frame: u8,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    if !bt.available {
        let row = card_row(
            vec![icon_leading(
                icon_badge("\u{f00af}", theme, false, s, border_w),
                growing_column(
                    vec![setting_header(
                        theme,
                        "Bluetooth Unavailable",
                        Some("No BlueZ Bluetooth adapter was detected on this system."),
                        s,
                    )],
                    0.0,
                ),
                s,
            )],
            s,
        );
        return vec![grouped_card(theme, vec![row], s, border_w)];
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
    let master_row = card_row(
        vec![
            icon_leading(
                icon_badge("\u{f00af}", theme, bt.powered, s, border_w),
                growing_column(
                    vec![setting_header(theme, "Bluetooth", Some(&status_subtitle), s)],
                    0.0,
                ),
                s,
            ),
            bt_toggle,
        ],
        s,
    );
    let mut cards = vec![grouped_card(theme, vec![master_row], s, border_w)];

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
        let scan_btn = ghost_button(
            theme,
            scan_label,
            false,
            Some(SettingsAction::ToggleBluetoothScan),
            hovered,
            s,
            next_hit_id,
            hits,
        );
        let header_trailing = if bt.discovering {
            super::wifi::controls_row(
                vec![super::wifi::scanning_indicator(theme, spinner_frame, s, border_w), scan_btn],
                s,
            )
        } else {
            scan_btn
        };
        let mut dev_rows = Vec::new();

        if bt.devices.is_empty() {
            let empty_msg = if bt.discovering {
                "Scanning for nearby Bluetooth devices…"
            } else {
                "No devices found — click Scan to discover"
            };
            dev_rows
                .push(card_row(vec![text_node(empty_msg, theme, 12.0 * s, false, theme.muted)], s));
        } else {
            for dev in &bt.devices {
                let display_name = if dev.name.is_empty() { &dev.address } else { &dev.name };
                let mut left_lines =
                    vec![text_node(display_name, theme, 13.0 * s, dev.connected, theme.text)];
                if !dev.address.is_empty() {
                    left_lines.push(mono_text_node(
                        &dev.address,
                        theme,
                        11.0 * s,
                        false,
                        theme.muted,
                    ));
                }

                let left_col = icon_leading(
                    icon_badge(
                        device_icon_glyph(dev.icon.as_deref()),
                        theme,
                        dev.connected,
                        s,
                        border_w,
                    ),
                    growing_column(left_lines, 3.0 * s),
                    s,
                );

                let busy_op = bt
                    .busy_device
                    .as_ref()
                    .and_then(|(p, op)| (p == &dev.object_path).then_some(*op));
                let any_busy = bt.busy_device.is_some();

                let mut controls = Vec::new();
                if let Some(pct) = dev.battery_pct {
                    controls.push(status_pill(
                        theme,
                        &format!("{pct}%"),
                        theme.secondary_text,
                        fade_rgba(theme.text, 0.06),
                        fade_rgba(theme.text, 0.12),
                        s,
                        border_w,
                    ));
                }
                if let Some(op) = busy_op {
                    controls.push(spinner_pill(theme, op.label(), spinner_frame, s, border_w));
                } else if dev.connected {
                    controls.push(status_pill(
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
                        (!any_busy)
                            .then(|| SettingsAction::DisconnectBluetooth(dev.object_path.clone())),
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
                        (!any_busy)
                            .then(|| SettingsAction::ConnectBluetooth(dev.object_path.clone())),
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
                        (!any_busy).then(|| SettingsAction::PairBluetooth(dev.object_path.clone())),
                        hovered,
                        s,
                        border_w,
                        next_hit_id,
                        hits,
                    ));
                }

                if dev.paired {
                    controls.push(ghost_button(
                        theme,
                        if dev.trusted { "Untrust" } else { "Trust" },
                        false,
                        (!any_busy).then(|| SettingsAction::SetBluetoothTrusted {
                            path: dev.object_path.clone(),
                            trusted: !dev.trusted,
                        }),
                        hovered,
                        s,
                        next_hit_id,
                        hits,
                    ));
                    controls.push(ghost_button(
                        theme,
                        "Remove",
                        true,
                        (!any_busy)
                            .then(|| SettingsAction::RemoveBluetooth(dev.object_path.clone())),
                        hovered,
                        s,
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

                dev_rows.push(card_row(vec![left_col, right_row], s));
            }
        }

        cards.push(section_group(
            section_header_row(theme, "Devices", Some(header_trailing), s),
            grouped_card(theme, dev_rows, s, border_w),
            s,
        ));
    }

    cards
}
