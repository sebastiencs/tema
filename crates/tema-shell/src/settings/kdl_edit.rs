use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use kdl::{KdlDocument, KdlEntry, KdlIdentifier, KdlNode, KdlNodeFormat, KdlValue};

use crate::config::{AnimationStyle, BarPosition, ConfigError, LauncherLayout, ThemePreset};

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

fn new_line_node(name: &str) -> KdlNode {
    let mut node = KdlNode::new(name);
    node.set_format(KdlNodeFormat { terminator: "\n".into(), ..Default::default() });
    node
}

fn find_or_append_top_node<'a>(doc: &'a mut KdlDocument, name: &str) -> &'a mut KdlNode {
    let target_key = normalize_shell_key(name);
    if let Some(idx) = doc
        .nodes()
        .iter()
        .rposition(|n| normalize_shell_key(n.name().value()) == target_key)
    {
        return &mut doc.nodes_mut()[idx];
    }

    ensure_last_node_terminated(doc);
    doc.nodes_mut().push(new_line_node(name));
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
    Ok(())
}

pub fn apply_shell_patch_to_str(
    source: &str,
    patch: &ShellSettingsPatch,
) -> Result<String, SettingsEditError> {
    validate_shell_patch(patch)?;
    let mut doc = parse_doc_v2(source)?;

    if let Some(preset) = patch.theme_preset {
        let node = find_or_append_top_node(&mut doc, "theme");
        upsert_property(node, "preset", KdlValue::String(theme_preset_str(preset).into()));
    }

    if patch.bar_position.is_some() || patch.bar_height.is_some() || patch.bar_radius.is_some() {
        let node = find_or_append_top_node(&mut doc, "bar");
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
        let node = find_or_append_top_node(&mut doc, "animations");
        upsert_property(node, "style", KdlValue::String(animation_style_str(style).into()));
    }

    if patch.launcher_layout.is_some()
        || patch.launcher_max_results.is_some()
        || patch.launcher_show_actions.is_some()
        || matches!(patch.launcher_terminal, Some(Some(_)))
    {
        let node = find_or_append_top_node(&mut doc, "launcher");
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
}
