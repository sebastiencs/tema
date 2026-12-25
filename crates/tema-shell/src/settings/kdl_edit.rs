use std::{
    collections::BTreeMap,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use kdl::{KdlDocument, KdlEntry, KdlIdentifier, KdlNode, KdlNodeFormat, KdlValue};

use crate::config::{
    AnimationStyle, BarPosition, ConfigError, LauncherLayout, SwitcherAnimation, SwitcherStyle,
    ThemePreset,
};

const MAX_SYMLINK_HOPS: usize = 40;
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, thiserror::Error)]
pub enum SettingsEditError {
    #[error("failed I/O on {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("KDL parse error: {0}")]
    KdlParse(String),
    #[error("invalid setting `{field}`: {message}")]
    InvalidValue { field: String, message: String },
    #[error("shell config validation failed: {0}")]
    ShellValidation(#[from] ConfigError),
    #[error("include resolution error: {0}")]
    Include(String),
}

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

fn resolve_write_target(path: &Path) -> Result<PathBuf, SettingsEditError> {
    let mut current = path.to_path_buf();
    for _ in 0..MAX_SYMLINK_HOPS {
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let link = fs::read_link(&current)
                    .map_err(|source| SettingsEditError::Io { path: current.clone(), source })?;
                current = if link.is_absolute() {
                    link
                } else {
                    current
                        .parent()
                        .unwrap_or_else(|| Path::new("."))
                        .join(link)
                };
            }
            Ok(_) => return Ok(current),
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(current),
            Err(source) => return Err(SettingsEditError::Io { path: current, source }),
        }
    }

    Err(SettingsEditError::Io {
        path: current,
        source: std::io::Error::new(ErrorKind::InvalidInput, "too many levels of symbolic links"),
    })
}

pub fn write_atomic_preserving_symlink(
    path: &Path,
    contents: &str,
) -> Result<PathBuf, SettingsEditError> {
    let target = resolve_write_target(path)?;
    let file_name = target.file_name().ok_or_else(|| SettingsEditError::Io {
        path: target.clone(),
        source: std::io::Error::new(ErrorKind::InvalidInput, "target path has no file name"),
    })?;

    let parent = target.parent();
    if let Some(parent_dir) = parent {
        if !parent_dir.as_os_str().is_empty() {
            fs::create_dir_all(parent_dir).map_err(|source| SettingsEditError::Io {
                path: parent_dir.to_path_buf(),
                source,
            })?;
        }
    }

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".{}.{}.{seq}.tmp", file_name.to_string_lossy(), std::process::id());
    let tmp_path = match parent {
        Some(parent_dir) if !parent_dir.as_os_str().is_empty() => parent_dir.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    };

    if let Err(source) = fs::write(&tmp_path, contents) {
        let _ = fs::remove_file(&tmp_path);
        return Err(SettingsEditError::Io { path: tmp_path, source });
    }

    if let Err(source) = fs::rename(&tmp_path, &target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(SettingsEditError::Io { path: target, source });
    }

    Ok(target)
}

fn parse_doc_v2(source: &str) -> Result<KdlDocument, SettingsEditError> {
    KdlDocument::parse_v2(source).map_err(|err| {
        let detail = err
            .diagnostics
            .first()
            .and_then(|d| d.message.clone().or_else(|| d.label.clone()))
            .unwrap_or_else(|| err.to_string());
        SettingsEditError::KdlParse(detail)
    })
}

fn normalize_shell_key(name: &str) -> String {
    name.replace('-', "_")
}

fn ensure_last_node_terminated(doc: &mut KdlDocument) {
    if doc.nodes().is_empty() {
        if let Some(fmt) = doc.format_mut() {
            if !fmt.leading.is_empty() && !fmt.leading.ends_with('\n') {
                fmt.leading.push('\n');
            }
        }
        return;
    }

    if let Some(last) = doc.nodes_mut().last_mut() {
        let has_children = last.children().is_some();
        match last.format_mut() {
            None => {
                last.set_format(KdlNodeFormat {
                    terminator: "\n".into(),
                    before_children: if has_children { " ".into() } else { String::new() },
                    ..Default::default()
                });
            }
            Some(fmt) => {
                if fmt.terminator.trim() != ";" && !fmt.terminator.ends_with('\n') {
                    fmt.terminator.push('\n');
                }
            }
        }
    }
}

fn new_line_node_indented(name: &str, indent: &str) -> KdlNode {
    let mut node = KdlNode::new(name);
    node.set_format(KdlNodeFormat {
        leading: indent.into(),
        terminator: "\n".into(),
        ..Default::default()
    });
    node
}

fn new_line_node(name: &str) -> KdlNode {
    new_line_node_indented(name, "")
}

fn find_or_append_top_node<'a>(
    doc: &'a mut KdlDocument,
    name: &str,
    indent: &str,
) -> &'a mut KdlNode {
    let target_key = normalize_shell_key(name);
    if let Some(idx) = doc
        .nodes()
        .iter()
        .rposition(|n| normalize_shell_key(n.name().value()) == target_key)
    {
        return &mut doc.nodes_mut()[idx];
    }

    ensure_last_node_terminated(doc);
    let node =
        if indent.is_empty() { new_line_node(name) } else { new_line_node_indented(name, indent) };
    doc.nodes_mut().push(node);
    doc.nodes_mut().last_mut().expect("just pushed node")
}

fn set_entry_value_preserving_format(entry: &mut KdlEntry, value: KdlValue) {
    *entry.value_mut() = value.clone();
    if let Some(fmt) = entry.format_mut() {
        fmt.value_repr = value.to_string();
    }
}

fn upsert_property(node: &mut KdlNode, canonical_key: &str, value: KdlValue) {
    let target_key = normalize_shell_key(canonical_key);
    if let Some(entry) = node.entries_mut().iter_mut().rev().find(|e| {
        e.name()
            .is_some_and(|n| normalize_shell_key(n.value()) == target_key)
    }) {
        set_entry_value_preserving_format(entry, value);
    } else {
        node.entries_mut()
            .push(KdlEntry::new_prop(KdlIdentifier::from(canonical_key), value));
    }
}

fn remove_property(node: &mut KdlNode, canonical_key: &str) {
    let target_key = normalize_shell_key(canonical_key);
    node.entries_mut().retain(|e| {
        !e.name()
            .is_some_and(|n| normalize_shell_key(n.value()) == target_key)
    });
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

pub const MAX_INCLUDE_DEPTH: usize = 16;
pub const MIN_NIGHT_TEMPERATURE_KELVIN: u32 = 1_000;
pub const MAX_NIGHT_TEMPERATURE_KELVIN: u32 = 10_000;
pub const DEFAULT_NIGHT_TEMPERATURE_KELVIN: u32 = 3_500;
pub const MIN_NIGHT_BRIGHTNESS: f32 = 0.1;
pub const MAX_NIGHT_BRIGHTNESS: f32 = 1.0;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum VrrMode {
    Off,
    #[default]
    On,
    Auto,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OutputScaleSetting {
    Auto,
    Factor(f64),
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompositorSettings {
    pub outer_gap: u32,
    pub inner_gap: u32,
    pub vrr: VrrMode,
    pub night_light_enabled: bool,
    pub night_light_temperature: u32,
    pub night_light_brightness: f32,
    pub touchpad_natural_scroll: bool,
    pub output_scales: BTreeMap<String, OutputScaleSetting>,
}

impl Default for CompositorSettings {
    fn default() -> Self {
        Self {
            outer_gap: 0,
            inner_gap: 0,
            vrr: VrrMode::On,
            night_light_enabled: false,
            night_light_temperature: DEFAULT_NIGHT_TEMPERATURE_KELVIN,
            night_light_brightness: 1.0,
            touchpad_natural_scroll: false,
            output_scales: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CompositorSettingsPatch {
    pub outer_gap: Option<u32>,
    pub inner_gap: Option<u32>,
    pub vrr: Option<VrrMode>,
    pub night_light_enabled: Option<bool>,
    pub night_light_temperature: Option<u32>,
    pub night_light_brightness: Option<f32>,
    pub touchpad_natural_scroll: Option<bool>,
    /// Key = connector name (e.g. `"eDP-1"`), Value = `"auto"` or numeric scale.
    pub output_scales: BTreeMap<String, OutputScaleSetting>,
}

pub fn default_tema_config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
                .unwrap_or_else(|| PathBuf::from(".config"))
        });
    base.join("tema").join("config.kdl")
}

fn vrr_mode_str(mode: VrrMode) -> &'static str {
    match mode {
        VrrMode::Off => "off",
        VrrMode::On => "on",
        VrrMode::Auto => "auto",
    }
}

enum IncludeMode<'a> {
    Follow { base_file: &'a Path, depth: usize, active_stack: &'a mut Vec<PathBuf> },
    Ignore,
}

fn positional_values(node: &KdlNode) -> Vec<&KdlValue> {
    node.entries()
        .iter()
        .filter(|e| e.name().is_none())
        .map(|e| e.value())
        .collect()
}

fn reject_properties(node: &KdlNode, field: &str) -> Result<(), SettingsEditError> {
    if let Some(entry) = node.entries().iter().find(|e| e.name().is_some()) {
        let prop = entry.name().map(|id| id.value()).unwrap_or("<unknown>");
        return Err(SettingsEditError::InvalidValue {
            field: field.into(),
            message: format!("unexpected property `{prop}`"),
        });
    }
    Ok(())
}

fn reject_args(node: &KdlNode, field: &str) -> Result<(), SettingsEditError> {
    if node.entries().iter().any(|e| e.name().is_none()) {
        return Err(SettingsEditError::InvalidValue {
            field: field.into(),
            message: "unexpected positional argument".into(),
        });
    }
    Ok(())
}

fn reject_children(node: &KdlNode, field: &str) -> Result<(), SettingsEditError> {
    if node.children().is_some() {
        return Err(SettingsEditError::InvalidValue {
            field: field.into(),
            message: "unexpected child block".into(),
        });
    }
    Ok(())
}

fn require_block<'a>(node: &'a KdlNode, field: &str) -> Result<&'a KdlDocument, SettingsEditError> {
    reject_args(node, field)?;
    reject_properties(node, field)?;
    node.children()
        .ok_or_else(|| SettingsEditError::InvalidValue {
            field: field.into(),
            message: "missing child block".into(),
        })
}

fn single_value<'a>(node: &'a KdlNode, field: &str) -> Result<&'a KdlValue, SettingsEditError> {
    reject_properties(node, field)?;
    reject_children(node, field)?;
    let args = positional_values(node);
    if args.len() != 1 {
        return Err(SettingsEditError::InvalidValue {
            field: field.into(),
            message: format!("expected exactly 1 positional argument, got {}", args.len()),
        });
    }
    Ok(args[0])
}

fn single_bool(node: &KdlNode, field: &str) -> Result<bool, SettingsEditError> {
    let value = single_value(node, field)?;
    value
        .as_bool()
        .ok_or_else(|| SettingsEditError::InvalidValue {
            field: field.into(),
            message: "expected boolean (#true or #false)".into(),
        })
}

fn single_string(node: &KdlNode, field: &str) -> Result<String, SettingsEditError> {
    let value = single_value(node, field)?;
    value
        .as_string()
        .map(str::to_string)
        .ok_or_else(|| SettingsEditError::InvalidValue {
            field: field.into(),
            message: "expected string".into(),
        })
}

fn parse_include_node(node: &KdlNode) -> Result<(String, bool), SettingsEditError> {
    if node.children().is_some() {
        return Err(SettingsEditError::Include("unexpected child block in `include`".into()));
    }
    let args = positional_values(node);
    if args.len() != 1 {
        return Err(SettingsEditError::Include(format!(
            "expected exactly 1 positional argument in `include`, got {}",
            args.len()
        )));
    }
    let raw_path = args[0]
        .as_string()
        .ok_or_else(|| SettingsEditError::Include("expected string in `include`".into()))?;
    if raw_path.is_empty() {
        return Err(SettingsEditError::Include("`include` path must not be empty".into()));
    }

    let mut optional = false;
    let mut seen_optional = false;
    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            continue;
        };
        let key = prop.value();
        match key {
            "optional" => {
                if seen_optional {
                    return Err(SettingsEditError::Include(
                        "duplicate `optional` property in `include`".into(),
                    ));
                }
                seen_optional = true;
                optional = entry.value().as_bool().ok_or_else(|| {
                    SettingsEditError::Include(
                        "expected boolean (#true or #false) for property `optional` in `include`"
                            .into(),
                    )
                })?;
            }
            other => {
                return Err(SettingsEditError::Include(format!(
                    "unknown property `{other}` in `include`"
                )));
            }
        }
    }

    Ok((raw_path.to_string(), optional))
}

fn resolve_include_path(base_file: &Path, raw: &str) -> Result<PathBuf, SettingsEditError> {
    if raw == "~" || raw.starts_with("~/") {
        let home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .ok_or_else(|| {
                SettingsEditError::Include(format!(
                    "cannot expand `~` in include `{raw}`: HOME is not set"
                ))
            })?;
        let home_path = Path::new(&home);
        if raw == "~" {
            Ok(home_path.to_path_buf())
        } else {
            Ok(home_path.join(&raw[2..]))
        }
    } else if Path::new(raw).is_absolute() {
        Ok(PathBuf::from(raw))
    } else {
        Ok(base_file
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(raw))
    }
}

fn read_compositor_doc(
    doc: &KdlDocument,
    settings: &mut CompositorSettings,
    mut include_mode: IncludeMode<'_>,
) -> Result<(), SettingsEditError> {
    for node in doc.nodes() {
        match node.name().value() {
            "include" => match &mut include_mode {
                IncludeMode::Ignore => continue,
                IncludeMode::Follow { base_file, depth, active_stack } => {
                    let (raw_path, optional) = parse_include_node(node)?;
                    let target_path = resolve_include_path(base_file, &raw_path)?;
                    let child_input = match fs::read_to_string(&target_path) {
                        Ok(contents) => contents,
                        Err(err) if err.kind() == ErrorKind::NotFound && optional => continue,
                        Err(err) => {
                            return Err(SettingsEditError::Include(format!(
                                "failed to read config include `{}` (included from `{}`): {err}",
                                target_path.display(),
                                base_file.display()
                            )));
                        }
                    };
                    read_compositor_file_recursive(
                        &target_path,
                        &child_input,
                        *depth + 1,
                        active_stack,
                        settings,
                    )?;
                }
            },
            "general" => {
                let children = require_block(node, "general")?;
                for child in children.nodes() {
                    match child.name().value() {
                        "outer-gap" => {
                            let val = single_value(child, "general.outer-gap")?;
                            let int = val.as_integer().ok_or_else(|| {
                                SettingsEditError::InvalidValue {
                                    field: "general.outer-gap".into(),
                                    message: "expected integer".into(),
                                }
                            })?;
                            let clamped = i32::try_from(int).map_err(|_| {
                                SettingsEditError::InvalidValue {
                                    field: "general.outer-gap".into(),
                                    message: format!("integer {int} out of range for i32"),
                                }
                            })?;
                            settings.outer_gap = clamped.max(0) as u32;
                        }
                        "inner-gap" => {
                            let val = single_value(child, "general.inner-gap")?;
                            let int = val.as_integer().ok_or_else(|| {
                                SettingsEditError::InvalidValue {
                                    field: "general.inner-gap".into(),
                                    message: "expected integer".into(),
                                }
                            })?;
                            let clamped = i32::try_from(int).map_err(|_| {
                                SettingsEditError::InvalidValue {
                                    field: "general.inner-gap".into(),
                                    message: format!("integer {int} out of range for i32"),
                                }
                            })?;
                            settings.inner_gap = clamped.max(0) as u32;
                        }
                        "vrr" => {
                            let s = single_string(child, "general.vrr")?;
                            settings.vrr = match s.trim().to_ascii_lowercase().as_str() {
                                "off" => VrrMode::Off,
                                "on" => VrrMode::On,
                                "auto" => VrrMode::Auto,
                                _ => {
                                    return Err(SettingsEditError::InvalidValue {
                                        field: "general.vrr".into(),
                                        message: format!(
                                            "expected \"off\", \"on\", or \"auto\", got `{s}`"
                                        ),
                                    });
                                }
                            };
                        }
                        _ => {}
                    }
                }
            }
            "night-light" => {
                let children = require_block(node, "night-light")?;
                for child in children.nodes() {
                    match child.name().value() {
                        "enabled" => {
                            settings.night_light_enabled =
                                single_bool(child, "night-light.enabled")?;
                        }
                        "temperature" => {
                            let val = single_value(child, "night-light.temperature")?;
                            let int = val.as_integer().ok_or_else(|| {
                                SettingsEditError::InvalidValue {
                                    field: "night-light.temperature".into(),
                                    message: "expected integer".into(),
                                }
                            })?;
                            let temp = u32::try_from(int).map_err(|_| {
                                SettingsEditError::InvalidValue {
                                    field: "night-light.temperature".into(),
                                    message: format!("integer {int} out of range for u32"),
                                }
                            })?;
                            if !(MIN_NIGHT_TEMPERATURE_KELVIN..=MAX_NIGHT_TEMPERATURE_KELVIN)
                                .contains(&temp)
                            {
                                return Err(SettingsEditError::InvalidValue {
                                    field: "night-light.temperature".into(),
                                    message: format!(
                                        "expected integer in {MIN_NIGHT_TEMPERATURE_KELVIN}..={MAX_NIGHT_TEMPERATURE_KELVIN}, got {temp}"
                                    ),
                                });
                            }
                            settings.night_light_temperature = temp;
                        }
                        "night-brightness" => {
                            let val = single_value(child, "night-light.night-brightness")?;
                            let num_f64 = match val {
                                KdlValue::Float(f) => *f,
                                KdlValue::Integer(i) => *i as f64,
                                _ => {
                                    return Err(SettingsEditError::InvalidValue {
                                        field: "night-light.night-brightness".into(),
                                        message: "expected number".into(),
                                    });
                                }
                            };
                            let cast = num_f64 as f32;
                            if !cast.is_finite()
                                || !(MIN_NIGHT_BRIGHTNESS..=MAX_NIGHT_BRIGHTNESS).contains(&cast)
                            {
                                return Err(SettingsEditError::InvalidValue {
                                    field: "night-light.night-brightness".into(),
                                    message: format!(
                                        "expected finite number in {MIN_NIGHT_BRIGHTNESS}..={MAX_NIGHT_BRIGHTNESS}, got {num_f64}"
                                    ),
                                });
                            }
                            settings.night_light_brightness = cast;
                        }
                        _ => {}
                    }
                }
            }
            "input" => {
                let children = require_block(node, "input")?;
                for child in children.nodes() {
                    if child.name().value() == "touchpad" {
                        let tp_children = require_block(child, "input.touchpad")?;
                        for tp_node in tp_children.nodes() {
                            if tp_node.name().value() == "natural-scroll" {
                                settings.touchpad_natural_scroll =
                                    single_bool(tp_node, "input.touchpad.natural-scroll")?;
                            }
                        }
                    }
                }
            }
            "output" => {
                reject_properties(node, "output")?;
                let args = positional_values(node);
                if args.len() != 1 {
                    return Err(SettingsEditError::InvalidValue {
                        field: "output".into(),
                        message: format!(
                            "expected exactly 1 positional connector argument, got {}",
                            args.len()
                        ),
                    });
                }
                let connector = args[0]
                    .as_string()
                    .ok_or_else(|| SettingsEditError::InvalidValue {
                        field: "output".into(),
                        message: "expected connector name string".into(),
                    })?
                    .to_string();
                let ctx = format!("output.{connector}");
                let children = node
                    .children()
                    .ok_or_else(|| SettingsEditError::InvalidValue {
                        field: ctx.clone(),
                        message: "missing child block".into(),
                    })?;
                for child in children.nodes() {
                    if child.name().value() == "scale" {
                        let scale_field = format!("{ctx}.scale");
                        let val = single_value(child, &scale_field)?;
                        let scale = match val {
                            KdlValue::String(s) => {
                                let trimmed = s.trim();
                                if trimmed.eq_ignore_ascii_case("auto") {
                                    OutputScaleSetting::Auto
                                } else {
                                    let f: f64 = trimmed.parse().map_err(|_| {
                                        SettingsEditError::InvalidValue {
                                            field: scale_field.clone(),
                                            message: format!("invalid output scale `{s}`"),
                                        }
                                    })?;
                                    if !f.is_finite() || f <= 0.0 {
                                        return Err(SettingsEditError::InvalidValue {
                                            field: scale_field,
                                            message: format!(
                                                "output scale must be finite and positive, got {f}"
                                            ),
                                        });
                                    }
                                    OutputScaleSetting::Factor(f)
                                }
                            }
                            KdlValue::Float(f) => {
                                if !f.is_finite() || *f <= 0.0 {
                                    return Err(SettingsEditError::InvalidValue {
                                        field: scale_field,
                                        message: format!(
                                            "output scale must be finite and positive, got {f}"
                                        ),
                                    });
                                }
                                OutputScaleSetting::Factor(*f)
                            }
                            KdlValue::Integer(i) => {
                                let f = *i as f64;
                                if !f.is_finite() || f <= 0.0 {
                                    return Err(SettingsEditError::InvalidValue {
                                        field: scale_field,
                                        message: format!(
                                            "output scale must be finite and positive, got {f}"
                                        ),
                                    });
                                }
                                OutputScaleSetting::Factor(f)
                            }
                            _ => {
                                return Err(SettingsEditError::InvalidValue {
                                    field: scale_field,
                                    message: "expected string or number".into(),
                                });
                            }
                        };
                        settings.output_scales.insert(connector.clone(), scale);
                    }
                }
            }
            _ => {}
        }
    }

    Ok(())
}

fn read_compositor_file_recursive(
    path: &Path,
    input: &str,
    depth: usize,
    active_stack: &mut Vec<PathBuf>,
    settings: &mut CompositorSettings,
) -> Result<(), SettingsEditError> {
    if depth > MAX_INCLUDE_DEPTH {
        return Err(SettingsEditError::Include(format!(
            "include depth exceeded maximum ({MAX_INCLUDE_DEPTH})"
        )));
    }

    let canonical_key = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if active_stack.contains(&canonical_key) {
        return Err(SettingsEditError::Include(format!(
            "circular config include detected: `{}`",
            path.display()
        )));
    }

    active_stack.push(canonical_key);
    let result = (|| {
        let doc = parse_doc_v2(input)?;
        read_compositor_doc(
            &doc,
            settings,
            IncludeMode::Follow { base_file: path, depth, active_stack },
        )
    })();
    active_stack.pop();
    result
}

pub fn read_compositor_settings(path: &Path) -> Result<CompositorSettings, SettingsEditError> {
    let input = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(CompositorSettings::default()),
        Err(source) => {
            return Err(SettingsEditError::Io { path: path.to_path_buf(), source });
        }
    };

    let mut settings = CompositorSettings::default();
    let mut active_stack = Vec::new();
    read_compositor_file_recursive(path, &input, 0, &mut active_stack, &mut settings)?;
    Ok(settings)
}

fn new_block_node(name: &str, positional_arg: Option<&str>, indent: &str) -> KdlNode {
    let mut node = KdlNode::new(name);
    if let Some(arg) = positional_arg {
        node.entries_mut()
            .push(KdlEntry::new(KdlValue::String(arg.into())));
    }
    node.set_children(KdlDocument::new());
    node.set_format(KdlNodeFormat {
        leading: indent.into(),
        before_children: " ".into(),
        terminator: "\n".into(),
        ..Default::default()
    });
    node
}

fn ensure_node_children<'a>(node: &'a mut KdlNode) -> &'a mut KdlDocument {
    if node.children().is_none() {
        if let Some(fmt) = node.format_mut() {
            if fmt.before_children.is_empty() {
                fmt.before_children = " ".into();
            }
        }
    }
    node.ensure_children()
}

fn ensure_block_node<'a>(doc: &'a mut KdlDocument, name: &str) -> &'a mut KdlDocument {
    if let Some(idx) = doc.nodes().iter().rposition(|n| n.name().value() == name) {
        return ensure_node_children(&mut doc.nodes_mut()[idx]);
    }

    ensure_last_node_terminated(doc);
    doc.nodes_mut().push(new_block_node(name, None, ""));
    let last = doc.nodes_mut().last_mut().expect("just pushed block node");
    ensure_node_children(last)
}

fn first_positional_string(node: &KdlNode) -> Option<&str> {
    node.entries()
        .iter()
        .find(|e| e.name().is_none())
        .and_then(|e| e.value().as_string())
}

fn ensure_output_block<'a>(doc: &'a mut KdlDocument, connector: &str) -> &'a mut KdlDocument {
    if let Some(idx) = doc.nodes().iter().rposition(|n| {
        n.name().value() == "output" && first_positional_string(n) == Some(connector)
    }) {
        return ensure_node_children(&mut doc.nodes_mut()[idx]);
    }

    ensure_last_node_terminated(doc);
    doc.nodes_mut()
        .push(new_block_node("output", Some(connector), ""));
    let last = doc
        .nodes_mut()
        .last_mut()
        .expect("just pushed output block");
    ensure_node_children(last)
}

fn ensure_nested_block<'a>(
    parent: &'a mut KdlDocument,
    name: &str,
    indent: &str,
) -> &'a mut KdlDocument {
    if let Some(idx) = parent
        .nodes()
        .iter()
        .rposition(|n| n.name().value() == name)
    {
        return ensure_node_children(&mut parent.nodes_mut()[idx]);
    }

    ensure_last_node_terminated(parent);
    parent.nodes_mut().push(new_block_node(name, None, indent));
    let last = parent
        .nodes_mut()
        .last_mut()
        .expect("just pushed nested block");
    ensure_node_children(last)
}

fn upsert_child_scalar(block: &mut KdlDocument, key: &str, value: KdlValue, indent: &str) {
    if let Some(node) = block
        .nodes_mut()
        .iter_mut()
        .rev()
        .find(|n| n.name().value() == key)
    {
        if let Some(entry) = node.entries_mut().iter_mut().find(|e| e.name().is_none()) {
            set_entry_value_preserving_format(entry, value);
        } else {
            node.entries_mut().push(KdlEntry::new(value));
        }
        return;
    }

    ensure_last_node_terminated(block);
    let mut child = KdlNode::new(key);
    child.entries_mut().push(KdlEntry::new(value));
    child.set_format(KdlNodeFormat {
        leading: indent.into(),
        terminator: "\n".into(),
        ..Default::default()
    });
    block.nodes_mut().push(child);
}

fn round_night_brightness_per_mille(v: f32) -> f64 {
    (f64::from(v) * 1000.0).round() / 1000.0
}

fn validate_compositor_patch(patch: &CompositorSettingsPatch) -> Result<(), SettingsEditError> {
    if let Some(outer_gap) = patch.outer_gap {
        if !(0..=128).contains(&outer_gap) {
            return Err(SettingsEditError::InvalidValue {
                field: "general.outer-gap".into(),
                message: format!("expected integer in 0..=128, got {outer_gap}"),
            });
        }
    }
    if let Some(inner_gap) = patch.inner_gap {
        if !(0..=128).contains(&inner_gap) {
            return Err(SettingsEditError::InvalidValue {
                field: "general.inner-gap".into(),
                message: format!("expected integer in 0..=128, got {inner_gap}"),
            });
        }
    }
    if let Some(temp) = patch.night_light_temperature {
        if !(MIN_NIGHT_TEMPERATURE_KELVIN..=MAX_NIGHT_TEMPERATURE_KELVIN).contains(&temp) {
            return Err(SettingsEditError::InvalidValue {
                field: "night-light.temperature".into(),
                message: format!(
                    "expected integer in {MIN_NIGHT_TEMPERATURE_KELVIN}..={MAX_NIGHT_TEMPERATURE_KELVIN}, got {temp}"
                ),
            });
        }
    }
    if let Some(brightness) = patch.night_light_brightness {
        if !brightness.is_finite()
            || !(MIN_NIGHT_BRIGHTNESS..=MAX_NIGHT_BRIGHTNESS).contains(&brightness)
        {
            return Err(SettingsEditError::InvalidValue {
                field: "night-light.night-brightness".into(),
                message: format!(
                    "expected finite number in {MIN_NIGHT_BRIGHTNESS}..={MAX_NIGHT_BRIGHTNESS}, got {brightness}"
                ),
            });
        }
    }
    for (connector, scale) in &patch.output_scales {
        if connector.trim().is_empty() {
            return Err(SettingsEditError::InvalidValue {
                field: "output".into(),
                message: "output connector name must not be empty".into(),
            });
        }
        if let OutputScaleSetting::Factor(f) = scale {
            if !f.is_finite() || !(0.25..=4.0).contains(f) {
                return Err(SettingsEditError::InvalidValue {
                    field: format!("output.{connector}.scale"),
                    message: format!("expected finite scale in 0.25..=4.0, got {f}"),
                });
            }
        }
    }
    Ok(())
}

pub fn apply_compositor_patch_to_str(
    source: &str,
    patch: &CompositorSettingsPatch,
) -> Result<String, SettingsEditError> {
    validate_compositor_patch(patch)?;
    let mut doc = parse_doc_v2(source)?;

    if patch.outer_gap.is_some() || patch.inner_gap.is_some() || patch.vrr.is_some() {
        let general = ensure_block_node(&mut doc, "general");
        if let Some(outer_gap) = patch.outer_gap {
            upsert_child_scalar(
                general,
                "outer-gap",
                KdlValue::Integer(i128::from(outer_gap)),
                "    ",
            );
        }
        if let Some(inner_gap) = patch.inner_gap {
            upsert_child_scalar(
                general,
                "inner-gap",
                KdlValue::Integer(i128::from(inner_gap)),
                "    ",
            );
        }
        if let Some(vrr) = patch.vrr {
            upsert_child_scalar(general, "vrr", KdlValue::String(vrr_mode_str(vrr).into()), "    ");
        }
    }

    if patch.night_light_enabled.is_some()
        || patch.night_light_temperature.is_some()
        || patch.night_light_brightness.is_some()
    {
        let night_light = ensure_block_node(&mut doc, "night-light");
        if let Some(enabled) = patch.night_light_enabled {
            upsert_child_scalar(night_light, "enabled", KdlValue::Bool(enabled), "    ");
        }
        if let Some(temp) = patch.night_light_temperature {
            upsert_child_scalar(
                night_light,
                "temperature",
                KdlValue::Integer(i128::from(temp)),
                "    ",
            );
        }
        if let Some(brightness) = patch.night_light_brightness {
            let rounded = round_night_brightness_per_mille(brightness);
            upsert_child_scalar(night_light, "night-brightness", KdlValue::Float(rounded), "    ");
        }
    }

    if let Some(natural_scroll) = patch.touchpad_natural_scroll {
        let input = ensure_block_node(&mut doc, "input");
        let touchpad = ensure_nested_block(input, "touchpad", "    ");
        upsert_child_scalar(touchpad, "natural-scroll", KdlValue::Bool(natural_scroll), "        ");
    }

    for (connector, scale) in &patch.output_scales {
        let output = ensure_output_block(&mut doc, connector);
        let value = match scale {
            OutputScaleSetting::Auto => KdlValue::String("auto".into()),
            OutputScaleSetting::Factor(f) => KdlValue::Float(*f),
        };
        upsert_child_scalar(output, "scale", value, "    ");
    }

    let out = doc.to_string();
    let parsed_out = parse_doc_v2(&out)?;
    let mut readback = CompositorSettings::default();
    read_compositor_doc(&parsed_out, &mut readback, IncludeMode::Ignore)?;

    if let Some(expected) = patch.outer_gap {
        if readback.outer_gap != expected {
            return Err(SettingsEditError::InvalidValue {
                field: "general.outer-gap".into(),
                message: format!(
                    "readback mismatch: expected {expected}, got {}",
                    readback.outer_gap
                ),
            });
        }
    }
    if let Some(expected) = patch.inner_gap {
        if readback.inner_gap != expected {
            return Err(SettingsEditError::InvalidValue {
                field: "general.inner-gap".into(),
                message: format!(
                    "readback mismatch: expected {expected}, got {}",
                    readback.inner_gap
                ),
            });
        }
    }
    if let Some(expected) = patch.vrr {
        if readback.vrr != expected {
            return Err(SettingsEditError::InvalidValue {
                field: "general.vrr".into(),
                message: format!(
                    "readback mismatch: expected {expected:?}, got {:?}",
                    readback.vrr
                ),
            });
        }
    }
    if let Some(expected) = patch.night_light_enabled {
        if readback.night_light_enabled != expected {
            return Err(SettingsEditError::InvalidValue {
                field: "night-light.enabled".into(),
                message: format!(
                    "readback mismatch: expected {expected}, got {}",
                    readback.night_light_enabled
                ),
            });
        }
    }
    if let Some(expected) = patch.night_light_temperature {
        if readback.night_light_temperature != expected {
            return Err(SettingsEditError::InvalidValue {
                field: "night-light.temperature".into(),
                message: format!(
                    "readback mismatch: expected {expected}, got {}",
                    readback.night_light_temperature
                ),
            });
        }
    }
    if let Some(raw_expected) = patch.night_light_brightness {
        let expected = round_night_brightness_per_mille(raw_expected) as f32;
        if readback.night_light_brightness != expected {
            return Err(SettingsEditError::InvalidValue {
                field: "night-light.night-brightness".into(),
                message: format!(
                    "readback mismatch: expected {expected}, got {}",
                    readback.night_light_brightness
                ),
            });
        }
    }
    if let Some(expected) = patch.touchpad_natural_scroll {
        if readback.touchpad_natural_scroll != expected {
            return Err(SettingsEditError::InvalidValue {
                field: "input.touchpad.natural-scroll".into(),
                message: format!(
                    "readback mismatch: expected {expected}, got {}",
                    readback.touchpad_natural_scroll
                ),
            });
        }
    }
    for (connector, expected) in &patch.output_scales {
        if readback.output_scales.get(connector) != Some(expected) {
            return Err(SettingsEditError::InvalidValue {
                field: format!("output.{connector}.scale"),
                message: format!(
                    "readback mismatch: expected {expected:?}, got {:?}",
                    readback.output_scales.get(connector)
                ),
            });
        }
    }

    Ok(out)
}

pub fn edit_compositor_config_file(
    path: &Path,
    patch: &CompositorSettingsPatch,
) -> Result<String, SettingsEditError> {
    let existing = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) if err.kind() == ErrorKind::NotFound => String::new(),
        Err(source) => {
            return Err(SettingsEditError::Io { path: path.to_path_buf(), source });
        }
    };

    let updated = apply_compositor_patch_to_str(&existing, patch)?;
    write_atomic_preserving_symlink(path, &updated)?;
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::config::{parse_kdl, BarModule, WallpaperMode},
        std::{
            os::unix::fs::symlink,
            time::{SystemTime, UNIX_EPOCH},
        },
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("tema-shell-kdl-edit-{label}-{}-{nanos}-{seq}", std::process::id()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn shell_patch_preserves_comments_and_unrelated_sections() {
        let source = r#"// Top user comment
theme preset="clear_navy" // inline comment

// Wallpaper setup
wallpaper mode="image" path="/tmp/bg.png"

output "DP-1" {
    bar position="top" height=30
}

bar position="bottom" height=38 radius=8 {
    left "tray"
}
"#;
        let patch = ShellSettingsPatch {
            theme_preset: Some(ThemePreset::TokyoNight),
            bar_height: Some(44),
            ..Default::default()
        };

        let updated = apply_shell_patch_to_str(source, &patch).expect("apply patch");

        assert!(updated.contains("// Top user comment"));
        assert!(updated.contains("// inline comment"));
        assert!(updated.contains("// Wallpaper setup"));
        assert!(updated.contains(r#"wallpaper mode="image" path="/tmp/bg.png""#));
        assert!(updated.contains(r#"output "DP-1" {"#));
        assert!(updated.contains(r#"left "tray""#));

        let cfg = parse_kdl(&updated).expect("parse updated");
        assert_eq!(cfg.theme.preset, ThemePreset::TokyoNight);
        assert_eq!(cfg.bar.height, 44);
        assert_eq!(cfg.bar.position, BarPosition::Bottom);
        assert_eq!(cfg.bar.radius, 8);
        assert_eq!(cfg.bar.left, vec![BarModule::Tray]);
        assert_eq!(cfg.wallpaper, WallpaperMode::Image(PathBuf::from("/tmp/bg.png")));
        assert_eq!(cfg.outputs.len(), 1);
        assert_eq!(cfg.outputs[0].name, "DP-1");
    }

    #[test]
    fn shell_patch_creates_missing_nodes_from_empty_file() {
        let patch = ShellSettingsPatch {
            theme_preset: Some(ThemePreset::GraphiteIce),
            animations_style: Some(AnimationStyle::Spring),
            launcher_layout: Some(LauncherLayout::Bento),
            ..Default::default()
        };

        let updated = apply_shell_patch_to_str("", &patch).expect("apply patch");
        let cfg = parse_kdl(&updated).expect("parse updated");
        assert_eq!(cfg.theme.preset, ThemePreset::GraphiteIce);
        assert_eq!(cfg.animations.style, AnimationStyle::Spring);
        assert_eq!(cfg.launcher.layout, LauncherLayout::Bento);
    }

    #[test]
    fn shell_patch_updates_underscore_property_without_duplicating() {
        let source = "launcher max_results=6 show_actions=#false\n";
        let patch = ShellSettingsPatch {
            launcher_max_results: Some(12),
            launcher_show_actions: Some(true),
            ..Default::default()
        };

        let updated = apply_shell_patch_to_str(source, &patch).expect("apply patch");
        assert_eq!(
            updated.matches("max_results").count() + updated.matches("max-results").count(),
            1
        );
        assert_eq!(
            updated.matches("show_actions").count() + updated.matches("show-actions").count(),
            1
        );

        let cfg = parse_kdl(&updated).expect("parse updated");
        assert_eq!(cfg.launcher.max_results, 12);
        assert!(cfg.launcher.show_actions);
    }

    #[test]
    fn shell_patch_removes_terminal_property_on_auto_detect() {
        let source = r#"launcher layout="palette" terminal="alacritty -e"
"#;
        let patch_set = ShellSettingsPatch {
            launcher_terminal: Some(Some("foot -e".into())),
            ..Default::default()
        };
        let with_foot = apply_shell_patch_to_str(source, &patch_set).expect("set terminal");
        assert_eq!(parse_kdl(&with_foot).unwrap().launcher.terminal.as_deref(), Some("foot -e"));

        let patch_remove =
            ShellSettingsPatch { launcher_terminal: Some(None), ..Default::default() };
        let removed = apply_shell_patch_to_str(&with_foot, &patch_remove).expect("remove terminal");
        assert!(!removed.contains("terminal"));
        assert_eq!(parse_kdl(&removed).unwrap().launcher.terminal, None);
    }

    #[test]
    fn shell_patch_rejects_out_of_bounds_values() {
        let cases = [
            ShellSettingsPatch { bar_height: Some(20), ..Default::default() },
            ShellSettingsPatch { bar_radius: Some(40), ..Default::default() },
            ShellSettingsPatch { launcher_max_results: Some(0), ..Default::default() },
            ShellSettingsPatch {
                launcher_terminal: Some(Some("  ".into())),
                ..Default::default()
            },
        ];

        for patch in cases {
            let err = apply_shell_patch_to_str("", &patch).unwrap_err();
            assert!(
                matches!(err, SettingsEditError::InvalidValue { .. }),
                "expected InvalidValue, got {err:?}"
            );
        }
    }

    #[test]
    fn atomic_write_preserves_symlink_and_creates_missing_parent_dirs() {
        let dir = TempDir::new("symlink");
        let target_dir = dir.path().join("target");
        let link_dir = dir.path().join("link");
        fs::create_dir_all(&target_dir).unwrap();
        fs::create_dir_all(&link_dir).unwrap();

        let real_path = target_dir.join("real.kdl");
        fs::write(&real_path, "theme preset=\"clear_navy\"\n").unwrap();
        let link_path = link_dir.join("config.kdl");
        symlink(&real_path, &link_path).unwrap();

        let patch = ShellSettingsPatch {
            theme_preset: Some(ThemePreset::TokyoNight),
            ..Default::default()
        };
        let updated = edit_shell_config_file(&link_path, &patch).expect("edit via symlink");

        assert!(fs::symlink_metadata(&link_path)
            .unwrap()
            .file_type()
            .is_symlink());
        let real_contents = fs::read_to_string(&real_path).unwrap();
        assert_eq!(real_contents, updated);
        assert_eq!(parse_kdl(&real_contents).unwrap().theme.preset, ThemePreset::TokyoNight);

        let nested_path = dir.path().join("nested/a/b/config.kdl");
        let nested_updated = edit_shell_config_file(&nested_path, &patch).expect("nested write");
        assert_eq!(fs::read_to_string(&nested_path).unwrap(), nested_updated);
        assert_eq!(parse_kdl(&nested_updated).unwrap().theme.preset, ThemePreset::TokyoNight);
    }

    #[test]
    fn shell_patch_handles_unterminated_comments_and_duplicate_launcher_nodes() {
        let comment_only = "// my config";
        let patch = ShellSettingsPatch {
            theme_preset: Some(ThemePreset::TokyoNight),
            ..Default::default()
        };
        let out_comment = apply_shell_patch_to_str(comment_only, &patch).expect("comment only");
        assert!(out_comment.starts_with("// my config\n"));
        assert_eq!(parse_kdl(&out_comment).unwrap().theme.preset, ThemePreset::TokyoNight);

        let eof_comment = "theme preset=\"clear_navy\" // foo; bar";
        let out_eof = apply_shell_patch_to_str(
            eof_comment,
            &ShellSettingsPatch { bar_height: Some(42), ..Default::default() },
        )
        .expect("eof comment");
        assert_eq!(parse_kdl(&out_eof).unwrap().bar.height, 42);

        let dup_launcher = "launcher terminal=\"kitty -e\"\nlauncher terminal=\"foot -e\"\n";
        let cleared = apply_shell_patch_to_str(
            dup_launcher,
            &ShellSettingsPatch { launcher_terminal: Some(None), ..Default::default() },
        )
        .expect("remove terminal from all launcher nodes");
        assert!(!cleared.contains("terminal"));
        assert_eq!(parse_kdl(&cleared).unwrap().launcher.terminal, None);
    }

    #[test]
    fn atomic_write_handles_dangling_symlink_chain_and_symlink_loop() {
        let dir = TempDir::new("dangling");
        let missing = dir.path().join("missing/target.kdl");
        let hop_b = dir.path().join("b.kdl");
        let hop_a = dir.path().join("a.kdl");
        symlink(&missing, &hop_b).unwrap();
        symlink(&hop_b, &hop_a).unwrap();

        let patch =
            ShellSettingsPatch { bar_position: Some(BarPosition::Top), ..Default::default() };
        let updated = edit_shell_config_file(&hop_a, &patch).expect("write through dangling chain");
        assert!(fs::symlink_metadata(&hop_a)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(fs::symlink_metadata(&hop_b)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_to_string(&missing).unwrap(), updated);
        assert_eq!(parse_kdl(&updated).unwrap().bar.position, BarPosition::Top);

        let loop_a = dir.path().join("loop_a.kdl");
        let loop_b = dir.path().join("loop_b.kdl");
        symlink(&loop_b, &loop_a).unwrap();
        symlink(&loop_a, &loop_b).unwrap();
        let err =
            write_atomic_preserving_symlink(&loop_a, "theme preset=\"clear_navy\"\n").unwrap_err();
        assert!(matches!(err, SettingsEditError::Io { .. }), "expected Io error, got {err:?}");
    }

    #[test]
    fn compositor_patch_preserves_comments_binds_and_untouched_sections() {
        let source = r#"// Compositor config header
general {
    // Keep existing cursor settings
    cursor-theme "Adwaita"
    outer-gap 4
    inner-gap 4
    vrr "on"
}

night-light {
    enabled #false
    temperature 4000
    night-brightness 0.8
}

input {
    touchpad {
        tap #true
        natural-scroll #false
    }
}

output "DP-1" {
    scale 1.25
    vrr "auto"
}

binds {
    Super+Return { spawn "kitty" }
}
"#;

        let mut output_scales = BTreeMap::new();
        output_scales.insert("DP-1".to_string(), OutputScaleSetting::Factor(1.5));

        let patch = CompositorSettingsPatch {
            outer_gap: Some(12),
            vrr: Some(VrrMode::Auto),
            night_light_enabled: Some(true),
            night_light_temperature: Some(3200),
            night_light_brightness: Some(0.7_f32),
            touchpad_natural_scroll: Some(true),
            output_scales,
            ..Default::default()
        };

        let updated =
            apply_compositor_patch_to_str(source, &patch).expect("apply compositor patch");

        assert!(updated.contains("// Compositor config header"));
        assert!(updated.contains("// Keep existing cursor settings"));
        assert!(updated.contains(r#"cursor-theme "Adwaita""#));
        assert!(updated.contains("tap #true"));
        assert!(updated.contains("night-brightness 0.7\n"));
        assert!(updated.contains("binds {\n    Super+Return { spawn \"kitty\" }\n}"));

        let dir = TempDir::new("compositor-preserve");
        let cfg_path = dir.path().join("config.kdl");
        fs::write(&cfg_path, &updated).unwrap();
        let readback = read_compositor_settings(&cfg_path).expect("readback");
        assert_eq!(readback.outer_gap, 12);
        assert_eq!(readback.inner_gap, 4);
        assert_eq!(readback.vrr, VrrMode::Auto);
        assert!(readback.night_light_enabled);
        assert_eq!(readback.night_light_temperature, 3200);
        assert_eq!(readback.night_light_brightness, 0.7);
        assert!(readback.touchpad_natural_scroll);
        assert_eq!(readback.output_scales.get("DP-1"), Some(&OutputScaleSetting::Factor(1.5)));
    }

    #[test]
    fn compositor_patch_supports_auto_and_numeric_output_scale() {
        let initial = r#"output "eDP-1" {
    scale 1.5
}
"#;
        let to_auto = CompositorSettingsPatch {
            output_scales: BTreeMap::from([("eDP-1".to_string(), OutputScaleSetting::Auto)]),
            ..Default::default()
        };
        let auto_str = apply_compositor_patch_to_str(initial, &to_auto).expect("set auto");
        let dir = TempDir::new("scale");
        let cfg_path = dir.path().join("config.kdl");
        fs::write(&cfg_path, &auto_str).unwrap();
        assert_eq!(
            read_compositor_settings(&cfg_path)
                .unwrap()
                .output_scales
                .get("eDP-1"),
            Some(&OutputScaleSetting::Auto)
        );

        let to_numeric = CompositorSettingsPatch {
            output_scales: BTreeMap::from([("eDP-1".to_string(), OutputScaleSetting::Factor(2.0))]),
            ..Default::default()
        };
        let numeric_str = apply_compositor_patch_to_str(&auto_str, &to_numeric).expect("set 2.0");
        fs::write(&cfg_path, &numeric_str).unwrap();
        assert_eq!(
            read_compositor_settings(&cfg_path)
                .unwrap()
                .output_scales
                .get("eDP-1"),
            Some(&OutputScaleSetting::Factor(2.0))
        );
    }

    #[test]
    fn compositor_reader_follows_includes_later_overrides_earlier() {
        let dir = TempDir::new("includes");
        let base_path = dir.path().join("base.kdl");
        let root_path = dir.path().join("config.kdl");

        fs::write(
            &base_path,
            r#"general {
    outer-gap 16
    inner-gap 8
    vrr "off"
}
night-light {
    enabled #false
    temperature 4500
    night-brightness 0.5
}
output "eDP-1" {
    scale "1.25"
}
"#,
        )
        .unwrap();

        fs::write(
            &root_path,
            r#"include "base.kdl"
include "missing.kdl" optional=#true

general {
    inner-gap 6
}
"#,
        )
        .unwrap();

        let initial = read_compositor_settings(&root_path).expect("read with includes");
        assert_eq!(initial.outer_gap, 16);
        assert_eq!(initial.inner_gap, 6);
        assert_eq!(initial.vrr, VrrMode::Off);
        assert!(!initial.night_light_enabled);
        assert_eq!(initial.night_light_temperature, 4500);
        assert_eq!(initial.night_light_brightness, 0.5);
        assert_eq!(initial.output_scales.get("eDP-1"), Some(&OutputScaleSetting::Factor(1.25)));

        let patch = CompositorSettingsPatch {
            night_light_enabled: Some(true),
            touchpad_natural_scroll: Some(true),
            ..Default::default()
        };
        let updated = edit_compositor_config_file(&root_path, &patch).expect("patch root");
        let include_pos = updated.find(r#"include "base.kdl""#).unwrap();
        let night_pos = updated.find("night-light {").unwrap();
        assert!(night_pos > include_pos);

        let after = read_compositor_settings(&root_path).expect("re-read with includes");
        assert!(after.night_light_enabled);
        assert_eq!(after.night_light_temperature, 4500);
        assert!(after.touchpad_natural_scroll);
        assert_eq!(after.outer_gap, 16);
        assert_eq!(after.inner_gap, 6);
    }

    #[test]
    fn compositor_reader_detects_include_cycle() {
        let dir = TempDir::new("cycle");
        let a = dir.path().join("a.kdl");
        let b = dir.path().join("b.kdl");
        fs::write(&a, "include \"b.kdl\"\n").unwrap();
        fs::write(&b, "include \"a.kdl\"\n").unwrap();

        let err = read_compositor_settings(&a).unwrap_err();
        assert!(
            matches!(err, SettingsEditError::Include(_)),
            "expected Include cycle error, got {err:?}"
        );
    }

    #[test]
    fn compositor_patch_rejects_invalid_bounds() {
        let cases = [
            CompositorSettingsPatch { outer_gap: Some(200), ..Default::default() },
            CompositorSettingsPatch { inner_gap: Some(129), ..Default::default() },
            CompositorSettingsPatch { night_light_temperature: Some(500), ..Default::default() },
            CompositorSettingsPatch { night_light_brightness: Some(0.05), ..Default::default() },
            CompositorSettingsPatch {
                night_light_brightness: Some(f32::NAN),
                ..Default::default()
            },
            CompositorSettingsPatch {
                output_scales: BTreeMap::from([(
                    "DP-1".to_string(),
                    OutputScaleSetting::Factor(0.1),
                )]),
                ..Default::default()
            },
            CompositorSettingsPatch {
                output_scales: BTreeMap::from([(String::new(), OutputScaleSetting::Auto)]),
                ..Default::default()
            },
        ];

        for patch in cases {
            let err = apply_compositor_patch_to_str("", &patch).unwrap_err();
            assert!(
                matches!(err, SettingsEditError::InvalidValue { .. }),
                "expected InvalidValue, got {err:?}"
            );
        }
    }

    #[test]
    fn compositor_reader_handles_gap_clamping_and_i128_overflow() {
        let dir = TempDir::new("gaps");
        let cfg = dir.path().join("config.kdl");
        fs::write(&cfg, "general {\n    outer-gap -5\n    inner-gap 10\n    vrr \" AUTO \"\n}\n")
            .unwrap();
        let settings = read_compositor_settings(&cfg).expect("clamped gaps");
        assert_eq!(settings.outer_gap, 0);
        assert_eq!(settings.inner_gap, 10);
        assert_eq!(settings.vrr, VrrMode::Auto);

        fs::write(&cfg, "general {\n    outer-gap 99999999999999999999\n}\n").unwrap();
        let err = read_compositor_settings(&cfg).unwrap_err();
        assert!(
            matches!(err, SettingsEditError::InvalidValue { .. }),
            "expected InvalidValue on i128 overflow, got {err:?}"
        );
    }

    #[test]
    fn unified_shell_patch_preserves_compositor_sections_and_appends_after_include() {
        let source = "include \"base.kdl\"\ngeneral {\n    outer-gap 10\n}\n";
        let patch = ShellSettingsPatch {
            theme_preset: Some(ThemePreset::TokyoNight),
            switcher_style: Some(SwitcherStyle::Dock),
            ..Default::default()
        };

        let updated =
            apply_unified_shell_patch_to_str(source, &patch).expect("apply unified patch");

        assert!(updated.contains("include \"base.kdl\""));
        assert!(updated.contains("general {\n    outer-gap 10\n}"));
        let include_pos = updated.find("include \"base.kdl\"").unwrap();
        let shell_pos = updated.find("shell {").unwrap();
        assert!(shell_pos > include_pos);

        let (cfg, saw_shell) =
            crate::config::parse_unified_kdl(&updated).expect("parse unified kdl");
        assert!(saw_shell);
        assert_eq!(cfg.theme.preset, ThemePreset::TokyoNight);
        assert_eq!(cfg.switcher.style, SwitcherStyle::Dock);
    }

    #[test]
    fn unified_shell_patch_updates_existing_shell_block_in_place() {
        let source = r#"// User header comment
general {
    outer-gap 12
}

shell {
    // Keep bar comment
    bar position="bottom" height=38
    launcher layout="palette" terminal="foot -e"
}
"#;
        let patch = ShellSettingsPatch {
            bar_height: Some(44),
            theme_preset: Some(ThemePreset::GraphiteIce),
            launcher_terminal: Some(None),
            ..Default::default()
        };

        let updated =
            apply_unified_shell_patch_to_str(source, &patch).expect("update existing shell block");

        assert!(updated.contains("// User header comment"));
        assert!(updated.contains("// Keep bar comment"));
        assert!(updated.contains("general {\n    outer-gap 12\n}"));
        assert!(!updated.contains("terminal="));

        let (cfg, saw_shell) =
            crate::config::parse_unified_kdl(&updated).expect("parse unified kdl");
        assert!(saw_shell);
        assert_eq!(cfg.bar.position, BarPosition::Bottom);
        assert_eq!(cfg.bar.height, 44);
        assert_eq!(cfg.theme.preset, ThemePreset::GraphiteIce);
        assert_eq!(cfg.launcher.layout, LauncherLayout::Palette);
        assert_eq!(cfg.launcher.terminal, None);

        // Empty patch and terminal-removal-only patch without an existing `shell` block
        // must NOT create an empty `shell {}` block.
        let no_shell_source = "general {\n    outer-gap 8\n}\n";
        let after_noop =
            apply_unified_shell_patch_to_str(no_shell_source, &ShellSettingsPatch::default())
                .expect("noop patch");
        assert!(!after_noop.contains("shell"));
        let (_, saw_after_noop) = crate::config::parse_unified_kdl(&after_noop).unwrap();
        assert!(!saw_after_noop);

        let after_remove_only = apply_unified_shell_patch_to_str(
            no_shell_source,
            &ShellSettingsPatch { launcher_terminal: Some(None), ..Default::default() },
        )
        .expect("terminal removal without shell block");
        assert!(!after_remove_only.contains("shell"));
        let (_, saw_after_remove) = crate::config::parse_unified_kdl(&after_remove_only).unwrap();
        assert!(!saw_after_remove);
    }

    #[test]
    fn shell_patch_sets_switcher_animation_standalone_and_unified() {
        let standalone_out = apply_shell_patch_to_str(
            "",
            &ShellSettingsPatch {
                switcher_animation: Some(SwitcherAnimation::Glide),
                ..Default::default()
            },
        )
        .expect("standalone switcher animation patch");
        assert!(
            standalone_out.contains("animation=\"glide\"")
                || standalone_out.contains("animation=glide"),
            "unexpected standalone output: {standalone_out}"
        );
        let standalone_cfg = parse_kdl(&standalone_out).expect("parse standalone");
        assert_eq!(standalone_cfg.switcher.animation, SwitcherAnimation::Glide);

        let unified_source = "general {\n    outer-gap 8\n}\n";
        let unified_out = apply_unified_shell_patch_to_str(
            unified_source,
            &ShellSettingsPatch {
                switcher_animation: Some(SwitcherAnimation::Both),
                ..Default::default()
            },
        )
        .expect("unified switcher animation patch");
        assert!(
            unified_out.contains("animation=\"both\"") || unified_out.contains("animation=both"),
            "unexpected unified output: {unified_out}"
        );
        let (unified_cfg, saw_shell) =
            crate::config::parse_unified_kdl(&unified_out).expect("parse unified");
        assert!(saw_shell);
        assert_eq!(unified_cfg.switcher.animation, SwitcherAnimation::Both);
    }
}
