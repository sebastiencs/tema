use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    config::ThemeConfig,
    network::WifiState,
    ui::layout::{fade_rgba, HitId, TextSpec, UiBackground, UiContent, UiNode},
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
    let mut cards = Vec::new();

    if !wifi.available {
        cards.push(setting_card(
            theme,
            vec![setting_header(
                theme,
                "Wi-Fi Unavailable",
                Some("No NetworkManager Wi-Fi adapter was detected on this system."),
                s,
            )],
            s,
            border_w,
        ));
    } else {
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
        cards.push(setting_row_card(
            theme,
            "Wi-Fi",
            Some(&status_subtitle),
            wifi_toggle,
            s,
            border_w,
        ));
    }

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
                text_node("Network Error", theme, 12.0 * s, true, theme.danger),
                text_node(err, theme, 11.5 * s, false, theme.text),
            ]),
        });
    }

    if wifi.available && wifi.enabled {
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
                    controls.push(status_badge(theme, "Connected", s, border_w));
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

                let right_row = controls_row(controls, s);
                let row_border = if ap.active { theme.highlight } else { theme.accent };
                net_children
                    .push(network_item_row(theme, left_col, right_row, row_border, s, border_w));
            }
        }

        cards.push(setting_card(theme, net_children, s, border_w));
    }

    if let Some(details) = &wifi.active_details {
        let mut rows = Vec::new();
        if let Some(ipv4) = details.ipv4.as_deref().filter(|v| !v.is_empty()) {
            rows.push(("IPv4", ipv4.to_string()));
        }
        if let Some(gateway) = details.gateway.as_deref().filter(|v| !v.is_empty()) {
            rows.push(("Gateway", gateway.to_string()));
        }
        if !details.dns.is_empty() {
            rows.push(("DNS", details.dns.join(", ")));
        }
        if let Some(mac) = details.mac.as_deref().filter(|v| !v.is_empty()) {
            rows.push(("MAC Address", mac.to_string()));
        }
        if !rows.is_empty() {
            let mut children = vec![setting_header(theme, "Active Connection Details", None, s)];
            for (label, value) in rows {
                children.push(info_row(theme, label, &value, s, border_w));
            }
            cards.push(setting_card(theme, children, s, border_w));
        }
    }

    if wifi.wired.available {
        let wired_status = if wifi.wired.connected { "Connected" } else { "Disconnected" };
        let mut children = vec![setting_header(theme, "Wired Ethernet", Some(wired_status), s)];
        if let Some(dev) = wifi.wired.device_name.as_deref().filter(|v| !v.is_empty()) {
            children.push(info_row(theme, "Interface", dev, s, border_w));
        }
        if let Some(ipv4) = wifi.wired.ipv4.as_deref().filter(|v| !v.is_empty()) {
            children.push(info_row(theme, "IPv4", ipv4, s, border_w));
        }
        if let Some(mac) = wifi.wired.mac.as_deref().filter(|v| !v.is_empty()) {
            children.push(info_row(theme, "MAC Address", mac, s, border_w));
        }
        cards.push(setting_card(theme, children, s, border_w));
    }

    if !wifi.vpns.is_empty() {
        let mut vpn_children = vec![setting_header(theme, "VPN Connections", None, s)];
        for vpn in &wifi.vpns {
            let subtitle = if vpn.active { "Connected" } else { "Disconnected" };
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
                    text_node(&vpn.name, theme, 13.0 * s, vpn.active, theme.text),
                    text_node(subtitle, theme, 11.0 * s, false, theme.muted),
                ]),
            };

            let mut controls = Vec::new();
            if let (true, Some(active_path)) = (vpn.active, vpn.active_path.as_ref()) {
                controls.push(status_badge(theme, "Connected", s, border_w));
                controls.push(pill_button(
                    theme,
                    "Disconnect",
                    false,
                    Some(SettingsAction::DisconnectVpn(active_path.clone())),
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
                    Some(SettingsAction::ConnectVpn(vpn.connection_path.clone())),
                    hovered,
                    s,
                    border_w,
                    next_hit_id,
                    hits,
                ));
            }

            let right_row = controls_row(controls, s);
            let row_border = if vpn.active { theme.highlight } else { theme.accent };
            vpn_children
                .push(network_item_row(theme, left_col, right_row, row_border, s, border_w));
        }
        cards.push(setting_card(theme, vpn_children, s, border_w));
    }

    cards
}

fn status_badge(theme: &ThemeConfig, label: &str, s: f32, border_w: f32) -> UiNode {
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
            fade_rgba(theme.highlight, 0.18),
            999.0 * s,
            border_w,
            theme.highlight,
        )),
        hit_id: None,
        content: UiContent::Container(vec![text_node(
            label,
            theme,
            11.0 * s,
            true,
            theme.highlight,
        )]),
    }
}

fn controls_row(controls: Vec<UiNode>, s: f32) -> UiNode {
    UiNode {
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
    }
}

fn network_item_row(
    theme: &ThemeConfig,
    left_col: UiNode,
    right_row: UiNode,
    row_border: crate::config::Rgba,
    s: f32,
    border_w: f32,
) -> UiNode {
    UiNode {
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
    }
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
