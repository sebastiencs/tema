use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, Size, Style,
};

use crate::{
    config::{Rgba, ThemeConfig},
    dbus::{FirmwareDevice, FirmwareState},
    ui::layout::{fade_rgba, HitId, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        card_row, ghost_button, grouped_card, growing_column, pill_button, rounded_style,
        section_header_row, setting_header, status_pill, text_node, uniform_padding, zero_rgba,
    },
    HoverTarget, SettingsAction,
};

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

fn build_banner(
    theme: &ThemeConfig,
    title: &str,
    message: &str,
    title_color: Rgba,
    fill: Rgba,
    border_color: Rgba,
    s: f32,
    border_w: f32,
) -> UiNode {
    UiNode {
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
            fill,
            10.0 * s,
            border_w,
            border_color,
        )),
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(title, theme, 12.0 * s, true, title_color),
            text_node(message, theme, 11.5 * s, false, theme.text),
        ]),
    }
}

fn build_progress_card(
    fw: &FirmwareState,
    spinner_frame: u8,
    theme: &ThemeConfig,
    s: f32,
    border_w: f32,
) -> UiNode {
    let glyph = SPINNER_FRAMES[(spinner_frame as usize) % SPINNER_FRAMES.len()];
    let pct = fw.percentage.min(100);
    let status =
        if fw.status_label.trim().is_empty() { "Working..." } else { fw.status_label.trim() };

    let status_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(glyph, theme, 12.0 * s, false, theme.highlight),
            text_node(status, theme, 12.0 * s, true, theme.text),
        ]),
    };

    let header_line = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(12.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            status_row,
            text_node(format!("{pct}%"), theme, 11.5 * s, true, theme.secondary_text),
        ]),
    };

    let fill_node = UiNode {
        style: Style {
            size: Size {
                width: Dimension::percent(pct as f32 / 100.0),
                height: Dimension::percent(1.0),
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.highlight,
            999.0 * s,
            0.0,
            zero_rgba(),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };

    let track = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(6.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.text, 0.14),
            999.0 * s,
            0.0,
            zero_rgba(),
        )),
        hit_id: None,
        content: UiContent::Container(vec![fill_node]),
    };

    let content = UiNode {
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
        content: UiContent::Container(vec![header_line, track]),
    };

    grouped_card(theme, vec![content], s, border_w)
}

#[allow(clippy::too_many_arguments)]
fn build_device_row(
    device: &FirmwareDevice,
    busy: bool,
    theme: &ThemeConfig,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let mut info_lines = vec![text_node(&device.name, theme, 13.0 * s, true, theme.text)];

    let meta = match (device.vendor.trim(), device.current_version.trim()) {
        ("", "") => None,
        (vendor, "") => Some(vendor.to_string()),
        ("", ver) => Some(format!("v{ver}")),
        (vendor, ver) => Some(format!("{vendor} \u{00b7} v{ver}")),
    };
    if let Some(meta) = meta {
        info_lines.push(text_node(meta, theme, 11.5 * s, false, theme.secondary_text));
    }

    if let Some(release) = &device.available_update {
        let summary = release.summary.trim();
        if !summary.is_empty() {
            info_lines.push(text_node(summary, theme, 11.0 * s, false, theme.muted));
        }
    }

    let control = if let Some(release) = &device.available_update {
        let action =
            (!busy).then(|| SettingsAction::InstallFirmwareDevice(device.device_id.clone()));
        pill_button(
            theme,
            &format!("Update to {}", release.version),
            !busy,
            action,
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        )
    } else {
        status_pill(
            theme,
            "Up to date",
            theme.secondary_text,
            fade_rgba(theme.text, 0.05),
            fade_rgba(theme.text, 0.10),
            s,
            border_w,
        )
    };

    card_row(vec![growing_column(info_lines, 3.0 * s), control], s)
}

#[allow(clippy::too_many_arguments)]
fn build_firmware_section(
    fw: &FirmwareState,
    spinner_frame: u8,
    theme: &ThemeConfig,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Option<UiNode> {
    if !fw.available {
        return None;
    }

    let has_updates = fw.devices.iter().any(|d| d.available_update.is_some());

    let mut header_buttons = Vec::new();
    if has_updates && !fw.busy {
        header_buttons.push(pill_button(
            theme,
            "Install All Updates",
            true,
            Some(SettingsAction::InstallFirmwareUpdates),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }
    header_buttons.push(pill_button(
        theme,
        "Check for Updates",
        false,
        (!fw.busy).then_some(SettingsAction::RefreshFirmwareMetadata),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    ));

    let header_controls = UiNode {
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
        content: UiContent::Container(header_buttons),
    };

    let mut children =
        vec![section_header_row(theme, "Firmware Updates", Some(header_controls), s)];

    if fw.reboot_required {
        children.push(build_banner(
            theme,
            "Reboot Required",
            "Reboot required to complete firmware installation",
            theme.highlight,
            fade_rgba(theme.highlight, 0.14),
            fade_rgba(theme.highlight, 0.55),
            s,
            border_w,
        ));
    }

    if let Some(err) = fw.last_error.as_deref().filter(|e| !e.trim().is_empty()) {
        children.push(build_banner(
            theme,
            "Firmware Update Error",
            err,
            theme.danger,
            fade_rgba(theme.danger, 0.14),
            fade_rgba(theme.danger, 0.65),
            s,
            border_w,
        ));
    }

    if fw.busy {
        children.push(build_progress_card(fw, spinner_frame, theme, s, border_w));
    }

    let device_rows = if fw.devices.is_empty() {
        vec![card_row(
            vec![text_node(
                "No firmware-updatable devices reported by fwupd.",
                theme,
                12.0 * s,
                false,
                theme.muted,
            )],
            s,
        )]
    } else {
        let mut ordered: Vec<&FirmwareDevice> = fw.devices.iter().collect();
        ordered.sort_by_key(|d| d.available_update.is_none());
        ordered
            .into_iter()
            .map(|dev| {
                build_device_row(dev, fw.busy, theme, hovered, s, border_w, next_hit_id, hits)
            })
            .collect()
    };

    children.push(grouped_card(theme, device_rows, s, border_w));

    Some(UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(6.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(children),
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_firmware_page(
    fw: &FirmwareState,
    spinner_frame: u8,
    theme: &ThemeConfig,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    if let Some(section) =
        build_firmware_section(fw, spinner_frame, theme, hovered, s, border_w, next_hit_id, hits)
    {
        return vec![section];
    }

    let (header_action, subtitle) = if !fw.initialized {
        (None, "Checking fwupd service…")
    } else {
        let retry_btn = ghost_button(
            theme,
            "Retry",
            false,
            (!fw.busy).then_some(SettingsAction::RefreshFirmware),
            hovered,
            s,
            next_hit_id,
            hits,
        );
        (Some(retry_btn), "fwupd service is not available on this system.")
    };
    let mut info_col = vec![setting_header(theme, "Firmware Updates", Some(subtitle), s)];
    if fw.initialized {
        if let Some(err) = fw.last_error.as_deref().filter(|e| !e.trim().is_empty()) {
            info_col.push(text_node(err, theme, 11.5 * s, false, theme.danger));
        }
    }
    vec![
        section_header_row(theme, "Firmware Updates", header_action, s),
        grouped_card(
            theme,
            vec![card_row(vec![growing_column(info_col, 4.0 * s)], s)],
            s,
            border_w,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            about::SystemAboutInfo,
            audio::AudioState,
            config::ShellConfig,
            dbus::{DbusSnapshot, FirmwareRelease},
            ui::settings::{pages, CompositorUiData, DesktopUiData, SettingsPage},
        },
    };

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

    #[test]
    fn firmware_section_hidden_when_unavailable() {
        let theme = ThemeConfig::default();
        let fw = FirmwareState { available: false, ..Default::default() };
        let mut hits = HashMap::new();
        let mut next_hit_id = 1000;

        assert!(build_firmware_section(
            &fw,
            0,
            &theme,
            None,
            1.0,
            1.0,
            &mut next_hit_id,
            &mut hits
        )
        .is_none());
        assert!(hits.is_empty());

        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let dbus = DbusSnapshot::default();
        let audio = AudioState::default();
        let about = SystemAboutInfo::default();
        let desktop = DesktopUiData::default();
        let nodes = pages::build_page_content(
            SettingsPage::UsersAbout,
            &config,
            &compositor,
            &dbus,
            &audio,
            &about,
            &desktop,
            None,
            1.0,
            1.0,
            &mut hits,
        );
        let mut texts = Vec::new();
        for node in &nodes {
            collect_texts(node, &mut texts);
        }
        assert!(!texts.iter().any(|t| t == "Firmware Updates"));
    }

    #[test]
    fn firmware_page_renders_checking_and_unavailable_states() {
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let audio = AudioState::default();
        let about = SystemAboutInfo::default();
        let desktop = DesktopUiData::default();

        let mut checking_dbus = DbusSnapshot::default();
        checking_dbus.firmware =
            FirmwareState { initialized: false, available: false, ..Default::default() };
        let mut checking_hits = HashMap::new();
        let checking_nodes = pages::build_page_content(
            SettingsPage::Firmware,
            &config,
            &compositor,
            &checking_dbus,
            &audio,
            &about,
            &desktop,
            None,
            1.0,
            1.0,
            &mut checking_hits,
        );
        let mut checking_texts = Vec::new();
        for node in &checking_nodes {
            collect_texts(node, &mut checking_texts);
        }
        assert!(checking_texts.iter().any(|t| t == "Firmware Updates"));
        assert!(checking_texts
            .iter()
            .any(|t| t == "Checking fwupd service…"));
        assert!(checking_hits.is_empty());

        let mut unavailable_dbus = DbusSnapshot::default();
        unavailable_dbus.firmware =
            FirmwareState { initialized: true, available: false, ..Default::default() };
        let mut unavailable_hits = HashMap::new();
        let unavailable_nodes = pages::build_page_content(
            SettingsPage::Firmware,
            &config,
            &compositor,
            &unavailable_dbus,
            &audio,
            &about,
            &desktop,
            None,
            1.0,
            1.0,
            &mut unavailable_hits,
        );
        let mut unavailable_texts = Vec::new();
        for node in &unavailable_nodes {
            collect_texts(node, &mut unavailable_texts);
        }
        assert!(unavailable_texts.iter().any(|t| t == "Firmware Updates"));
        assert!(unavailable_texts
            .iter()
            .any(|t| t == "fwupd service is not available on this system."));
        assert!(unavailable_texts.iter().any(|t| t == "Retry"));
        assert!(unavailable_hits
            .values()
            .any(|a| *a == SettingsAction::RefreshFirmware));

        // While busy after initialization, Retry button stays visible without an interactive hit.
        unavailable_dbus.firmware.busy = true;
        let mut busy_unavailable_hits = HashMap::new();
        let _ = pages::build_page_content(
            SettingsPage::Firmware,
            &config,
            &compositor,
            &unavailable_dbus,
            &audio,
            &about,
            &desktop,
            None,
            1.0,
            1.0,
            &mut busy_unavailable_hits,
        );
        assert!(busy_unavailable_hits.is_empty());
    }

    #[test]
    fn firmware_unavailable_page_renders_retry_button() {
        let theme = ThemeConfig::default();
        let fw_idle = FirmwareState {
            initialized: true,
            available: false,
            busy: false,
            last_error: Some("fwupd GetDevices failed: ServiceUnknown".to_string()),
            ..Default::default()
        };
        let mut hits = HashMap::new();
        let mut next_hit_id = 1000;
        let nodes =
            build_firmware_page(&fw_idle, 0, &theme, None, 1.0, 1.0, &mut next_hit_id, &mut hits);
        let mut texts = Vec::new();
        for node in &nodes {
            collect_texts(node, &mut texts);
        }
        assert!(texts.iter().any(|t| t == "Retry"));
        assert!(texts
            .iter()
            .any(|t| t == "fwupd GetDevices failed: ServiceUnknown"));
        assert!(hits.values().any(|a| *a == SettingsAction::RefreshFirmware));

        let fw_busy = FirmwareState {
            initialized: true,
            available: false,
            busy: true,
            last_error: None,
            ..Default::default()
        };
        let mut busy_hits = HashMap::new();
        let mut next_busy_id = 1000;
        let busy_nodes = build_firmware_page(
            &fw_busy,
            0,
            &theme,
            None,
            1.0,
            1.0,
            &mut next_busy_id,
            &mut busy_hits,
        );
        let mut busy_texts = Vec::new();
        for node in &busy_nodes {
            collect_texts(node, &mut busy_texts);
        }
        assert!(busy_texts.iter().any(|t| t == "Retry"));
        assert!(busy_hits.is_empty());
    }

    #[test]
    fn firmware_section_renders_updates_progress_reboot_banner_and_emits_actions() {
        let theme = ThemeConfig::default();
        let up_to_date_dev = FirmwareDevice {
            device_id: "nvme-0".to_string(),
            name: "Samsung SSD 990 PRO".to_string(),
            vendor: "Samsung".to_string(),
            current_version: "4B2QJXD7".to_string(),
            updatable: true,
            needs_reboot: false,
            available_update: None,
        };
        let updatable_dev = FirmwareDevice {
            device_id: "bios-1".to_string(),
            name: "System Firmware".to_string(),
            vendor: "Framework".to_string(),
            current_version: "03.05".to_string(),
            updatable: true,
            needs_reboot: true,
            available_update: Some(FirmwareRelease {
                version: "03.06".to_string(),
                summary: "Security and battery charging fixes".to_string(),
            }),
        };

        let fw_idle = FirmwareState {
            initialized: true,
            available: true,
            busy: false,
            percentage: 0,
            status_label: String::new(),
            reboot_required: false,
            devices: vec![up_to_date_dev.clone(), updatable_dev.clone()],
            last_error: None,
        };

        let mut hits = HashMap::new();
        let mut next_hit_id = 1000;
        let node = build_firmware_section(
            &fw_idle,
            0,
            &theme,
            None,
            1.0,
            1.0,
            &mut next_hit_id,
            &mut hits,
        )
        .expect("available fwupd should render section");

        let mut texts = Vec::new();
        collect_texts(&node, &mut texts);

        for expected in [
            "Firmware Updates",
            "Check for Updates",
            "Install All Updates",
            "System Firmware",
            "Framework \u{00b7} v03.05",
            "Security and battery charging fixes",
            "Update to 03.06",
            "Samsung SSD 990 PRO",
            "Samsung \u{00b7} v4B2QJXD7",
            "Up to date",
        ] {
            assert!(texts.iter().any(|t| t == expected), "missing {expected:?} in {texts:?}");
        }

        // Updatable devices are prioritized before up-to-date devices.
        let bios_pos = texts.iter().position(|t| t == "System Firmware").unwrap();
        let nvme_pos = texts
            .iter()
            .position(|t| t == "Samsung SSD 990 PRO")
            .unwrap();
        assert!(bios_pos < nvme_pos, "expected updatable device before up-to-date device");

        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::RefreshFirmwareMetadata));
        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::InstallFirmwareUpdates));
        assert!(hits
            .values()
            .any(|a| *a == SettingsAction::InstallFirmwareDevice("bios-1".to_string())));

        // Busy + reboot banner + error banner disables interactive buttons and shows progress.
        let fw_busy = FirmwareState {
            initialized: true,
            available: true,
            busy: true,
            percentage: 65,
            status_label: "Writing".to_string(),
            reboot_required: true,
            devices: vec![up_to_date_dev, updatable_dev],
            last_error: Some("Polkit dismissed".to_string()),
        };

        let mut busy_hits = HashMap::new();
        let mut next_busy_id = 1000;
        let busy_node = build_firmware_section(
            &fw_busy,
            3,
            &theme,
            None,
            1.0,
            1.0,
            &mut next_busy_id,
            &mut busy_hits,
        )
        .expect("available busy fwupd should render section");

        let mut busy_texts = Vec::new();
        collect_texts(&busy_node, &mut busy_texts);

        assert!(busy_texts
            .iter()
            .any(|t| t == "Reboot required to complete firmware installation"));
        assert!(busy_texts.iter().any(|t| t == "Polkit dismissed"));
        assert!(busy_texts.iter().any(|t| t == SPINNER_FRAMES[3]));
        assert!(busy_texts.iter().any(|t| t == "Writing"));
        assert!(busy_texts.iter().any(|t| t == "65%"));
        assert!(!busy_texts.iter().any(|t| t == "Install All Updates"));
        assert!(busy_hits.is_empty(), "expected no interactive hits while busy: {busy_hits:?}");

        // Available with empty device list renders a muted empty-state row and mounts on Firmware.
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let mut dbus = DbusSnapshot::default();
        dbus.firmware.available = true;
        let audio = AudioState::default();
        let about = SystemAboutInfo::default();
        let desktop = DesktopUiData::default();
        let mut page_hits = HashMap::new();
        let page_nodes = pages::build_page_content(
            SettingsPage::Firmware,
            &config,
            &compositor,
            &dbus,
            &audio,
            &about,
            &desktop,
            None,
            1.0,
            1.0,
            &mut page_hits,
        );
        let mut page_texts = Vec::new();
        for n in &page_nodes {
            collect_texts(n, &mut page_texts);
        }
        assert!(page_texts.iter().any(|t| t == "Firmware Updates"));
        assert!(page_texts
            .iter()
            .any(|t| t == "No firmware-updatable devices reported by fwupd."));
        assert!(page_hits
            .values()
            .any(|a| *a == SettingsAction::RefreshFirmwareMetadata));
    }
}
