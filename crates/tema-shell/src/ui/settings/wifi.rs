use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, FlexWrap,
    JustifyContent, LengthPercentage, Size, Style,
};

use crate::{
    config::ThemeConfig,
    network::{
        VpnBusyOp, VpnConnectionState, WifiConnectionStage, WifiState, WiredDeviceState,
        NM_DEVICE_STATE_UNAVAILABLE, NM_DEVICE_STATE_UNMANAGED,
    },
    ui::layout::{fade_rgba, HitId, UiBackground, UiContent, UiNode},
    vpn::{
        MullvadConnectionState, MullvadCountry, MullvadQuantumMode, TailscaleBackendState,
        VpnServicesState, WarpConnectionState, WarpMode,
    },
};

use super::{
    widgets::{
        card_row, copyable_text_button, ghost_button, grouped_card, growing_column,
        hairline_divider, icon_badge, icon_leading, kv_row, mono_text_node, pill_button,
        rounded_style, row_with_control, section_group, section_header_row, segmented_pills,
        setting_header, status_pill, text_node, toggle_switch, toggle_switch_opt, uniform_padding,
    },
    HoverTarget, SettingsAction, HIT_WIFI_LIST_SLOT,
};

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub(super) fn spinner_pill(
    theme: &ThemeConfig,
    label: &str,
    spinner_frame: u8,
    s: f32,
    border_w: f32,
) -> UiNode {
    let glyph = SPINNER_FRAMES[(spinner_frame as usize) % SPINNER_FRAMES.len()];
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            padding: taffy::Rect {
                left: LengthPercentage::length(9.0 * s),
                right: LengthPercentage::length(9.0 * s),
                top: LengthPercentage::length(3.0 * s),
                bottom: LengthPercentage::length(3.0 * s),
            },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.highlight, 0.14),
            999.0 * s,
            border_w,
            fade_rgba(theme.highlight, 0.35),
        )),
        hit_id: None,
        content: UiContent::Container(vec![
            mono_text_node(glyph, theme, 11.5 * s, true, theme.highlight),
            text_node(label, theme, 11.0 * s, true, theme.highlight),
        ]),
    }
}

pub(super) fn scanning_indicator(
    theme: &ThemeConfig,
    spinner_frame: u8,
    s: f32,
    border_w: f32,
) -> UiNode {
    spinner_pill(theme, "Scanning…", spinner_frame, s, border_w)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_wifi_ap_rows(
    theme: &ThemeConfig,
    wifi: &WifiState,
    hovered: Option<&HoverTarget>,
    spinner_frame: u8,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    let mut net_rows = Vec::new();
    for ap in &wifi.access_points {
        let saved_suffix = if ap.saved { " · Saved" } else { "" };
        let subtitle = format!("{}% · {}{saved_suffix}", ap.strength, ap.security.label());

        let left_col = icon_leading(
            icon_badge("\u{f05a9}", theme, ap.active, s, border_w),
            growing_column(
                vec![
                    text_node(&ap.ssid, theme, 13.0 * s, ap.active, theme.text),
                    text_node(subtitle, theme, 11.0 * s, false, theme.muted),
                ],
                3.0 * s,
            ),
            s,
        );

        let mut controls = Vec::new();
        let is_connecting_this = wifi.connecting_ssid.as_deref() == Some(ap.ssid.as_str());
        if is_connecting_this {
            let stage = wifi
                .connecting_stage
                .unwrap_or(WifiConnectionStage::Connecting);
            controls.push(spinner_pill(theme, stage.label(), spinner_frame, s, border_w));
            controls.push(pill_button(
                theme,
                "Cancel",
                false,
                Some(SettingsAction::CancelWifiConnect),
                hovered,
                s,
                border_w,
                next_hit_id,
                hits,
            ));
        } else if ap.active {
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

        if ap.saved && !is_connecting_this {
            controls.push(ghost_button(
                theme,
                "Forget",
                true,
                Some(SettingsAction::ForgetWifi(ap.ssid.clone())),
                hovered,
                s,
                next_hit_id,
                hits,
            ));
        }

        net_rows.push(card_row(vec![left_col, controls_row(controls, s)], s));
    }
    net_rows
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_wifi_ap_list_node(
    theme: &ThemeConfig,
    wifi: &WifiState,
    hovered: Option<&HoverTarget>,
    spinner_frame: u8,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let rows =
        build_wifi_ap_rows(theme, wifi, hovered, spinner_frame, s, border_w, next_hit_id, hits);
    let mut children = Vec::with_capacity(rows.len().saturating_mul(2));
    for (idx, row) in rows.into_iter().enumerate() {
        if idx > 0 {
            children.push(hairline_divider(theme, s));
        }
        children.push(row);
    }
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(children),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_wifi_page(
    theme: &ThemeConfig,
    wifi: &WifiState,
    vpn: &VpnServicesState,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    wifi_list_height_px: Option<f32>,
    spinner_frame: u8,
    confirm_remove_vpn: Option<&str>,
    tailscale_peers_expanded: bool,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    let mut cards = Vec::new();

    if !wifi.available {
        let row = card_row(
            vec![icon_leading(
                icon_badge("\u{f05a9}", theme, false, s, border_w),
                growing_column(
                    vec![setting_header(
                        theme,
                        "Wi-Fi Unavailable",
                        Some("No NetworkManager Wi-Fi adapter was detected on this system."),
                        s,
                    )],
                    0.0,
                ),
                s,
            )],
            s,
        );
        cards.push(grouped_card(theme, vec![row], s, border_w));
    } else {
        let status_subtitle = if wifi.hardware_blocked {
            "Wi-Fi disabled by hardware switch (rfkill)".to_string()
        } else if !wifi.enabled {
            "Wi-Fi is turned off".to_string()
        } else if wifi.device_state == NM_DEVICE_STATE_UNMANAGED {
            "Adapter unmanaged by NetworkManager".to_string()
        } else if wifi.device_state == NM_DEVICE_STATE_UNAVAILABLE {
            "Wi-Fi adapter unavailable".to_string()
        } else if wifi.connecting_stage == Some(WifiConnectionStage::Disconnecting) {
            "Disconnecting…".to_string()
        } else if let Some(ssid) = &wifi.connecting_ssid {
            let stage = wifi
                .connecting_stage
                .unwrap_or(WifiConnectionStage::Connecting);
            format!("{ssid} — {}", stage.label())
        } else if let Some(ssid) = &wifi.active_ssid {
            format!("Connected to {ssid}")
        } else {
            "Not connected".to_string()
        };

        let right_control = if wifi.hardware_blocked {
            status_pill(
                theme,
                "HW Off",
                theme.muted,
                fade_rgba(theme.muted, 0.14),
                theme.muted,
                s,
                border_w,
            )
        } else {
            toggle_switch(
                theme,
                wifi.enabled,
                SettingsAction::ToggleWifi(!wifi.enabled),
                hovered,
                s,
                border_w,
                next_hit_id,
                hits,
            )
        };
        let row = card_row(
            vec![
                icon_leading(
                    icon_badge(
                        "\u{f05a9}",
                        theme,
                        wifi.enabled && !wifi.hardware_blocked,
                        s,
                        border_w,
                    ),
                    growing_column(
                        vec![setting_header(theme, "Wi-Fi", Some(&status_subtitle), s)],
                        0.0,
                    ),
                    s,
                ),
                right_control,
            ],
            s,
        );
        cards.push(grouped_card(theme, vec![row], s, border_w));
    }

    if let Some(err) = &wifi.last_error {
        let error_header = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                justify_content: JustifyContent::SPACE_BETWEEN,
                align_items: AlignItems::CENTER,
                size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![
                text_node("Network Error", theme, 12.0 * s, true, theme.danger),
                ghost_button(
                    theme,
                    "Dismiss",
                    false,
                    Some(SettingsAction::DismissWifiError),
                    hovered,
                    s,
                    next_hit_id,
                    hits,
                ),
            ]),
        };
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
                error_header,
                text_node(err, theme, 11.5 * s, false, theme.text),
            ]),
        });
    }

    if wifi.available && wifi.enabled && !wifi.hardware_blocked {
        let header_trailing = if wifi.scanning {
            scanning_indicator(theme, spinner_frame, s, border_w)
        } else {
            ghost_button(
                theme,
                "Scan",
                false,
                Some(SettingsAction::ScanWifi),
                hovered,
                s,
                next_hit_id,
                hits,
            )
        };
        let mut net_rows = Vec::new();

        if wifi.access_points.is_empty() {
            let empty_msg = if wifi.scanning {
                "Scanning for nearby Wi-Fi networks…"
            } else {
                "No networks found — click Scan to refresh"
            };
            net_rows
                .push(card_row(vec![text_node(empty_msg, theme, 12.0 * s, false, theme.muted)], s));
        } else if let Some(slot_h) = wifi_list_height_px {
            net_rows.push(UiNode {
                style: Style {
                    size: Size {
                        width: Dimension::percent(1.0),
                        height: Dimension::length(slot_h),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: Some(HIT_WIFI_LIST_SLOT),
                content: UiContent::Container(Vec::new()),
            });
        } else {
            net_rows = build_wifi_ap_rows(
                theme,
                wifi,
                hovered,
                spinner_frame,
                s,
                border_w,
                next_hit_id,
                hits,
            );
        }

        cards.push(section_group(
            section_header_row(theme, "Available Networks", Some(header_trailing), s),
            grouped_card(theme, net_rows, s, border_w),
            s,
        ));
    }

    if let Some(details) = &wifi.active_details {
        let mut rows: Vec<(&str, String, Option<String>)> = Vec::new();
        if let Some(ipv4) = details.ipv4.as_deref().filter(|v| !v.is_empty()) {
            let bare_ip = ipv4.split('/').next().unwrap_or(ipv4).to_string();
            rows.push(("IPv4", ipv4.to_string(), Some(bare_ip)));
        }
        if let Some(gateway) = details.gateway.as_deref().filter(|v| !v.is_empty()) {
            rows.push(("Gateway", gateway.to_string(), None));
        }
        if !details.dns.is_empty() {
            rows.push(("DNS", details.dns.join(", "), None));
        }
        if let Some(mac) = details.mac.as_deref().filter(|v| !v.is_empty()) {
            rows.push(("MAC Address", mac.to_string(), None));
        }
        if !rows.is_empty() {
            let kv_rows = rows
                .into_iter()
                .map(|(label, value, copy_val)| {
                    kv_row(
                        theme,
                        label,
                        &value,
                        copy_val.as_deref(),
                        true,
                        hovered,
                        s,
                        next_hit_id,
                        hits,
                    )
                })
                .collect();
            cards.push(section_group(
                section_header_row(theme, "Active Connection Details", None, s),
                grouped_card(theme, kv_rows, s, border_w),
                s,
            ));
        }
    }

    if wifi.wired.available {
        let wired_state =
            if wifi.wired.connected { WiredDeviceState::Connected } else { wifi.wired.state };
        let wired_connected = wired_state == WiredDeviceState::Connected;
        let wired_status = wired_state.label();
        let (status_color, status_fill, status_border) = match wired_state {
            WiredDeviceState::Connected => {
                (theme.highlight, fade_rgba(theme.highlight, 0.18), theme.highlight)
            }
            WiredDeviceState::Connecting | WiredDeviceState::Deactivating => (
                theme.highlight,
                fade_rgba(theme.highlight, 0.14),
                fade_rgba(theme.highlight, 0.35),
            ),
            WiredDeviceState::Failed => {
                (theme.danger, fade_rgba(theme.danger, 0.14), fade_rgba(theme.danger, 0.35))
            }
            WiredDeviceState::Unavailable
            | WiredDeviceState::Disconnected
            | WiredDeviceState::Unmanaged => {
                (theme.secondary_text, fade_rgba(theme.text, 0.05), fade_rgba(theme.text, 0.12))
            }
        };
        let mut wired_rows = vec![card_row(
            vec![
                icon_leading(
                    icon_badge("\u{f0200}", theme, wired_connected, s, border_w),
                    growing_column(
                        vec![text_node("Ethernet", theme, 13.0 * s, wired_connected, theme.text)],
                        0.0,
                    ),
                    s,
                ),
                status_pill(
                    theme,
                    wired_status,
                    status_color,
                    status_fill,
                    status_border,
                    s,
                    border_w,
                ),
            ],
            s,
        )];
        if let Some(dev) = wifi.wired.device_name.as_deref().filter(|v| !v.is_empty()) {
            wired_rows.push(kv_row(
                theme,
                "Interface",
                dev,
                None,
                true,
                hovered,
                s,
                next_hit_id,
                hits,
            ));
        }
        if let Some(ipv4) = wifi.wired.ipv4.as_deref().filter(|v| !v.is_empty()) {
            let bare_ip = ipv4.split('/').next().unwrap_or(ipv4);
            wired_rows.push(kv_row(
                theme,
                "IPv4",
                ipv4,
                Some(bare_ip),
                true,
                hovered,
                s,
                next_hit_id,
                hits,
            ));
        }
        if let Some(mac) = wifi.wired.mac.as_deref().filter(|v| !v.is_empty()) {
            wired_rows.push(kv_row(
                theme,
                "MAC Address",
                mac,
                None,
                true,
                hovered,
                s,
                next_hit_id,
                hits,
            ));
        }
        cards.push(section_group(
            section_header_row(theme, "Wired Ethernet", None, s),
            grouped_card(theme, wired_rows, s, border_w),
            s,
        ));
    }

    if wifi.nm_available || !wifi.vpns.is_empty() {
        let mut vpn_rows = Vec::new();
        if wifi.vpns.is_empty() {
            vpn_rows.push(card_row(
                vec![text_node(
                    "No VPN profiles configured. Click \"+ Import\" to add a WireGuard (.conf) or OpenVPN (.ovpn) file.",
                    theme,
                    12.0 * s,
                    false,
                    theme.muted,
                )],
                s,
            ));
        } else {
            for vpn in &wifi.vpns {
                let vpn_type = if vpn.vpn_type.is_empty() { "VPN" } else { vpn.vpn_type.as_str() };
                let subtitle = if vpn.active {
                    match vpn.ipv4.as_deref().filter(|ip| !ip.is_empty()) {
                        Some(ip) => format!("{vpn_type} · Connected ({ip})"),
                        None => format!("{vpn_type} · Connected"),
                    }
                } else {
                    format!("{vpn_type} · {}", vpn.state.label())
                };
                let left_col = icon_leading(
                    icon_badge("\u{f132}", theme, vpn.active, s, border_w),
                    growing_column(
                        vec![
                            text_node(&vpn.name, theme, 13.0 * s, vpn.active, theme.text),
                            text_node(subtitle, theme, 11.0 * s, false, theme.muted),
                        ],
                        3.0 * s,
                    ),
                    s,
                );

                let mut controls = Vec::new();
                let vpn_busy_op = wifi.busy_vpn.as_ref().and_then(|(key, op)| {
                    (key == &vpn.connection_path
                        || vpn.active_path.as_deref() == Some(key.as_str()))
                    .then_some(*op)
                });
                let is_connecting =
                    vpn.state.is_connecting() || matches!(vpn_busy_op, Some(VpnBusyOp::Connecting));
                let is_disconnecting = vpn.state == VpnConnectionState::Deactivating
                    || matches!(vpn_busy_op, Some(VpnBusyOp::Disconnecting));

                if is_connecting {
                    let stage_label =
                        if vpn.state.is_connecting() { vpn.state.label() } else { "Connecting…" };
                    controls.push(spinner_pill(theme, stage_label, spinner_frame, s, border_w));
                    controls.push(ghost_button(
                        theme,
                        "Cancel",
                        false,
                        Some(SettingsAction::CancelVpnConnect(vpn.connection_path.clone())),
                        hovered,
                        s,
                        next_hit_id,
                        hits,
                    ));
                } else if is_disconnecting {
                    controls.push(spinner_pill(
                        theme,
                        "Disconnecting…",
                        spinner_frame,
                        s,
                        border_w,
                    ));
                } else if let (true, Some(active_path)) = (vpn.active, vpn.active_path.as_ref()) {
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
                        wifi.busy_vpn
                            .is_none()
                            .then(|| SettingsAction::DisconnectVpn(active_path.clone())),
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
                        wifi.busy_vpn
                            .is_none()
                            .then(|| SettingsAction::ConnectVpn(vpn.connection_path.clone())),
                        hovered,
                        s,
                        border_w,
                        next_hit_id,
                        hits,
                    ));
                }

                let auto_action =
                    (!vpn.uuid.is_empty()).then(|| SettingsAction::SetVpnAutoconnect {
                        uuid: vpn.uuid.clone(),
                        autoconnect: !vpn.autoconnect,
                    });
                controls.push(pill_button(
                    theme,
                    "Auto",
                    vpn.autoconnect,
                    auto_action,
                    hovered,
                    s,
                    border_w,
                    next_hit_id,
                    hits,
                ));

                if confirm_remove_vpn == Some(vpn.connection_path.as_str()) {
                    controls.push(ghost_button(
                        theme,
                        "Confirm",
                        true,
                        Some(SettingsAction::ConfirmRemoveVpn(vpn.connection_path.clone())),
                        hovered,
                        s,
                        next_hit_id,
                        hits,
                    ));
                    controls.push(ghost_button(
                        theme,
                        "Cancel",
                        false,
                        Some(SettingsAction::CancelRemoveVpn),
                        hovered,
                        s,
                        next_hit_id,
                        hits,
                    ));
                } else {
                    controls.push(ghost_button(
                        theme,
                        "Remove",
                        true,
                        Some(SettingsAction::RequestRemoveVpn(vpn.connection_path.clone())),
                        hovered,
                        s,
                        next_hit_id,
                        hits,
                    ));
                }

                vpn_rows.push(card_row(vec![left_col, controls_row(controls, s)], s));
            }
        }
        if let Some(err) = wifi.vpn_last_error.as_deref().filter(|v| !v.is_empty()) {
            vpn_rows.push(vpn_error_row(
                theme,
                err,
                SettingsAction::ClearVpnError,
                hovered,
                s,
                next_hit_id,
                hits,
            ));
        }
        let import_btn = ghost_button(
            theme,
            "+ Import",
            false,
            Some(SettingsAction::OpenImportVpnModal),
            hovered,
            s,
            next_hit_id,
            hits,
        );
        cards.push(section_group(
            section_header_row(theme, "VPN Connections", Some(import_btn), s),
            grouped_card(theme, vpn_rows, s, border_w),
            s,
        ));
    }

    if vpn.tailscale.available {
        let ts = &vpn.tailscale;
        let is_running = ts.backend_state == TailscaleBackendState::Running
            || (ts.backend_state == TailscaleBackendState::Starting && ts.want_running);
        let subtitle = match (
            ts.tailnet_name.as_deref().filter(|v| !v.is_empty()),
            ts.account_name.as_deref().filter(|v| !v.is_empty()),
        ) {
            (Some(tailnet), Some(account)) => format!("{tailnet} · {account}"),
            (Some(tailnet), None) => tailnet.to_string(),
            (None, Some(account)) => account.to_string(),
            (None, None) => ts.backend_state.label().to_string(),
        };
        let (pill_fg, pill_fill, pill_border) = match ts.backend_state {
            TailscaleBackendState::Running => {
                (theme.highlight, fade_rgba(theme.highlight, 0.18), theme.highlight)
            }
            TailscaleBackendState::Starting
            | TailscaleBackendState::NeedsLogin
            | TailscaleBackendState::NeedsMachineAuth => (
                theme.highlight,
                fade_rgba(theme.highlight, 0.14),
                fade_rgba(theme.highlight, 0.35),
            ),
            TailscaleBackendState::Stopped
            | TailscaleBackendState::NoState
            | TailscaleBackendState::Unknown => {
                (theme.secondary_text, fade_rgba(theme.text, 0.05), fade_rgba(theme.text, 0.12))
            }
        };

        let left_col = icon_leading(
            icon_badge("\u{f0484}", theme, is_running, s, border_w),
            growing_column(
                vec![
                    text_node("Tailscale", theme, 13.0 * s, is_running, theme.text),
                    text_node(subtitle, theme, 11.0 * s, false, theme.muted),
                ],
                3.0 * s,
            ),
            s,
        );
        let status_badge = if let Some(op) = ts.busy_op {
            spinner_pill(theme, op.label(), spinner_frame, s, border_w)
        } else {
            status_pill(
                theme,
                ts.backend_state.label(),
                pill_fg,
                pill_fill,
                pill_border,
                s,
                border_w,
            )
        };
        let ts_locked = ts.busy_op.is_some() || ts.operator_required;
        let toggle = toggle_switch_opt(
            theme,
            is_running,
            (!ts_locked).then_some(SettingsAction::TailscaleSetRunning(!is_running)),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        );
        let mut ts_rows =
            vec![card_row(vec![left_col, controls_row(vec![status_badge, toggle], s)], s)];

        if ts.operator_required {
            ts_rows.push(card_row(
                vec![
                    text_node("Operator permission required", theme, 12.0 * s, true, theme.danger),
                    mono_text_node(
                        "Run: sudo tailscale set --operator=$USER",
                        theme,
                        11.5 * s,
                        false,
                        theme.muted,
                    ),
                ],
                s,
            ));
        }

        if ts.backend_state == TailscaleBackendState::NeedsLogin {
            let sign_in_action = match ts.auth_url.as_deref().filter(|u| !u.is_empty()) {
                Some(url) => Some(SettingsAction::OpenTailscaleAuthUrl(url.to_string())),
                None => (!ts_locked).then_some(SettingsAction::TailscaleLogin),
            };
            let sign_in_btn = pill_button(
                theme,
                "Sign In",
                true,
                sign_in_action,
                hovered,
                s,
                border_w,
                next_hit_id,
                hits,
            );
            ts_rows.push(card_row(
                vec![
                    growing_column(
                        vec![
                            text_node("Authentication required", theme, 12.5 * s, true, theme.text),
                            text_node(
                                "Sign in with your Tailscale account in a browser",
                                theme,
                                11.0 * s,
                                false,
                                theme.muted,
                            ),
                        ],
                        2.0 * s,
                    ),
                    sign_in_btn,
                ],
                s,
            ));
        }

        if ts.backend_state == TailscaleBackendState::NeedsMachineAuth {
            ts_rows.push(card_row(
                vec![growing_column(
                    vec![
                        text_node("Machine approval required", theme, 12.5 * s, true, theme.text),
                        text_node(
                            "Approve this device in your Tailscale admin console",
                            theme,
                            11.0 * s,
                            false,
                            theme.muted,
                        ),
                    ],
                    2.0 * s,
                )],
                s,
            ));
        }

        if let Some(ipv4) = ts.self_ipv4.as_deref().filter(|v| !v.is_empty()) {
            ts_rows.push(kv_row(
                theme,
                "Tailscale IPv4",
                ipv4,
                None,
                true,
                hovered,
                s,
                next_hit_id,
                hits,
            ));
        }
        if let Some(ipv6) = ts.self_ipv6.as_deref().filter(|v| !v.is_empty()) {
            ts_rows.push(kv_row(
                theme,
                "Tailscale IPv6",
                ipv6,
                None,
                true,
                hovered,
                s,
                next_hit_id,
                hits,
            ));
        }
        if let Some(dns) = ts.dns_name.as_deref().filter(|v| !v.is_empty()) {
            ts_rows.push(kv_row(theme, "MagicDNS", dns, None, true, hovered, s, next_hit_id, hits));
        }
        if let Some(err) = ts
            .last_error
            .as_deref()
            .filter(|v| !v.is_empty())
            .filter(|err| {
                !(ts.operator_required && err.contains("sudo tailscale set --operator=$USER"))
            })
        {
            ts_rows.push(vpn_error_row(
                theme,
                err,
                SettingsAction::ClearTailscaleError,
                hovered,
                s,
                next_hit_id,
                hits,
            ));
        }

        if !ts.exit_nodes.is_empty() || ts.exit_node_id.is_some() {
            let mut exit_pills = Vec::with_capacity(ts.exit_nodes.len() + 1);
            exit_pills.push(pill_button(
                theme,
                "None",
                ts.exit_node_id.is_none(),
                (!ts_locked).then_some(SettingsAction::TailscaleSetExitNode(None)),
                hovered,
                s,
                border_w,
                next_hit_id,
                hits,
            ));
            for node in &ts.exit_nodes {
                let base_name = if node.host_name.is_empty() {
                    node.id.as_str()
                } else {
                    node.host_name.as_str()
                };
                let label = match node.location.as_deref().filter(|l| !l.is_empty()) {
                    Some(loc) => format!("{base_name} ({loc})"),
                    None => base_name.to_string(),
                };
                let active = ts.exit_node_id.as_deref() == Some(node.id.as_str());
                exit_pills.push(pill_button(
                    theme,
                    &label,
                    active,
                    (!ts_locked)
                        .then_some(SettingsAction::TailscaleSetExitNode(Some(node.id.clone()))),
                    hovered,
                    s,
                    border_w,
                    next_hit_id,
                    hits,
                ));
            }
            ts_rows.push(wrapped_pills_row(theme, "Exit Node", exit_pills, s));
        }

        if ts.exit_node_id.is_some() {
            ts_rows.push(ts_toggle_row(
                theme,
                "Allow LAN Access",
                Some("Access local network devices while using an exit node"),
                ts.exit_node_allow_lan,
                (!ts_locked).then_some(SettingsAction::TailscaleSetExitNodeAllowLan(
                    !ts.exit_node_allow_lan,
                )),
                hovered,
                s,
                border_w,
                next_hit_id,
                hits,
            ));
        }

        for (title, subtitle, enabled, action) in [
            (
                "Accept DNS (MagicDNS)",
                "Use Tailscale MagicDNS resolvers",
                ts.corp_dns,
                SettingsAction::TailscaleSetCorpDns(!ts.corp_dns),
            ),
            (
                "Accept Subnet Routes",
                "Accept subnet routes advertised by other nodes",
                ts.route_all,
                SettingsAction::TailscaleSetRouteAll(!ts.route_all),
            ),
            (
                "Shields Up",
                "Block incoming connections from the tailnet",
                ts.shields_up,
                SettingsAction::TailscaleSetShieldsUp(!ts.shields_up),
            ),
        ] {
            ts_rows.push(ts_toggle_row(
                theme,
                title,
                Some(subtitle),
                enabled,
                (!ts_locked).then_some(action),
                hovered,
                s,
                border_w,
                next_hit_id,
                hits,
            ));
        }

        if ts.profiles.len() > 1 {
            let account_pills = ts
                .profiles
                .iter()
                .map(|p| {
                    let label = if !p.name.is_empty() {
                        p.name.as_str()
                    } else if !p.login_name.is_empty() {
                        p.login_name.as_str()
                    } else {
                        p.id.as_str()
                    };
                    let active = ts.current_profile_id.as_deref() == Some(p.id.as_str());
                    pill_button(
                        theme,
                        label,
                        active,
                        (!ts_locked)
                            .then_some(SettingsAction::TailscaleSwitchProfile(p.id.clone())),
                        hovered,
                        s,
                        border_w,
                        next_hit_id,
                        hits,
                    )
                })
                .collect();
            ts_rows.push(wrapped_pills_row(theme, "Account", account_pills, s));
        }

        if !ts.peers.is_empty() {
            let peer_count = ts.peers.len();
            let toggle_label = if tailscale_peers_expanded {
                format!("Hide Peers ({peer_count})")
            } else {
                format!("Show Peers ({peer_count})")
            };
            let peers_btn = ghost_button(
                theme,
                &toggle_label,
                false,
                Some(SettingsAction::ToggleTailscalePeers),
                hovered,
                s,
                next_hit_id,
                hits,
            );
            ts_rows.push(card_row(vec![row_with_control(theme, "Peers", None, peers_btn, s)], s));

            if tailscale_peers_expanded {
                for peer in &ts.peers {
                    let peer_name = if !peer.host_name.is_empty() {
                        peer.host_name.as_str()
                    } else if !peer.dns_name.is_empty() {
                        peer.dns_name.as_str()
                    } else {
                        peer.id.as_str()
                    };
                    let peer_status = if peer.online { "Online" } else { "Offline" };
                    let short_name = peer_name
                        .split('.')
                        .next()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(peer_name);
                    let name_btn = copyable_text_button(
                        theme,
                        peer_name,
                        short_name.to_string(),
                        false,
                        peer.online,
                        12.5 * s,
                        hovered,
                        s,
                        next_hit_id,
                        hits,
                    );
                    let left_col = growing_column(
                        vec![name_btn, text_node(peer_status, theme, 11.0 * s, false, theme.muted)],
                        2.0 * s,
                    );
                    let mut row_children = vec![left_col];
                    if let Some(ip) = peer.ipv4.as_deref().filter(|v| !v.is_empty()) {
                        row_children.push(pill_button(
                            theme,
                            ip,
                            false,
                            Some(SettingsAction::CopyToClipboard(ip.to_string())),
                            hovered,
                            s,
                            border_w,
                            next_hit_id,
                            hits,
                        ));
                    }
                    ts_rows.push(card_row(row_children, s));
                }
            }
        }

        cards.push(section_group(
            section_header_row(theme, "Tailscale", None, s),
            grouped_card(theme, ts_rows, s, border_w),
            s,
        ));
    }

    if vpn.mullvad.installed {
        let mv = &vpn.mullvad;
        let mv_busy = mv.busy_op.is_some();
        let is_active = matches!(
            mv.state,
            MullvadConnectionState::Connected | MullvadConnectionState::Connecting
        );
        let subtitle = if mv.state == MullvadConnectionState::Blocked {
            mv.blocked_reason
                .as_deref()
                .filter(|v| !v.is_empty())
                .or_else(|| mv.relay_location.as_deref().filter(|v| !v.is_empty()))
                .unwrap_or_else(|| mv.state.label())
        } else {
            mv.relay_location
                .as_deref()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| mv.state.label())
        };
        let (pill_fg, pill_fill, pill_border) = match mv.state {
            MullvadConnectionState::Connected => {
                (theme.highlight, fade_rgba(theme.highlight, 0.18), theme.highlight)
            }
            MullvadConnectionState::Connecting | MullvadConnectionState::Disconnecting => (
                theme.highlight,
                fade_rgba(theme.highlight, 0.14),
                fade_rgba(theme.highlight, 0.35),
            ),
            MullvadConnectionState::Blocked => {
                (theme.danger, fade_rgba(theme.danger, 0.14), fade_rgba(theme.danger, 0.35))
            }
            MullvadConnectionState::Disconnected => {
                (theme.secondary_text, fade_rgba(theme.text, 0.05), fade_rgba(theme.text, 0.12))
            }
        };

        let left_col = icon_leading(
            icon_badge("\u{f132}", theme, is_active, s, border_w),
            growing_column(
                vec![
                    text_node("Mullvad VPN", theme, 13.0 * s, is_active, theme.text),
                    text_node(subtitle, theme, 11.0 * s, false, theme.muted),
                ],
                3.0 * s,
            ),
            s,
        );
        let status_badge = if let Some(op) = mv.busy_op {
            spinner_pill(theme, op.label(), spinner_frame, s, border_w)
        } else if matches!(
            mv.state,
            MullvadConnectionState::Connecting | MullvadConnectionState::Disconnecting
        ) {
            spinner_pill(theme, mv.state.label(), spinner_frame, s, border_w)
        } else {
            status_pill(theme, mv.state.label(), pill_fg, pill_fill, pill_border, s, border_w)
        };
        let toggle_action = if is_active {
            SettingsAction::MullvadDisconnect
        } else {
            SettingsAction::MullvadConnect
        };
        let toggle = toggle_switch_opt(
            theme,
            is_active,
            (!mv_busy).then_some(toggle_action),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        );
        let mut mv_rows =
            vec![card_row(vec![left_col, controls_row(vec![status_badge, toggle], s)], s)];

        if !mv.countries.is_empty() {
            let visible_countries =
                visible_mullvad_countries(&mv.countries, mv.selected_country.as_deref());
            let pills: Vec<UiNode> = visible_countries
                .into_iter()
                .map(|country| {
                    let active = mv
                        .selected_country
                        .as_deref()
                        .is_some_and(|code| code.eq_ignore_ascii_case(&country.code));
                    pill_button(
                        theme,
                        &country.name,
                        active,
                        (!mv_busy)
                            .then_some(SettingsAction::MullvadSetCountry(country.code.clone())),
                        hovered,
                        s,
                        border_w,
                        next_hit_id,
                        hits,
                    )
                })
                .collect();
            let wrap_row = UiNode {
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
            };
            mv_rows.push(UiNode {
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
                        height: LengthPercentage::length(8.0 * s),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(vec![
                    setting_header(theme, "Relay Location", None, s),
                    wrap_row,
                ]),
            });
        }

        let lockdown_toggle = toggle_switch_opt(
            theme,
            mv.lockdown_mode,
            (!mv_busy).then_some(SettingsAction::MullvadSetLockdown(!mv.lockdown_mode)),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        );
        mv_rows.push(card_row(
            vec![row_with_control(
                theme,
                "Lockdown Mode",
                Some("Block internet access when VPN is disconnected"),
                lockdown_toggle,
                s,
            )],
            s,
        ));

        let quantum_options = [
            (
                "Auto",
                mv.quantum_resistant == MullvadQuantumMode::Auto,
                SettingsAction::MullvadSetQuantum(MullvadQuantumMode::Auto),
            ),
            (
                "On",
                mv.quantum_resistant == MullvadQuantumMode::On,
                SettingsAction::MullvadSetQuantum(MullvadQuantumMode::On),
            ),
            (
                "Off",
                mv.quantum_resistant == MullvadQuantumMode::Off,
                SettingsAction::MullvadSetQuantum(MullvadQuantumMode::Off),
            ),
        ];
        let quantum_pills =
            segmented_pills(theme, &quantum_options, hovered, s, border_w, next_hit_id, hits);
        mv_rows.push(card_row(
            vec![row_with_control(theme, "Quantum-Resistant Tunnel", None, quantum_pills, s)],
            s,
        ));

        if let Some(err) = mv.last_error.as_deref().filter(|v| !v.is_empty()) {
            mv_rows.push(vpn_error_row(
                theme,
                err,
                SettingsAction::ClearMullvadError,
                hovered,
                s,
                next_hit_id,
                hits,
            ));
        }

        cards.push(section_group(
            section_header_row(theme, "Mullvad VPN", None, s),
            grouped_card(theme, mv_rows, s, border_w),
            s,
        ));
    }

    if vpn.warp.installed {
        let warp = &vpn.warp;
        let warp_busy = warp.busy_op.is_some();
        let is_active =
            matches!(warp.state, WarpConnectionState::Connected | WarpConnectionState::Connecting);
        let subtitle = warp
            .status_detail
            .as_deref()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| warp.state.label());
        let (pill_fg, pill_fill, pill_border) = match warp.state {
            WarpConnectionState::Connected => {
                (theme.highlight, fade_rgba(theme.highlight, 0.18), theme.highlight)
            }
            WarpConnectionState::Connecting => (
                theme.highlight,
                fade_rgba(theme.highlight, 0.14),
                fade_rgba(theme.highlight, 0.35),
            ),
            WarpConnectionState::Disconnecting => (
                theme.highlight,
                fade_rgba(theme.highlight, 0.14),
                fade_rgba(theme.highlight, 0.35),
            ),
            WarpConnectionState::Disconnected => {
                (theme.secondary_text, fade_rgba(theme.text, 0.05), fade_rgba(theme.text, 0.12))
            }
            WarpConnectionState::Error => {
                (theme.danger, fade_rgba(theme.danger, 0.14), fade_rgba(theme.danger, 0.65))
            }
        };

        let left_col = icon_leading(
            icon_badge("\u{f0163}", theme, is_active, s, border_w),
            growing_column(
                vec![
                    text_node("Cloudflare WARP", theme, 13.0 * s, is_active, theme.text),
                    text_node(subtitle, theme, 11.0 * s, false, theme.muted),
                ],
                3.0 * s,
            ),
            s,
        );
        let status_badge = if let Some(op) = warp.busy_op {
            spinner_pill(theme, op.label(), spinner_frame, s, border_w)
        } else if matches!(
            warp.state,
            WarpConnectionState::Connecting | WarpConnectionState::Disconnecting
        ) {
            spinner_pill(theme, warp.state.label(), spinner_frame, s, border_w)
        } else {
            status_pill(theme, warp.state.label(), pill_fg, pill_fill, pill_border, s, border_w)
        };
        let toggle_action =
            if is_active { SettingsAction::WarpDisconnect } else { SettingsAction::WarpConnect };
        let toggle = toggle_switch_opt(
            theme,
            is_active,
            (!warp_busy).then_some(toggle_action),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        );
        let mode_pills = segmented_pills(
            theme,
            &[
                ("WARP", warp.mode == WarpMode::Warp, SettingsAction::WarpSetMode(WarpMode::Warp)),
                ("DoH", warp.mode == WarpMode::Doh, SettingsAction::WarpSetMode(WarpMode::Doh)),
                (
                    "WARP + DoH",
                    warp.mode == WarpMode::WarpWithDoh,
                    SettingsAction::WarpSetMode(WarpMode::WarpWithDoh),
                ),
            ],
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        );
        let mut warp_rows = vec![
            card_row(vec![left_col, controls_row(vec![status_badge, toggle], s)], s),
            card_row(vec![row_with_control(theme, "Mode", None, mode_pills, s)], s),
        ];
        if let Some(err) = warp.last_error.as_deref().filter(|v| !v.is_empty()) {
            warp_rows.push(vpn_error_row(
                theme,
                err,
                SettingsAction::ClearWarpError,
                hovered,
                s,
                next_hit_id,
                hits,
            ));
        }

        cards.push(section_group(
            section_header_row(theme, "Cloudflare WARP", None, s),
            grouped_card(theme, warp_rows, s, border_w),
            s,
        ));
    }

    cards
}

fn visible_mullvad_countries<'a>(
    countries: &'a [MullvadCountry],
    selected_country: Option<&str>,
) -> Vec<&'a MullvadCountry> {
    const MAX_COUNTRIES: usize = 24;
    if countries.len() <= MAX_COUNTRIES {
        return countries.iter().collect();
    }
    let mut visible: Vec<&'a MullvadCountry> = countries.iter().take(MAX_COUNTRIES).collect();
    if let Some(selected) = selected_country.filter(|c| !c.is_empty()) {
        if !visible
            .iter()
            .any(|c| c.code.eq_ignore_ascii_case(selected))
        {
            if let Some(found) = countries
                .iter()
                .find(|c| c.code.eq_ignore_ascii_case(selected))
            {
                visible.pop();
                visible.push(found);
            }
        }
    }
    visible
}

pub(super) fn controls_row(controls: Vec<UiNode>, s: f32) -> UiNode {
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

#[allow(clippy::too_many_arguments)]
fn vpn_error_row(
    theme: &ThemeConfig,
    err: &str,
    dismiss_action: SettingsAction,
    hovered: Option<&HoverTarget>,
    s: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    card_row(
        vec![
            growing_column(vec![text_node(err, theme, 11.5 * s, false, theme.danger)], 0.0),
            ghost_button(
                theme,
                "Dismiss",
                false,
                Some(dismiss_action),
                hovered,
                s,
                next_hit_id,
                hits,
            ),
        ],
        s,
    )
}

#[allow(clippy::too_many_arguments)]
fn ts_toggle_row(
    theme: &ThemeConfig,
    title: &str,
    subtitle: Option<&str>,
    enabled: bool,
    action: Option<SettingsAction>,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let toggle = toggle_switch_opt(theme, enabled, action, hovered, s, border_w, next_hit_id, hits);
    card_row(vec![row_with_control(theme, title, subtitle, toggle, s)], s)
}

fn wrapped_pills_row(theme: &ThemeConfig, title: &str, pills: Vec<UiNode>, s: f32) -> UiNode {
    let pills_wrap = UiNode {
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
    };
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
        content: UiContent::Container(vec![
            text_node(title, theme, 13.0 * s, true, theme.text),
            pills_wrap,
        ]),
    }
}
