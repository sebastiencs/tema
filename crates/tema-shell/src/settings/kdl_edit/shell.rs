use std::{fs, io::ErrorKind, path::Path};

use kdl::{KdlDocument, KdlValue};

use crate::config::{
    AnimationStyle, BarPosition, LauncherLayout, SwitcherAnimation, SwitcherStyle, ThemePreset,
};

use super::{
    ast::{
        ensure_block_node, find_or_append_top_node, normalize_shell_key, parse_doc_v2,
        remove_property, upsert_property, write_atomic_preserving_symlink,
    },
    SettingsEditError,
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ShellSettingsPatch {
    pub theme_preset: Option<ThemePreset>,
    pub bar_position: Option<BarPosition>,
    pub bar_height: Option<u32>,
    pub bar_radius: Option<u32>,
    pub animations_style: Option<AnimationStyle>,
    pub launcher_layout: Option<LauncherLayout>,
    pub launcher_max_results: Option<u32>,
    pub launcher_show_actions: Option<bool>,
    /// `None` = leave untouched; `Some(None)` = remove `terminal` property (auto-detect);
    /// `Some(Some(cmd))` = set `terminal="<cmd>"`.
    pub launcher_terminal: Option<Option<String>>,
    pub switcher_style: Option<SwitcherStyle>,
    pub switcher_card_width: Option<u32>,
    pub switcher_animation: Option<SwitcherAnimation>,
}

fn theme_preset_str(preset: ThemePreset) -> &'static str {
    match preset {
        ThemePreset::ClearNavy => "clear_navy",
        ThemePreset::GraphiteIce => "graphite_ice",
        ThemePreset::TokyoNight => "tokyo_night",
    }
}

fn bar_position_str(pos: BarPosition) -> &'static str {
    match pos {
        BarPosition::Top => "top",
        BarPosition::Bottom => "bottom",
    }
}

fn animation_style_str(style: AnimationStyle) -> &'static str {
    match style {
        AnimationStyle::Smooth => "smooth",
        AnimationStyle::Spring => "spring",
    }
}

fn launcher_layout_str(layout: LauncherLayout) -> &'static str {
    match layout {
        LauncherLayout::Palette => "palette",
        LauncherLayout::Split => "split",
        LauncherLayout::Bento => "bento",
        LauncherLayout::Minimal => "minimal",
    }
}

fn switcher_style_str(style: SwitcherStyle) -> &'static str {
    match style {
        SwitcherStyle::Strip => "strip",
        SwitcherStyle::Dock => "dock",
        SwitcherStyle::Carousel => "carousel",
    }
}

fn switcher_animation_str(animation: SwitcherAnimation) -> &'static str {
    match animation {
        SwitcherAnimation::Lift => "lift",
        SwitcherAnimation::Glide => "glide",
        SwitcherAnimation::Both => "both",
    }
}

fn validate_shell_patch(patch: &ShellSettingsPatch) -> Result<(), SettingsEditError> {
    if let Some(height) = patch.bar_height {
        if !(24..=96).contains(&height) {
            return Err(SettingsEditError::InvalidValue {
                field: "bar.height".into(),
                message: format!("expected integer in 24..=96, got {height}"),
            });
        }
    }
    if let Some(radius) = patch.bar_radius {
        if !(0..=32).contains(&radius) {
            return Err(SettingsEditError::InvalidValue {
                field: "bar.radius".into(),
                message: format!("expected integer in 0..=32, got {radius}"),
            });
        }
    }
    if let Some(max_results) = patch.launcher_max_results {
        if !(1..=50).contains(&max_results) {
            return Err(SettingsEditError::InvalidValue {
                field: "launcher.max-results".into(),
                message: format!("expected integer in 1..=50, got {max_results}"),
            });
        }
    }
    if let Some(Some(cmd)) = &patch.launcher_terminal {
        if cmd.trim().is_empty() {
            return Err(SettingsEditError::InvalidValue {
                field: "launcher.terminal".into(),
                message: "terminal command must not be empty".into(),
            });
        }
    }
    if let Some(card_width) = patch.switcher_card_width {
        if !(140..=360).contains(&card_width) {
            return Err(SettingsEditError::InvalidValue {
                field: "switcher.card-width".into(),
                message: format!("expected integer in 140..=360, got {card_width}"),
            });
        }
    }
    Ok(())
}

fn shell_patch_has_upserts(patch: &ShellSettingsPatch) -> bool {
    patch.theme_preset.is_some()
        || patch.bar_position.is_some()
        || patch.bar_height.is_some()
        || patch.bar_radius.is_some()
        || patch.animations_style.is_some()
        || patch.launcher_layout.is_some()
        || patch.launcher_max_results.is_some()
        || patch.launcher_show_actions.is_some()
        || matches!(patch.launcher_terminal, Some(Some(_)))
        || patch.switcher_style.is_some()
        || patch.switcher_card_width.is_some()
        || patch.switcher_animation.is_some()
}

fn apply_shell_patch_to_doc(doc: &mut KdlDocument, patch: &ShellSettingsPatch, indent: &str) {
    if let Some(preset) = patch.theme_preset {
        let node = find_or_append_top_node(doc, "theme", indent);
        upsert_property(node, "preset", KdlValue::String(theme_preset_str(preset).into()));
    }

    if patch.bar_position.is_some() || patch.bar_height.is_some() || patch.bar_radius.is_some() {
        let node = find_or_append_top_node(doc, "bar", indent);
        if let Some(pos) = patch.bar_position {
            upsert_property(node, "position", KdlValue::String(bar_position_str(pos).into()));
        }
        if let Some(height) = patch.bar_height {
            upsert_property(node, "height", KdlValue::Integer(i128::from(height)));
        }
        if let Some(radius) = patch.bar_radius {
            upsert_property(node, "radius", KdlValue::Integer(i128::from(radius)));
        }
    }

    if let Some(style) = patch.animations_style {
        let node = find_or_append_top_node(doc, "animations", indent);
        upsert_property(node, "style", KdlValue::String(animation_style_str(style).into()));
    }

    if patch.launcher_layout.is_some()
        || patch.launcher_max_results.is_some()
        || patch.launcher_show_actions.is_some()
        || matches!(patch.launcher_terminal, Some(Some(_)))
    {
        let node = find_or_append_top_node(doc, "launcher", indent);
        if let Some(layout) = patch.launcher_layout {
            upsert_property(node, "layout", KdlValue::String(launcher_layout_str(layout).into()));
        }
        if let Some(max_results) = patch.launcher_max_results {
            upsert_property(node, "max-results", KdlValue::Integer(i128::from(max_results)));
        }
        if let Some(show_actions) = patch.launcher_show_actions {
            upsert_property(node, "show-actions", KdlValue::Bool(show_actions));
        }
        if let Some(Some(cmd)) = &patch.launcher_terminal {
            upsert_property(node, "terminal", KdlValue::String(cmd.trim().to_string()));
        }
    }

    if matches!(patch.launcher_terminal, Some(None)) {
        for node in doc.nodes_mut() {
            if normalize_shell_key(node.name().value()) == "launcher" {
                remove_property(node, "terminal");
            }
        }
    }

    if patch.switcher_style.is_some()
        || patch.switcher_card_width.is_some()
        || patch.switcher_animation.is_some()
    {
        let node = find_or_append_top_node(doc, "switcher", indent);
        if let Some(style) = patch.switcher_style {
            upsert_property(node, "style", KdlValue::String(switcher_style_str(style).into()));
        }
        if let Some(card_width) = patch.switcher_card_width {
            upsert_property(node, "card-width", KdlValue::Integer(i128::from(card_width)));
        }
        if let Some(animation) = patch.switcher_animation {
            upsert_property(
                node,
                "animation",
                KdlValue::String(switcher_animation_str(animation).into()),
            );
        }
    }
}

pub fn apply_shell_patch_to_str(
    source: &str,
    patch: &ShellSettingsPatch,
) -> Result<String, SettingsEditError> {
    validate_shell_patch(patch)?;
    let mut doc = parse_doc_v2(source)?;
    apply_shell_patch_to_doc(&mut doc, patch, "");
    let out = doc.to_string();
    crate::config::parse_kdl(&out)?;
    Ok(out)
}

pub fn edit_shell_config_file(
    path: &Path,
    patch: &ShellSettingsPatch,
) -> Result<String, SettingsEditError> {
    let existing = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) if err.kind() == ErrorKind::NotFound => String::new(),
        Err(source) => {
            return Err(SettingsEditError::Io { path: path.to_path_buf(), source });
        }
    };

    let updated = apply_shell_patch_to_str(&existing, patch)?;
    write_atomic_preserving_symlink(path, &updated)?;
    Ok(updated)
}

/// Applies `patch` inside the top-level `shell { ... }` block of a unified
/// `~/.config/tema/config.kdl` document, preserving comments and all compositor
/// sections. Appends a new `shell { ... }` block at the end (after any `include`
/// directives) if none exists. Validates with `crate::config::parse_unified_kdl`.
pub fn apply_unified_shell_patch_to_str(
    source: &str,
    patch: &ShellSettingsPatch,
) -> Result<String, SettingsEditError> {
    validate_shell_patch(patch)?;
    let mut doc = parse_doc_v2(source)?;

    if shell_patch_has_upserts(patch) {
        let shell_block = ensure_block_node(&mut doc, "shell");
        apply_shell_patch_to_doc(shell_block, patch, "    ");
    } else if matches!(patch.launcher_terminal, Some(None)) {
        for node in doc.nodes_mut() {
            if node.name().value() == "shell" {
                if let Some(children) = node.children_mut() {
                    apply_shell_patch_to_doc(children, patch, "    ");
                }
            }
        }
    }

    let out = doc.to_string();
    crate::config::parse_unified_kdl(&out)?;
    Ok(out)
}

pub fn edit_unified_shell_config_file(
    path: &Path,
    patch: &ShellSettingsPatch,
) -> Result<String, SettingsEditError> {
    let existing = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) if err.kind() == ErrorKind::NotFound => String::new(),
        Err(source) => {
            return Err(SettingsEditError::Io { path: path.to_path_buf(), source });
        }
    };

    let updated = apply_unified_shell_patch_to_str(&existing, patch)?;
    write_atomic_preserving_symlink(path, &updated)?;
    Ok(updated)
}
