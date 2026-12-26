use std::collections::{HashMap, HashSet};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    autostart::{AutostartEntry, AutostartSource},
    config::{Rgba, ThemeConfig},
    launcher::desktop::DesktopEntry,
    ui::{
        layout::{fade_rgba, HitId, UiBackground, UiContent, UiNode},
        text_input::TextInput,
    },
};

use super::{
    widgets::{
        alloc_hit, card_row, ghost_button, grouped_card, growing_column, is_action_hovered,
        pill_button, rounded_style, row_with_control, section_group, section_header_row,
        select_row, setting_header, status_pill, text_node, toggle_switch, uniform_padding,
        zero_rgba,
    },
    DesktopUiData, DropdownId, DropdownOption, DropdownRegistry, HoverTarget, SettingsAction,
    FIRST_CONTENT_ICON_HIT_ID, FIRST_MODAL_HIT_ID, HIT_AUTOSTART_INFO, HIT_MODAL_BACKDROP,
    HIT_MODAL_CARD,
};

#[allow(clippy::too_many_arguments)]
pub(super) fn build_autostart_page(
    theme: &ThemeConfig,
    desktop: &DesktopUiData,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    open_dropdown: Option<DropdownId>,
    dropdowns: &mut DropdownRegistry,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    let eligible: Vec<&AutostartEntry> = desktop
        .autostart_entries
        .iter()
        .filter(|entry| entry.matches_desktop && entry.try_exec_ok)
        .collect();

    let entry_rows: Vec<UiNode> = if eligible.is_empty() {
        vec![card_row(
            vec![text_node(
                "No startup applications configured. Add an application or custom command below.",
                theme,
                12.0 * s,
                false,
                theme.muted,
            )],
            s,
        )]
    } else {
        eligible
            .into_iter()
            .enumerate()
            .map(|(idx, entry)| {
                build_autostart_entry_row(
                    theme,
                    entry,
                    HitId(FIRST_CONTENT_ICON_HIT_ID + idx as u64),
                    hovered,
                    s,
                    border_w,
                    next_hit_id,
                    hits,
                )
            })
            .collect()
    };

    let info_hovered = matches!(hovered, Some(HoverTarget::AutostartInfo));
    let info_badge = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(16.0 * s),
                height: Dimension::length(16.0 * s),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            if info_hovered {
                fade_rgba(theme.highlight, 0.22)
            } else {
                fade_rgba(theme.text, 0.06)
            },
            8.0 * s,
            border_w,
            if info_hovered {
                fade_rgba(theme.highlight, 0.65)
            } else {
                fade_rgba(theme.text, 0.20)
            },
        )),
        hit_id: Some(HIT_AUTOSTART_INFO),
        content: UiContent::Container(vec![text_node(
            "?",
            theme,
            10.0 * s,
            true,
            if info_hovered { theme.highlight } else { theme.secondary_text },
        )]),
    };
    let entries_header = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            padding: taffy::Rect {
                left: LengthPercentage::length(4.0 * s),
                right: LengthPercentage::length(4.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::length(2.0 * s),
            },
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node("Startup Applications", theme, 12.0 * s, true, theme.secondary_text),
            info_badge,
        ]),
    };

    let entries_section =
        section_group(entries_header, grouped_card(theme, entry_rows, s, border_w), s);

    let existing_filenames: HashSet<String> = desktop
        .autostart_entries
        .iter()
        .map(|entry| entry.filename.to_ascii_lowercase())
        .collect();
    let existing_names: HashSet<String> = desktop
        .autostart_entries
        .iter()
        .map(|entry| entry.name.trim().to_ascii_lowercase())
        .collect();

    let mut available_apps: Vec<&DesktopEntry> = desktop
        .installed_apps
        .iter()
        .filter(|app| {
            let desktop_filename = format!("{}.desktop", app.id).to_ascii_lowercase();
            let app_name = app.name.trim().to_ascii_lowercase();
            !existing_filenames.contains(&desktop_filename) && !existing_names.contains(&app_name)
        })
        .collect();
    available_apps.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });

    let app_picker_row = if available_apps.is_empty() {
        let mut empty_label =
            text_node("No available apps found", theme, 12.0 * s, false, theme.muted);
        empty_label.style.flex_shrink = 0.0;
        card_row(
            vec![row_with_control(
                theme,
                "Installed Application",
                Some("Choose an installed application to launch at login"),
                empty_label,
                s,
            )],
            s,
        )
    } else {
        let options: Vec<DropdownOption> = available_apps
            .into_iter()
            .map(|app| DropdownOption {
                label: app.name.clone(),
                subtitle: app
                    .comment
                    .as_deref()
                    .map(str::trim)
                    .filter(|c| !c.is_empty())
                    .map(ToString::to_string),
                selected: false,
                action: SettingsAction::AddAutostartFromApp {
                    name: app.name.clone(),
                    exec: app.exec.clone(),
                    comment: app.comment.clone(),
                    icon: app.icon.clone(),
                    terminal: app.terminal,
                },
            })
            .collect();
        select_row(
            "Installed Application",
            Some("Choose an installed application to launch at login"),
            "Select app...",
            DropdownId::AddAutostartApp,
            options,
            open_dropdown,
            hovered,
            theme,
            s,
            border_w,
            next_hit_id,
            hits,
            dropdowns,
        )
    };

    let custom_btn = pill_button(
        theme,
        "Custom Command...",
        false,
        Some(SettingsAction::OpenAddAutostartModal),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let custom_cmd_row = card_row(
        vec![row_with_control(
            theme,
            "Custom Command",
            Some("Run a custom shell command or executable at login"),
            custom_btn,
            s,
        )],
        s,
    );

    let add_section = section_group(
        section_header_row(theme, "Add Application", None, s),
        grouped_card(theme, vec![app_picker_row, custom_cmd_row], s, border_w),
        s,
    );

    vec![entries_section, add_section]
}

#[allow(clippy::too_many_arguments)]
fn build_autostart_entry_row(
    theme: &ThemeConfig,
    entry: &AutostartEntry,
    icon_hit_id: HitId,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let preview = entry
        .comment
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .unwrap_or(&entry.exec);

    // Constrain text width so long Flatpak/Exec commands ellipsize cleanly before the
    // User/System badge, Remove button, and toggle switch.
    let max_text_w = if entry.source == AutostartSource::User { 350.0 * s } else { 420.0 * s };
    let mut name_node = text_node(&entry.name, theme, 13.0 * s, true, theme.text);
    name_node.style.max_size = Size {
        width: LengthPercentageAuto::length(max_text_w),
        height: LengthPercentageAuto::auto(),
    };
    let mut preview_node = text_node(preview, theme, 11.0 * s, false, theme.muted);
    preview_node.style.max_size = Size {
        width: LengthPercentageAuto::length(max_text_w),
        height: LengthPercentageAuto::auto(),
    };

    let icon_slot = UiNode {
        style: Style {
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(28.0 * s),
                height: Dimension::length(28.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: Some(icon_hit_id),
        content: UiContent::Container(Vec::new()),
    };

    let left_col = growing_column(vec![name_node, preview_node], 3.0 * s);
    let leading = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            min_size: Size {
                width: LengthPercentageAuto::length(0.0),
                height: LengthPercentageAuto::auto(),
            },
            gap: Size {
                width: LengthPercentage::length(12.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![icon_slot, left_col]),
    };

    let badge = match entry.source {
        AutostartSource::User => status_pill(
            theme,
            "User",
            theme.highlight,
            fade_rgba(theme.highlight, 0.14),
            fade_rgba(theme.highlight, 0.35),
            s,
            border_w,
        ),
        AutostartSource::System | AutostartSource::SystemOverriddenByUser => status_pill(
            theme,
            "System",
            theme.secondary_text,
            fade_rgba(theme.text, 0.06),
            fade_rgba(theme.text, 0.14),
            s,
            border_w,
        ),
    };

    let mut controls = vec![badge];
    if entry.source == AutostartSource::User {
        controls.push(ghost_button(
            theme,
            "Remove",
            true,
            Some(SettingsAction::RemoveAutostartEntry(entry.filename.clone())),
            hovered,
            s,
            next_hit_id,
            hits,
        ));
    }
    controls.push(toggle_switch(
        theme,
        entry.enabled,
        SettingsAction::ToggleAutostartEntry {
            filename: entry.filename.clone(),
            enabled: !entry.enabled,
        },
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    ));

    let controls_row = UiNode {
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

    card_row(vec![leading, controls_row], s)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_add_autostart_modal(
    theme: &ThemeConfig,
    name: &TextInput,
    command: &TextInput,
    active_field: u8,
    error: Option<&str>,
    hovered: Option<&HoverTarget>,
    w: f32,
    h: f32,
    s: f32,
    border_w: f32,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    hits.insert(HIT_MODAL_BACKDROP, SettingsAction::CancelModal);
    let mut next_hit_id = FIRST_MODAL_HIT_ID;

    let name_field = build_labeled_text_input(
        theme,
        "Name",
        "e.g. Syncthing",
        name,
        active_field == 0,
        SettingsAction::FocusAddAutostartField(0),
        hovered,
        s,
        border_w,
        &mut next_hit_id,
        hits,
    );
    let command_field = build_labeled_text_input(
        theme,
        "Command",
        "e.g. syncthing --no-browser",
        command,
        active_field == 1,
        SettingsAction::FocusAddAutostartField(1),
        hovered,
        s,
        border_w,
        &mut next_hit_id,
        hits,
    );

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
        "Add",
        true,
        Some(SettingsAction::SubmitAddAutostart),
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

    let mut card_children = vec![
        setting_header(
            theme,
            "Add Startup Command",
            Some("Enter a name and command to launch at login"),
            s,
        ),
        name_field,
        command_field,
    ];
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

#[allow(clippy::too_many_arguments)]
fn build_labeled_text_input(
    theme: &ThemeConfig,
    label: &str,
    placeholder: &str,
    input: &TextInput,
    is_focused: bool,
    focus_action: SettingsAction,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let is_hovered = is_action_hovered(hovered, &focus_action);
    let hit_id = alloc_hit(next_hit_id, hits, focus_action);

    let border_color = if is_focused {
        theme.highlight
    } else if is_hovered {
        fade_rgba(theme.highlight, 0.55)
    } else {
        theme.accent
    };

    let (display_text, text_color) = if is_focused {
        let (before, after) = input.split_at_cursor();
        (format!("{before}|{after}"), theme.text)
    } else if input.is_empty() {
        (placeholder.to_string(), theme.muted)
    } else {
        (input.text().to_string(), theme.text)
    };

    let label_node = text_node(
        label,
        theme,
        11.5 * s,
        is_focused,
        if is_focused { theme.text } else { theme.secondary_text },
    );

    let input_box = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(36.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(12.0 * s),
                right: LengthPercentage::length(12.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.background,
            8.0 * s,
            border_w,
            border_color,
        )),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![text_node(
            display_text,
            theme,
            12.5 * s,
            false,
            text_color,
        )]),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(4.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![label_node, input_box]),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use xkbcommon::xkb::keysyms;

    use crate::{
        about::SystemAboutInfo,
        audio::AudioState,
        autostart::{AutostartEntry, AutostartSource},
        config::ShellConfig,
        dbus::DbusSnapshot,
        launcher::desktop::DesktopEntry,
        render::TextEngine,
        ui::{
            layout::{UiContent, UiNode},
            settings::{
                CompositorUiData, DesktopUiData, DropdownId, SettingsAction, SettingsKeyOutcome,
                SettingsModal, SettingsPage, SettingsStatus, SettingsView, FIRST_CONTENT_HIT_ID,
                HIT_MODAL_BACKDROP,
            },
        },
        wayland::xkb::KeyModifiers,
    };

    use super::build_autostart_page;

    fn collect_texts(node: &UiNode, out: &mut Vec<String>) {
        match &node.content {
            UiContent::Text(spec) | UiContent::Icon(spec) => out.push(spec.text.clone()),
            UiContent::Container(children) => {
                for child in children {
                    collect_texts(child, out);
                }
            }
        }
    }

    fn hit_center(view: &SettingsView, target: &SettingsAction) -> Option<(f32, f32)> {
        let hit_id = view
            .content_hits
            .iter()
            .chain(view.dropdown_list_hits.iter())
            .chain(view.dropdown_hits.iter())
            .find_map(|(id, act)| (act == target).then_some(*id))?;
        let hr = view
            .content_layout
            .hit_rects
            .iter()
            .chain(view.dropdown_list_layout.hit_rects.iter())
            .chain(view.dropdown_layout.hit_rects.iter())
            .find(|hr| hr.id == hit_id)?;
        Some((hr.rect.x + hr.rect.width * 0.5, hr.rect.y + hr.rect.height * 0.5))
    }

    fn sample_autostart(
        filename: &str,
        name: &str,
        enabled: bool,
        matches_desktop: bool,
        try_exec_ok: bool,
        source: AutostartSource,
    ) -> AutostartEntry {
        AutostartEntry {
            filename: filename.to_string(),
            name: name.to_string(),
            comment: Some(format!("{name} background agent")),
            icon: None,
            exec: format!("/usr/bin/{filename}"),
            try_exec: None,
            working_dir: None,
            terminal: false,
            enabled,
            system_default_enabled: true,
            matches_desktop,
            try_exec_ok,
            source,
            user_path: None,
            system_path: None,
        }
    }

    fn sample_desktop_app(id: &str, name: &str, exec: &str) -> DesktopEntry {
        DesktopEntry {
            id: id.to_string(),
            name: name.to_string(),
            generic_name: None,
            comment: Some(format!("Launch {name}")),
            icon: Some(id.to_string()),
            exec: exec.to_string(),
            working_dir: None,
            terminal: false,
            keywords: Vec::new(),
            categories: Vec::new(),
            startup_wm_class: None,
            actions: Vec::new(),
        }
    }

    #[test]
    fn autostart_page_renders_entries_toggles_and_user_remove() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::StartupApps);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let dbus = DbusSnapshot::default();
        let status = SettingsStatus::default();

        let desktop = DesktopUiData {
            autostart_entries: vec![
                sample_autostart(
                    "nm-applet.desktop",
                    "Network Applet",
                    true,
                    true,
                    true,
                    AutostartSource::System,
                ),
                sample_autostart(
                    "syncthing.desktop",
                    "Syncthing",
                    false,
                    true,
                    true,
                    AutostartSource::User,
                ),
                sample_autostart(
                    "gnome-keyring.desktop",
                    "GNOME Keyring",
                    true,
                    false, // OnlyShowIn=GNOME filtered out
                    true,
                    AutostartSource::System,
                ),
                sample_autostart(
                    "missing-bin.desktop",
                    "Missing Binary",
                    true,
                    true,
                    false, // TryExec missing filtered out
                    AutostartSource::User,
                ),
            ],
            installed_apps: vec![
                sample_desktop_app("firefox", "Firefox", "firefox %u"),
                sample_desktop_app("syncthing", "Syncthing", "syncthing"),
            ],
            ..Default::default()
        };

        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &desktop,
            &status,
            920,
            800,
            1.0,
        );

        let mut dropdowns = HashMap::new();
        let mut hits = HashMap::new();
        let mut next_hit_id = FIRST_CONTENT_HIT_ID;
        let nodes = build_autostart_page(
            &config.theme,
            &desktop,
            None,
            1.0,
            1.0,
            None,
            &mut dropdowns,
            &mut next_hit_id,
            &mut hits,
        );
        let mut labels = Vec::new();
        for node in &nodes {
            collect_texts(node, &mut labels);
        }
        assert!(labels.iter().any(|l| l == "Network Applet"), "missing system entry: {labels:?}");
        assert!(labels.iter().any(|l| l == "Syncthing"), "missing user entry: {labels:?}");
        assert!(labels.iter().any(|l| l == "System"), "missing System badge: {labels:?}");
        assert!(labels.iter().any(|l| l == "User"), "missing User badge: {labels:?}");
        assert!(!labels.iter().any(|l| l == "GNOME Keyring"), "filtered desktop entry shown");
        assert!(!labels.iter().any(|l| l == "Missing Binary"), "missing TryExec entry shown");

        // Toggle hits for eligible entries (flipping current enabled state).
        let toggle_sys = SettingsAction::ToggleAutostartEntry {
            filename: "nm-applet.desktop".to_string(),
            enabled: false,
        };
        let (tx, ty) = hit_center(&view, &toggle_sys).expect("missing system toggle hit");
        assert_eq!(view.hit_test(tx, ty), Some(toggle_sys));

        let toggle_usr = SettingsAction::ToggleAutostartEntry {
            filename: "syncthing.desktop".to_string(),
            enabled: true,
        };
        let (ux, uy) = hit_center(&view, &toggle_usr).expect("missing user toggle hit");
        assert_eq!(view.hit_test(ux, uy), Some(toggle_usr));

        // Remove button only exists for User entries, not System entries.
        let remove_usr = SettingsAction::RemoveAutostartEntry("syncthing.desktop".to_string());
        let (rx, ry) = hit_center(&view, &remove_usr).expect("missing user remove hit");
        assert_eq!(view.hit_test(rx, ry), Some(remove_usr));
        assert!(hit_center(
            &view,
            &SettingsAction::RemoveAutostartEntry("nm-applet.desktop".to_string())
        )
        .is_none());

        // Custom Command button.
        let custom_action = SettingsAction::OpenAddAutostartModal;
        let (cx, cy) = hit_center(&view, &custom_action).expect("missing Custom Command hit");
        assert_eq!(view.hit_test(cx, cy), Some(custom_action));

        // Dropdown contains Firefox (not already in autostart), excludes Syncthing.
        assert!(view.toggle_dropdown(DropdownId::AddAutostartApp));
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &desktop,
            &status,
            920,
            800,
            1.0,
        );
        let add_firefox = SettingsAction::AddAutostartFromApp {
            name: "Firefox".to_string(),
            exec: "firefox %u".to_string(),
            comment: Some("Launch Firefox".to_string()),
            icon: Some("firefox".to_string()),
            terminal: false,
        };
        let (fx, fy) = hit_center(&view, &add_firefox).expect("missing Firefox dropdown option");
        assert_eq!(view.hit_test(fx, fy), Some(add_firefox));
        assert!(hit_center(
            &view,
            &SettingsAction::AddAutostartFromApp {
                name: "Syncthing".to_string(),
                exec: "syncthing".to_string(),
                comment: Some("Launch Syncthing".to_string()),
                icon: Some("syncthing".to_string()),
                terminal: false,
            }
        )
        .is_none());
        view.close_dropdown();

        // AddAutostart modal keyboard + hit-test flow.
        let no_mods = KeyModifiers::default();
        view.open_add_autostart_modal();
        assert_eq!(view.add_autostart_fields(), Some(("", "")));
        for ch in "Waybar".chars() {
            let s = ch.to_string();
            assert_eq!(view.handle_key(ch as u32, &s, no_mods), SettingsKeyOutcome::Redraw);
        }
        assert_eq!(view.handle_key(keysyms::KEY_Tab, "\t", no_mods), SettingsKeyOutcome::Redraw);
        assert!(matches!(view.modal(), Some(SettingsModal::AddAutostart { active_field: 1, .. })));
        for ch in "waybar".chars() {
            let s = ch.to_string();
            assert_eq!(view.handle_key(ch as u32, &s, no_mods), SettingsKeyOutcome::Redraw);
        }
        assert_eq!(view.add_autostart_fields(), Some(("Waybar", "waybar")));
        assert_eq!(
            view.handle_key(keysyms::KEY_Return, "\r", no_mods),
            SettingsKeyOutcome::Action(SettingsAction::SubmitAddAutostart)
        );

        view.set_modal_error(Some("Command must not be empty".into()));
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &desktop,
            &status,
            920,
            800,
            1.0,
        );
        let submit_id = view
            .modal_hits
            .iter()
            .find_map(|(id, act)| {
                (*id != HIT_MODAL_BACKDROP && *act == SettingsAction::SubmitAddAutostart)
                    .then_some(*id)
            })
            .expect("missing Add button in AddAutostart modal");
        let submit_rect = view
            .modal_layout
            .hit_rects
            .iter()
            .find(|hr| hr.id == submit_id)
            .expect("missing Add hit rect")
            .rect;
        assert_eq!(
            view.hit_test(
                submit_rect.x + submit_rect.width * 0.5,
                submit_rect.y + submit_rect.height * 0.5
            ),
            Some(SettingsAction::SubmitAddAutostart)
        );

        view.focus_add_autostart_field(0);
        assert!(matches!(view.modal(), Some(SettingsModal::AddAutostart { active_field: 0, .. })));
        assert_eq!(view.handle_key(keysyms::KEY_Escape, "", no_mods), SettingsKeyOutcome::Redraw);
        assert!(view.modal().is_none());
    }

    #[test]
    fn autostart_icons_tooltip_and_draggable_dropdown_scrollbar() {
        let mut view = SettingsView::new();
        view.set_active_page(SettingsPage::StartupApps);
        let mut text = TextEngine::new();
        let config = ShellConfig::default();
        let compositor = CompositorUiData::default();
        let dbus = DbusSnapshot::default();
        let status = SettingsStatus::default();

        let installed_apps: Vec<DesktopEntry> = (0..18)
            .map(|i| sample_desktop_app(&format!("app-{i:02}"), &format!("App {i:02}"), "app"))
            .collect();
        let desktop = DesktopUiData {
            autostart_entries: vec![sample_autostart(
                "app-00.desktop",
                "App 00",
                true,
                true,
                true,
                AutostartSource::User,
            )],
            installed_apps,
            ..Default::default()
        };

        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &desktop,
            &status,
            920,
            800,
            1.0,
        );

        // App icon slot extracted for startup entry and resolved from installed_apps fallback.
        assert_eq!(view.content_icon_slots.len(), 1);
        assert_eq!(view.content_icon_slots[0].1.as_deref(), Some("app-00"));

        // Hovering the '?' info badge lays out the explanation tooltip.
        let info_rect = view
            .autostart_info_rect
            .expect("missing autostart info badge rect");
        assert!(view.tooltip_layout.draw_ops.is_empty());
        assert!(view.set_hovered(
            info_rect.x + info_rect.width * 0.5,
            info_rect.y + info_rect.height * 0.5
        ));
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &desktop,
            &status,
            920,
            800,
            1.0,
        );
        assert!(!view.tooltip_layout.draw_ops.is_empty());

        // Open the app picker dropdown: icon slots extracted + scrollbar draggable.
        assert!(view.toggle_dropdown(DropdownId::AddAutostartApp));
        view.layout(
            &mut text,
            &config,
            &compositor,
            &dbus,
            &AudioState::default(),
            &SystemAboutInfo::default(),
            &desktop,
            &status,
            920,
            800,
            1.0,
        );
        assert_eq!(view.dropdown_icon_slots.len(), 17);
        assert!(view.dropdown_max_scroll > 0.0);
        let (hit_rect, thumb_rect, _, _) = view
            .dropdown_scrollbar_geometry()
            .expect("dropdown scrollbar geometry");
        let sb_x = hit_rect.x + hit_rect.width * 0.5;
        assert!(view.begin_scrollbar_drag(sb_x, thumb_rect.y + 4.0));
        assert!(view.is_dragging_scrollbar());
        assert!(view.drag_scrollbar_to(thumb_rect.y + 80.0));
        assert!(view.dropdown_scroll > 0.0);
        assert!(view.end_scrollbar_drag());
        assert!(!view.is_dragging_scrollbar());
    }
}
