use std::collections::{HashMap, HashSet};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, Size, Style,
};

use crate::{
    config::{Rgba, ThemeConfig},
    dbus::{FirewallProtocol, FirewallState, FirewallZoneInfo, COMMON_FIREWALL_SERVICES},
    ui::{
        layout::{fade_rgba, HitId, UiBackground, UiContent, UiNode},
        text_input::TextInput,
    },
};

use super::{
    widgets::{
        card_row, ghost_button, grouped_card, growing_column, icon_badge, icon_leading,
        modal_single_input_box, mono_text_node, pill_button, rounded_style, row_with_control,
        section_group, section_header_row, segmented_pills, select_row, setting_header,
        status_pill, text_node, toggle_switch_opt, uniform_padding, zero_rgba,
    },
    DropdownId, DropdownOption, DropdownRegistry, HoverTarget, SettingsAction, FIRST_MODAL_HIT_ID,
    HIT_MODAL_BACKDROP, HIT_MODAL_CARD,
};

fn resolve_active_zone<'a>(
    fw: &'a FirewallState,
    selected_zone: Option<&str>,
) -> Option<&'a FirewallZoneInfo> {
    selected_zone
        .and_then(|name| fw.zones.iter().find(|z| z.name == name))
        .or_else(|| fw.zones.iter().find(|z| z.name == fw.default_zone))
        .or_else(|| fw.zones.first())
}

fn format_interfaces_summary(zone: Option<&FirewallZoneInfo>) -> String {
    match zone {
        Some(z) if !z.interfaces.is_empty() => format!("Interfaces: {}", z.interfaces.join(", ")),
        _ => "No active interfaces".to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_firewall_sections(
    fw: &FirewallState,
    selected_zone: Option<&str>,
    theme: &ThemeConfig,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    open_dropdown: Option<DropdownId>,
    dropdowns: &mut DropdownRegistry,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    if !fw.available {
        return Vec::new();
    }

    let active_zone = resolve_active_zone(fw, selected_zone);
    let zone_name = active_zone
        .map(|z| z.name.as_str())
        .filter(|name| !name.is_empty())
        .or_else(|| (!fw.default_zone.is_empty()).then_some(fw.default_zone.as_str()))
        .unwrap_or("public");
    let interfaces_summary = format_interfaces_summary(active_zone);

    let refresh_btn = ghost_button(
        theme,
        "Refresh",
        false,
        if fw.busy { None } else { Some(SettingsAction::RefreshFirewall) },
        hovered,
        s,
        next_hit_id,
        hits,
    );

    let (status_label, status_color, default_subtitle) = if fw.panic_mode {
        ("Panic Mode Active", theme.danger, "All incoming and outgoing traffic is blocked")
    } else {
        ("Active", theme.success, "firewalld packet filtering is active")
    };
    let status_subtitle = if fw.busy { "Updating firewall…" } else { default_subtitle };
    let status_badge = status_pill(
        theme,
        status_label,
        status_color,
        fade_rgba(status_color, 0.14),
        fade_rgba(status_color, 0.35),
        s,
        border_w,
    );
    let status_row = card_row(
        vec![
            icon_leading(
                icon_badge("\u{f0483}", theme, !fw.panic_mode, s, border_w),
                growing_column(
                    vec![setting_header(theme, "Firewall Status", Some(status_subtitle), s)],
                    0.0,
                ),
                s,
            ),
            status_badge,
        ],
        s,
    );

    let panic_toggle = toggle_switch_opt(
        theme,
        fw.panic_mode,
        if fw.busy { None } else { Some(SettingsAction::SetFirewallPanicMode(!fw.panic_mode)) },
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let panic_row = card_row(
        vec![row_with_control(
            theme,
            "Panic Mode",
            Some("Block all incoming and outgoing network traffic immediately"),
            panic_toggle,
            s,
        )],
        s,
    );

    let mut status_rows = vec![status_row, panic_row];

    if fw.zones.len() > 1 {
        let options: Vec<DropdownOption> = fw
            .zones
            .iter()
            .map(|z| {
                let mut meta_parts = Vec::new();
                if z.name == fw.default_zone {
                    meta_parts.push("Default zone".to_string());
                }
                if !z.interfaces.is_empty() {
                    meta_parts.push(z.interfaces.join(", "));
                }
                let subtitle = (!meta_parts.is_empty()).then(|| meta_parts.join(" · "));
                DropdownOption {
                    label: z.name.clone(),
                    subtitle,
                    selected: z.name == zone_name,
                    action: SettingsAction::SelectFirewallZone(z.name.clone()),
                }
            })
            .collect();

        status_rows.push(select_row(
            "Active Zone",
            Some(&interfaces_summary),
            zone_name,
            DropdownId::FirewallZone,
            options,
            open_dropdown,
            hovered,
            theme,
            s,
            border_w,
            next_hit_id,
            hits,
            dropdowns,
        ));
    } else {
        let zone_sub = if zone_name == fw.default_zone && !fw.default_zone.is_empty() {
            format!("Default zone · {interfaces_summary}")
        } else {
            interfaces_summary
        };
        status_rows.push(card_row(
            vec![
                growing_column(vec![setting_header(theme, "Zone", Some(&zone_sub), s)], 0.0),
                mono_text_node(zone_name, theme, 12.0 * s, true, theme.text),
            ],
            s,
        ));
    }

    let status_card = grouped_card(theme, status_rows, s, border_w);
    let firewall_body = if let Some(err) = fw.last_error.as_deref().filter(|e| !e.trim().is_empty())
    {
        let err_banner = UiNode {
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
                text_node("Firewall Error", theme, 12.0 * s, true, theme.danger),
                text_node(err, theme, 11.5 * s, false, theme.text),
            ]),
        };
        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(10.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![err_banner, status_card]),
        }
    } else {
        status_card
    };

    let status_section = section_group(
        section_header_row(theme, "Firewall (firewalld)", Some(refresh_btn), s),
        firewall_body,
        s,
    );

    let zone_services: &[String] = active_zone.map(|z| z.services.as_slice()).unwrap_or(&[]);
    let mut seen_services: HashSet<&str> = HashSet::new();
    let mut service_rows = Vec::with_capacity(COMMON_FIREWALL_SERVICES.len() + zone_services.len());

    for (svc_id, display_name) in COMMON_FIREWALL_SERVICES {
        seen_services.insert(*svc_id);
        let allowed = zone_services.iter().any(|svc| svc == svc_id);
        let toggle = toggle_switch_opt(
            theme,
            allowed,
            if fw.busy {
                None
            } else {
                Some(SettingsAction::ToggleFirewallService {
                    zone: zone_name.to_string(),
                    service: (*svc_id).to_string(),
                    allowed: !allowed,
                })
            },
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        );
        service_rows.push(card_row(
            vec![row_with_control(theme, display_name, Some(svc_id), toggle, s)],
            s,
        ));
    }

    for extra_svc in zone_services {
        if !seen_services.insert(extra_svc.as_str()) {
            continue;
        }
        let toggle = toggle_switch_opt(
            theme,
            true,
            if fw.busy {
                None
            } else {
                Some(SettingsAction::ToggleFirewallService {
                    zone: zone_name.to_string(),
                    service: extra_svc.clone(),
                    allowed: false,
                })
            },
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        );
        service_rows.push(card_row(
            vec![row_with_control(theme, extra_svc, Some("Zone-enabled service"), toggle, s)],
            s,
        ));
    }

    let services_section = section_group(
        section_header_row(theme, "Allowed Services", None, s),
        grouped_card(theme, service_rows, s, border_w),
        s,
    );

    let add_port_btn = ghost_button(
        theme,
        "+ Add Port",
        false,
        if fw.busy {
            None
        } else {
            Some(SettingsAction::OpenAddFirewallPortModal(zone_name.to_string()))
        },
        hovered,
        s,
        next_hit_id,
        hits,
    );

    let zone_ports = active_zone.map(|z| z.ports.as_slice()).unwrap_or(&[]);
    let port_rows: Vec<UiNode> = if zone_ports.is_empty() {
        vec![card_row(
            vec![text_node("No custom ports configured", theme, 12.0 * s, false, theme.muted)],
            s,
        )]
    } else {
        zone_ports
            .iter()
            .map(|p| {
                let port_label = format!("{}/{}", p.port, p.protocol.as_str());
                let remove_btn = ghost_button(
                    theme,
                    "Remove",
                    true,
                    if fw.busy {
                        None
                    } else {
                        Some(SettingsAction::RemoveFirewallPort {
                            zone: zone_name.to_string(),
                            port: p.port.clone(),
                            protocol: p.protocol,
                        })
                    },
                    hovered,
                    s,
                    next_hit_id,
                    hits,
                );
                card_row(
                    vec![
                        growing_column(
                            vec![mono_text_node(port_label, theme, 13.0 * s, true, theme.text)],
                            0.0,
                        ),
                        remove_btn,
                    ],
                    s,
                )
            })
            .collect()
    };

    let ports_section = section_group(
        section_header_row(theme, "Custom Ports", Some(add_port_btn), s),
        grouped_card(theme, port_rows, s, border_w),
        s,
    );

    vec![status_section, services_section, ports_section]
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_add_firewall_port_modal(
    zone: &str,
    port: &TextInput,
    protocol: FirewallProtocol,
    error: Option<&str>,
    w: f32,
    h: f32,
    theme: &ThemeConfig,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    hits.insert(HIT_MODAL_BACKDROP, SettingsAction::CancelModal);
    let mut next_hit_id = FIRST_MODAL_HIT_ID;

    let input_box = modal_single_input_box(theme, port, "e.g. 8080 or 8000-8010", false, false, s);

    let port_field = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(5.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node("Port or Range", theme, 11.5 * s, true, theme.secondary_text),
            input_box,
        ]),
    };

    let proto_pills = segmented_pills(
        theme,
        &[
            (
                "TCP",
                protocol == FirewallProtocol::Tcp,
                SettingsAction::SetFirewallModalProtocol(FirewallProtocol::Tcp),
            ),
            (
                "UDP",
                protocol == FirewallProtocol::Udp,
                SettingsAction::SetFirewallModalProtocol(FirewallProtocol::Udp),
            ),
        ],
        hovered,
        s,
        border_w,
        &mut next_hit_id,
        hits,
    );
    let proto_row = row_with_control(theme, "Protocol", None, proto_pills, s);

    let cancel_btn = pill_button(
        theme,
        "Cancel",
        false,
        Some(SettingsAction::CancelModal),
        hovered,
        s,
        border_w,
        &mut next_hit_id,
        hits,
    );
    let add_btn = pill_button(
        theme,
        "Add Port",
        true,
        Some(SettingsAction::SubmitAddFirewallPort),
        hovered,
        s,
        border_w,
        &mut next_hit_id,
        hits,
    );
    let footer_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::FLEX_END,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![cancel_btn, add_btn]),
    };

    let subtitle = format!("Allow a custom port or port range in zone \"{zone}\"");
    let mut card_children =
        vec![setting_header(theme, "Add Custom Port", Some(&subtitle), s), port_field, proto_row];
    if let Some(err) = error {
        card_children.push(text_node(err, theme, 11.5 * s, false, theme.danger));
    }
    card_children.push(footer_row);

    let card = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(420.0 * s),
                height: Dimension::auto(),
            },
            padding: uniform_padding(20.0 * s),
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(12.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            14.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: Some(HIT_MODAL_CARD),
        content: UiContent::Container(card_children),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            size: Size { width: Dimension::length(w), height: Dimension::length(h) },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(Rgba::rgb(0x07, 0x0A, 0x10), 0.62),
            0.0,
            0.0,
            zero_rgba(),
        )),
        hit_id: Some(HIT_MODAL_BACKDROP),
        content: UiContent::Container(vec![card]),
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::dbus::FirewallPort};

    fn collect_texts(node: &UiNode, out: &mut Vec<String>) {
        match &node.content {
            UiContent::Text(spec) | UiContent::Icon(spec) => out.push(spec.text.clone()),
            UiContent::SvgIcon { .. } => {}
            UiContent::Container(children) => {
                for child in children {
                    collect_texts(child, out);
                }
            }
        }
    }

    fn collect_all_texts(nodes: &[UiNode]) -> Vec<String> {
        let mut out = Vec::new();
        for node in nodes {
            collect_texts(node, &mut out);
        }
        out
    }

    #[test]
    fn firewall_section_hidden_when_unavailable() {
        let theme = ThemeConfig::default();
        let fw = FirewallState { initialized: true, available: false, ..Default::default() };
        let mut hits = HashMap::new();
        let mut dropdowns = HashMap::new();
        let mut next_hit_id = 1000;

        let nodes = build_firewall_sections(
            &fw,
            None,
            &theme,
            None,
            1.0,
            1.0,
            None,
            &mut dropdowns,
            &mut next_hit_id,
            &mut hits,
        );
        assert!(nodes.is_empty());
        assert!(hits.is_empty());
        assert!(dropdowns.is_empty());
    }

    #[test]
    fn firewall_section_emits_panic_service_and_port_actions() {
        let theme = ThemeConfig::default();
        let fw = FirewallState {
            initialized: true,
            available: true,
            busy: false,
            panic_mode: false,
            default_zone: "public".to_string(),
            zones: vec![
                FirewallZoneInfo {
                    name: "public".to_string(),
                    interfaces: vec!["wlan0".to_string()],
                    services: vec!["ssh".to_string(), "custom-svc".to_string()],
                    ports: vec![FirewallPort {
                        port: "8080".to_string(),
                        protocol: FirewallProtocol::Tcp,
                    }],
                },
                FirewallZoneInfo {
                    name: "trusted".to_string(),
                    interfaces: vec!["docker0".to_string()],
                    services: vec![],
                    ports: vec![],
                },
            ],
            last_error: Some("Authorization dismissed".to_string()),
        };

        let mut hits = HashMap::new();
        let mut dropdowns = HashMap::new();
        let mut next_hit_id = 1000;

        let nodes = build_firewall_sections(
            &fw,
            None,
            &theme,
            None,
            1.0,
            1.0,
            None,
            &mut dropdowns,
            &mut next_hit_id,
            &mut hits,
        );
        let texts = collect_all_texts(&nodes);

        assert!(texts.iter().any(|t| t == "Firewall (firewalld)"));
        assert!(texts.iter().any(|t| t == "Active"));
        assert!(texts.iter().any(|t| t == "Authorization dismissed"));
        assert!(texts.iter().any(|t| t == "8080/tcp"));
        assert!(texts.iter().any(|t| t == "custom-svc"));
        assert!(texts.iter().any(|t| t.contains("wlan0")));

        assert!(hits.values().any(|a| *a == SettingsAction::RefreshFirewall));
        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::SetFirewallPanicMode(true)));
        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::ToggleDropdown(DropdownId::FirewallZone)));
        assert!(hits.values().any(|a| {
            *a == SettingsAction::ToggleFirewallService {
                zone: "public".to_string(),
                service: "ssh".to_string(),
                allowed: false,
            }
        }));
        assert!(hits.values().any(|a| {
            *a == SettingsAction::ToggleFirewallService {
                zone: "public".to_string(),
                service: "mdns".to_string(),
                allowed: true,
            }
        }));
        assert!(hits.values().any(|a| {
            *a == SettingsAction::ToggleFirewallService {
                zone: "public".to_string(),
                service: "custom-svc".to_string(),
                allowed: false,
            }
        }));
        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::OpenAddFirewallPortModal("public".to_string())));
        assert!(hits.values().any(|a| {
            *a == SettingsAction::RemoveFirewallPort {
                zone: "public".to_string(),
                port: "8080".to_string(),
                protocol: FirewallProtocol::Tcp,
            }
        }));

        let zone_opts = &dropdowns[&DropdownId::FirewallZone];
        assert_eq!(zone_opts.len(), 2);
        assert!(zone_opts.iter().any(|o| o.label == "public"
            && o.selected
            && o.action == SettingsAction::SelectFirewallZone("public".to_string())));
        assert!(zone_opts.iter().any(|o| o.label == "trusted"
            && !o.selected
            && o.action == SettingsAction::SelectFirewallZone("trusted".to_string())));

        // Selecting "trusted" switches active zone and shows empty ports message + Panic Mode Active pill.
        let mut fw_panic = fw.clone();
        fw_panic.panic_mode = true;
        fw_panic.last_error = None;
        let mut hits2 = HashMap::new();
        let mut dropdowns2 = HashMap::new();
        let mut next2 = 1000;
        let nodes2 = build_firewall_sections(
            &fw_panic,
            Some("trusted"),
            &theme,
            None,
            1.0,
            1.0,
            None,
            &mut dropdowns2,
            &mut next2,
            &mut hits2,
        );
        let texts2 = collect_all_texts(&nodes2);
        assert!(texts2.iter().any(|t| t == "Panic Mode Active"));
        assert!(texts2.iter().any(|t| t == "No custom ports configured"));
        assert!(hits2
            .values()
            .any(|a| *a == SettingsAction::SetFirewallPanicMode(false)));
        assert!(hits2
            .values()
            .any(|a| *a == SettingsAction::OpenAddFirewallPortModal("trusted".to_string())));
    }

    #[test]
    fn add_firewall_port_modal_emits_backdrop_protocol_and_submit_actions() {
        let theme = ThemeConfig::default();
        let mut input = TextInput::new(32);
        input.set_text("8000-8010");
        let mut hits = HashMap::new();

        let modal = build_add_firewall_port_modal(
            "public",
            &input,
            FirewallProtocol::Udp,
            Some("Invalid port"),
            800.0,
            600.0,
            &theme,
            None,
            1.0,
            1.0,
            &mut hits,
        );

        let texts = collect_all_texts(&[modal]);
        assert!(texts.iter().any(|t| t == "Add Custom Port"));
        assert!(texts.iter().any(|t| t == "Invalid port"));
        assert!(texts.iter().any(|t| t == "TCP"));
        assert!(texts.iter().any(|t| t == "UDP"));
        assert!(texts.iter().any(|t| t == "Add Port"));
        assert!(texts.iter().any(|t| t == "Cancel"));
        assert!(texts.iter().any(|t| t.contains("8000-8010")));

        assert_eq!(hits.get(&HIT_MODAL_BACKDROP), Some(&SettingsAction::CancelModal));
        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::SetFirewallModalProtocol(FirewallProtocol::Tcp)));
        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::SetFirewallModalProtocol(FirewallProtocol::Udp)));
        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::SubmitAddFirewallPort));
        assert!(hits.values().any(|a| *a == SettingsAction::CancelModal));
    }

    #[test]
    fn firewall_busy_disables_all_mutation_controls() {
        let theme = ThemeConfig::default();
        let fw = FirewallState {
            initialized: true,
            available: true,
            busy: true,
            panic_mode: false,
            default_zone: "public".to_string(),
            zones: vec![
                FirewallZoneInfo {
                    name: "public".to_string(),
                    interfaces: vec!["wlan0".to_string()],
                    services: vec!["ssh".to_string(), "custom-svc".to_string()],
                    ports: vec![FirewallPort {
                        port: "8080".to_string(),
                        protocol: FirewallProtocol::Tcp,
                    }],
                },
                FirewallZoneInfo {
                    name: "trusted".to_string(),
                    interfaces: vec![],
                    services: vec![],
                    ports: vec![],
                },
            ],
            last_error: None,
        };

        let mut hits = HashMap::new();
        let mut dropdowns = HashMap::new();
        let mut next_hit_id = 1000;

        let nodes = build_firewall_sections(
            &fw,
            None,
            &theme,
            None,
            1.0,
            1.0,
            None,
            &mut dropdowns,
            &mut next_hit_id,
            &mut hits,
        );
        let texts = collect_all_texts(&nodes);

        assert!(texts.iter().any(|t| t == "Updating firewall…"));
        assert!(!hits
            .values()
            .any(|a| matches!(a, SettingsAction::RefreshFirewall)));
        assert!(!hits
            .values()
            .any(|a| matches!(a, SettingsAction::SetFirewallPanicMode(_))));
        assert!(!hits
            .values()
            .any(|a| matches!(a, SettingsAction::ToggleFirewallService { .. })));
        assert!(!hits
            .values()
            .any(|a| matches!(a, SettingsAction::OpenAddFirewallPortModal(_))));
        assert!(!hits
            .values()
            .any(|a| matches!(a, SettingsAction::RemoveFirewallPort { .. })));
        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::ToggleDropdown(DropdownId::FirewallZone)));
    }
}
