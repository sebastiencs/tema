use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    path::{Path, PathBuf},
};

use {
    anyhow::{bail, Context},
    kdl::{KdlDocument, KdlNode, KdlValue},
};

use crate::{
    animation_config::{AnimationNodeFile, AnimationsConfigFile, BezierFile},
    config::{
        AccelProfileConfig, ActionFile, BlurConfigFile, BorderDecorationConfigFile,
        ClickMethodConfig, ColorManagementConfigFile, ConfigFile, DecorationsConfigFile,
        DeviceMatchFile, EffectsConfigFile, GeneralConfigFile, IdleConfigFile, IdleTimeoutFile,
        InputConfigFile, InputDeviceConfigFile, KeyboardConfigFile, MouseBindingAction,
        NightLightConfigFile, OpacityConfigFile, OutputColorFile, OutputConfigFile,
        OutputScaleSettingFile, PointerDeviceConfigFile, ScrollMethodConfig, SeatConfigFile,
        SessionManagementConfigFile, ShadowDecorationConfigFile, ShellThemePreset,
        TapButtonMapConfig, TilingConfigFile, TilingDragConfigFile, VirtualOutputConfigFile,
        XwaylandConfigFile,
    },
    window_rules::{WindowRuleFile, WindowRuleMode, WindowRuleWorkspace, WorkspaceRuleLayout},
};

const MAX_INCLUDE_DEPTH: usize = 16;

pub(crate) fn parse_config_file(input: &str) -> anyhow::Result<ConfigFile> {
    let doc = parse_doc(input)?;
    let mut config = ConfigFile::default();
    apply_doc(&doc, &mut config, IncludeContext::Disabled)?;
    Ok(config)
}

/// Parse a root config file's already-read `input` with `path` as the base for
/// resolving relative `include` paths. Returns the merged `ConfigFile` and the
/// deduplicated list of all included paths (including missing `optional=#true`
/// paths so `ConfigWatcher` can watch for their creation).
pub(crate) fn parse_config_file_from_path(
    path: &Path,
    input: &str,
) -> anyhow::Result<(ConfigFile, Vec<PathBuf>)> {
    parse_config_file_with_base(path, input)
}

/// Parse `input` resolving relative `include` paths against `base_file` (used both
/// for normal loading and for loading a cached snapshot with the original config dir).
pub(crate) fn parse_config_file_with_base(
    base_file: &Path,
    input: &str,
) -> anyhow::Result<(ConfigFile, Vec<PathBuf>)> {
    let mut config = ConfigFile::default();
    let mut active_stack = Vec::new();
    let mut included_paths = Vec::new();
    apply_file_recursive(base_file, input, 0, &mut active_stack, &mut included_paths, &mut config)?;
    Ok((config, included_paths))
}

/// Permissively parse `input` with relative `include`s resolved against `base_file`.
/// Returns `Err` ONLY on a fatal KDL syntax error in the root document (so startup
/// can fall back to the last-known-good snapshot). All semantic/schema/include errors
/// are collected into the returned `Vec<String>` while valid nodes are applied.
pub(crate) fn parse_config_file_with_base_permissive(
    base_file: &Path,
    input: &str,
) -> anyhow::Result<(ConfigFile, Vec<PathBuf>, Vec<String>)> {
    let doc = parse_doc(input)?;
    let mut config = ConfigFile::default();
    let mut active_stack =
        vec![std::fs::canonicalize(base_file).unwrap_or_else(|_| base_file.to_path_buf())];
    let mut included_paths = Vec::new();
    let mut errors = Vec::new();
    apply_doc_permissive(
        &doc,
        &mut config,
        base_file,
        0,
        &mut active_stack,
        &mut included_paths,
        &mut errors,
    );
    Ok((config, included_paths, errors))
}

fn single_node_doc(node: &KdlNode) -> KdlDocument {
    let mut doc = KdlDocument::new();
    doc.nodes_mut().push(node.clone());
    doc
}

fn apply_file_recursive_permissive(
    path: &Path,
    input: &str,
    depth: usize,
    active_stack: &mut Vec<PathBuf>,
    included_paths: &mut Vec<PathBuf>,
    config: &mut ConfigFile,
    errors: &mut Vec<String>,
) {
    if depth > MAX_INCLUDE_DEPTH {
        errors.push(format!("include depth exceeded maximum ({MAX_INCLUDE_DEPTH})"));
        return;
    }

    let canonical_key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if active_stack.contains(&canonical_key) {
        errors.push(format!("circular config include detected: `{}`", path.display()));
        return;
    }

    active_stack.push(canonical_key);
    match parse_doc(input) {
        Ok(doc) => {
            apply_doc_permissive(&doc, config, path, depth, active_stack, included_paths, errors)
        }
        Err(err) => errors.push(format!("failed to parse `{}`: {err:#}", path.display())),
    }
    active_stack.pop();
}

fn apply_block_children_permissive<T>(
    node: &KdlNode,
    section: &str,
    seen_sections: &mut BTreeSet<String>,
    repeatable_child: Option<&str>,
    out: &mut T,
    errors: &mut Vec<String>,
    mut parse_fn: impl FnMut(&KdlDocument, &mut T) -> anyhow::Result<()>,
) {
    if let Err(err) = mark_seen(seen_sections, section, "config") {
        errors.push(format!("{err:#}"));
        return;
    }
    let children = match require_block(node, section) {
        Ok(children) => children,
        Err(err) => {
            errors.push(format!("{err:#}"));
            return;
        }
    };
    let mut seen_keys = BTreeSet::new();
    for child in children.nodes() {
        let child_name = child.name().value();
        if repeatable_child != Some(child_name) {
            if let Err(err) = mark_seen(&mut seen_keys, child_name, section) {
                errors.push(format!("{err:#}"));
                continue;
            }
        }
        let single = single_node_doc(child);
        if let Err(err) = parse_fn(&single, out) {
            errors.push(format!("{err:#}"));
        }
    }
}

fn apply_action_bindings_permissive(
    node: &KdlNode,
    section: &str,
    seen_sections: &mut BTreeSet<String>,
    out: &mut BTreeMap<String, ActionFile>,
    errors: &mut Vec<String>,
) {
    if let Err(err) = mark_seen(seen_sections, section, "config") {
        errors.push(format!("{err:#}"));
        return;
    }
    let children = match require_block(node, section) {
        Ok(children) => children,
        Err(err) => {
            errors.push(format!("{err:#}"));
            return;
        }
    };
    let mut seen_keys = BTreeSet::new();
    for child in children.nodes() {
        let key = child.name().value();
        if let Err(err) = mark_seen(&mut seen_keys, key, section) {
            errors.push(format!("{err:#}"));
            continue;
        }
        let single = single_node_doc(child);
        if let Err(err) = parse_action_bindings_map(&single, section, out) {
            errors.push(format!("{err:#}"));
        }
    }
}

fn apply_doc_permissive(
    doc: &KdlDocument,
    config: &mut ConfigFile,
    base_file: &Path,
    depth: usize,
    active_stack: &mut Vec<PathBuf>,
    included_paths: &mut Vec<PathBuf>,
    errors: &mut Vec<String>,
) {
    let mut seen_sections = BTreeSet::new();
    let mut seen_outputs = BTreeSet::new();
    let mut seen_virtual_outputs = BTreeSet::new();
    let mut seen_seats = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        match name {
            "include" => {
                let (raw_path, optional) = match parse_include_node(node) {
                    Ok(v) => v,
                    Err(err) => {
                        errors.push(format!("{err:#}"));
                        continue;
                    }
                };
                let target_path = match resolve_include_path(base_file, &raw_path) {
                    Ok(p) => p,
                    Err(err) => {
                        errors.push(format!("{err:#}"));
                        continue;
                    }
                };
                if !included_paths.iter().any(|p| p == &target_path) {
                    included_paths.push(target_path.clone());
                }
                let child_input = match std::fs::read_to_string(&target_path) {
                    Ok(contents) => contents,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound && optional => {
                        continue;
                    }
                    Err(err) => {
                        errors.push(format!(
                            "failed to read config include `{}` (included from `{}`): {err}",
                            target_path.display(),
                            base_file.display()
                        ));
                        continue;
                    }
                };
                apply_file_recursive_permissive(
                    &target_path,
                    &child_input,
                    depth + 1,
                    active_stack,
                    included_paths,
                    config,
                    errors,
                );
            }
            "general" => apply_block_children_permissive(
                node,
                "general",
                &mut seen_sections,
                Some("exec-once"),
                &mut config.general,
                errors,
                parse_general,
            ),
            "xwayland" => apply_block_children_permissive(
                node,
                "xwayland",
                &mut seen_sections,
                None,
                &mut config.xwayland,
                errors,
                parse_xwayland,
            ),
            "session-management" => apply_block_children_permissive(
                node,
                "session-management",
                &mut seen_sections,
                None,
                &mut config.session_management,
                errors,
                parse_session_management,
            ),
            "color-management" => apply_block_children_permissive(
                node,
                "color-management",
                &mut seen_sections,
                None,
                &mut config.color_management,
                errors,
                parse_color_management,
            ),
            "night-light" => apply_block_children_permissive(
                node,
                "night-light",
                &mut seen_sections,
                None,
                &mut config.night_light,
                errors,
                parse_night_light,
            ),
            "tiling" => apply_block_children_permissive(
                node,
                "tiling",
                &mut seen_sections,
                None,
                &mut config.tiling,
                errors,
                parse_tiling,
            ),
            "decorations" => apply_block_children_permissive(
                node,
                "decorations",
                &mut seen_sections,
                None,
                &mut config.decorations,
                errors,
                parse_decorations,
            ),
            "effects" => apply_block_children_permissive(
                node,
                "effects",
                &mut seen_sections,
                None,
                &mut config.effects,
                errors,
                parse_effects,
            ),
            "input" => apply_block_children_permissive(
                node,
                "input",
                &mut seen_sections,
                Some("device"),
                &mut config.input,
                errors,
                parse_input,
            ),
            "animations" => {
                if let Err(err) = mark_seen(&mut seen_sections, name, "config") {
                    errors.push(format!("{err:#}"));
                    continue;
                }
                let children = match require_block(node, "animations") {
                    Ok(children) => children,
                    Err(err) => {
                        errors.push(format!("{err:#}"));
                        continue;
                    }
                };
                let mut block = AnimationsConfigFile::default();
                let mut seen_beziers = BTreeSet::new();
                let mut seen_keys = BTreeSet::new();
                for child in children.nodes() {
                    let child_name = child.name().value();
                    if child_name == "bezier" {
                        let bezier_name = positional_values(child)
                            .first()
                            .and_then(|v| v.as_string())
                            .map(str::to_string);
                        if let Some(ref bname) = bezier_name {
                            if seen_beziers.contains(bname) {
                                errors.push(format!("duplicate `{bname}` in `animations.bezier`"));
                                continue;
                            }
                        }
                        let single = single_node_doc(child);
                        if let Err(err) = parse_animations_doc(&single, &mut block) {
                            errors.push(format!("{err:#}"));
                            continue;
                        }
                        if let Some(bname) = bezier_name {
                            seen_beziers.insert(bname);
                        }
                    } else {
                        if let Err(err) = mark_seen(&mut seen_keys, child_name, "animations") {
                            errors.push(format!("{err:#}"));
                            continue;
                        }
                        let single = single_node_doc(child);
                        if let Err(err) = parse_animations_doc(&single, &mut block) {
                            errors.push(format!("{err:#}"));
                        }
                    }
                }
                config.animations.overlay_from(block);
            }
            "output" => {
                let connector = match single_positional_string(node, "output") {
                    Ok(c) => c,
                    Err(err) => {
                        errors.push(format!("{err:#}"));
                        continue;
                    }
                };
                if let Err(err) = mark_seen(&mut seen_outputs, &connector, "output") {
                    errors.push(format!("{err:#}"));
                    continue;
                }
                let ctx = format!("output.{connector}");
                let children = match require_children(node, &ctx) {
                    Ok(children) => children,
                    Err(err) => {
                        errors.push(format!("{err:#}"));
                        continue;
                    }
                };
                let mut seen_keys = BTreeSet::new();
                for child in children.nodes() {
                    let child_name = child.name().value();
                    if let Err(err) = mark_seen(&mut seen_keys, child_name, &ctx) {
                        errors.push(format!("{err:#}"));
                        continue;
                    }
                    let single = single_node_doc(child);
                    if let Err(err) = parse_output(&single, &connector, &mut config.output) {
                        errors.push(format!("{err:#}"));
                    }
                }
            }
            "virtual-output" => {
                let vo_name = match single_positional_string(node, "virtual-output") {
                    Ok(name) => name,
                    Err(err) => {
                        errors.push(format!("{err:#}"));
                        continue;
                    }
                };
                if vo_name.trim().is_empty() {
                    errors.push("virtual-output name must not be empty".to_string());
                    continue;
                }
                if let Err(err) = mark_seen(&mut seen_virtual_outputs, &vo_name, "virtual-output") {
                    errors.push(format!("{err:#}"));
                    continue;
                }
                let ctx = format!("virtual-output.{vo_name}");
                let children = match require_children(node, &ctx) {
                    Ok(children) => children,
                    Err(err) => {
                        errors.push(format!("{err:#}"));
                        continue;
                    }
                };
                let mut entry = VirtualOutputConfigFile {
                    name: vo_name.clone(),
                    mode: None,
                    scale: None,
                    position: None,
                    mirror: None,
                };
                let mut seen_keys = BTreeSet::new();
                for child in children.nodes() {
                    let child_name = child.name().value();
                    if let Err(err) = mark_seen(&mut seen_keys, child_name, &ctx) {
                        errors.push(format!("{err:#}"));
                        continue;
                    }
                    let single = single_node_doc(child);
                    if let Err(err) = parse_virtual_output(&single, &vo_name, &mut entry) {
                        errors.push(format!("{err:#}"));
                    }
                }
                if let Some(existing) = config
                    .virtual_outputs
                    .iter_mut()
                    .find(|vo| vo.name == vo_name)
                {
                    *existing = entry;
                } else {
                    config.virtual_outputs.push(entry);
                }
            }
            "seat" => {
                let seat_name = match single_positional_string(node, "seat") {
                    Ok(name) => name,
                    Err(err) => {
                        errors.push(format!("{err:#}"));
                        continue;
                    }
                };
                if !seen_seats.insert(seat_name.clone()) {
                    errors.push(format!("duplicate [[seat]] `{seat_name}`"));
                    continue;
                }
                let seat_ctx = format!("seat.{seat_name}");
                let devices = match node.children() {
                    Some(children) => match parse_seat_devices(children, &seat_ctx) {
                        Ok(devices) => devices,
                        Err(err) => {
                            errors.push(format!("{err:#}"));
                            continue;
                        }
                    },
                    None => Vec::new(),
                };
                let entry = SeatConfigFile { name: seat_name.clone(), devices };
                if let Some(existing) = config.seat.iter_mut().find(|s| s.name == seat_name) {
                    *existing = entry;
                } else {
                    config.seat.push(entry);
                }
            }
            "binds" => apply_action_bindings_permissive(
                node,
                "binds",
                &mut seen_sections,
                &mut config.bindings,
                errors,
            ),
            "mouse-binds" => {
                if let Err(err) = mark_seen(&mut seen_sections, "mouse-binds", "config") {
                    errors.push(format!("{err:#}"));
                    continue;
                }
                let children = match require_block(node, "mouse-binds") {
                    Ok(children) => children,
                    Err(err) => {
                        errors.push(format!("{err:#}"));
                        continue;
                    }
                };
                let mut seen_keys = BTreeSet::new();
                for child in children.nodes() {
                    let key = child.name().value();
                    if let Err(err) = mark_seen(&mut seen_keys, key, "mouse-binds") {
                        errors.push(format!("{err:#}"));
                        continue;
                    }
                    let single = single_node_doc(child);
                    if let Err(err) = parse_mouse_binds(&single, &mut config.mouse_bindings) {
                        errors.push(format!("{err:#}"));
                    }
                }
            }
            "gestures" => apply_action_bindings_permissive(
                node,
                "gestures",
                &mut seen_sections,
                &mut config.gestures,
                errors,
            ),
            "idle" => {
                if let Err(err) = mark_seen(&mut seen_sections, name, "config") {
                    errors.push(format!("{err:#}"));
                    continue;
                }
                let children = match require_block(node, "idle") {
                    Ok(children) => children,
                    Err(err) => {
                        errors.push(format!("{err:#}"));
                        continue;
                    }
                };
                let mut seen_keys = BTreeSet::new();
                let mut file_timeouts = Vec::new();
                for child in children.nodes() {
                    let child_name = child.name().value();
                    let ctx = format!("idle.{child_name}");
                    match child_name {
                        "before-sleep" | "after-sleep" | "on-lock" | "on-unlock" => {
                            if let Err(err) = mark_seen(&mut seen_keys, child_name, "idle") {
                                errors.push(format!("{err:#}"));
                                continue;
                            }
                            match parse_action_block(child, &ctx) {
                                Ok(action) => match child_name {
                                    "before-sleep" => config.idle.before_sleep = Some(action),
                                    "after-sleep" => config.idle.after_sleep = Some(action),
                                    "on-lock" => config.idle.on_lock = Some(action),
                                    "on-unlock" => config.idle.on_unlock = Some(action),
                                    _ => unreachable!(),
                                },
                                Err(err) => errors.push(format!("{err:#}")),
                            }
                        }
                        "timeout" => match parse_idle_timeout(child) {
                            Ok(timeout) => file_timeouts.push(timeout),
                            Err(err) => errors.push(format!("{err:#}")),
                        },
                        other => errors.push(format!("unknown node `{other}` in `idle`")),
                    }
                }
                if !file_timeouts.is_empty() {
                    config.idle.timeouts = file_timeouts;
                }
            }
            "shell" => {
                if let Err(err) = mark_seen(&mut seen_sections, name, "config") {
                    errors.push(format!("{err:#}"));
                    continue;
                }
                match require_block(node, "shell") {
                    Ok(children) => {
                        if let Some(preset) = parse_shell_theme_preset(children) {
                            config.general.shell_theme_preset = preset;
                        }
                    }
                    Err(err) => errors.push(format!("{err:#}")),
                }
            }
            "window-rule" => match parse_window_rule(node) {
                Ok(rule) => config.window_rules.push(rule),
                Err(err) => errors.push(format!("{err:#}")),
            },
            other => errors.push(format!("unknown top-level config section `{other}`")),
        }
    }
}

enum IncludeContext<'a> {
    Disabled,
    Active {
        base_file: &'a Path,
        depth: usize,
        active_stack: &'a mut Vec<PathBuf>,
        included_paths: &'a mut Vec<PathBuf>,
    },
}

fn apply_file_recursive(
    path: &Path,
    input: &str,
    depth: usize,
    active_stack: &mut Vec<PathBuf>,
    included_paths: &mut Vec<PathBuf>,
    config: &mut ConfigFile,
) -> anyhow::Result<()> {
    if depth > MAX_INCLUDE_DEPTH {
        bail!("include depth exceeded maximum ({MAX_INCLUDE_DEPTH})");
    }

    let canonical_key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if active_stack.contains(&canonical_key) {
        bail!("circular config include detected: `{}`", path.display());
    }

    active_stack.push(canonical_key);
    let result = (|| {
        let doc = parse_doc(input)?;
        apply_doc(
            &doc,
            config,
            IncludeContext::Active { base_file: path, depth, active_stack, included_paths },
        )
    })();
    active_stack.pop();
    result
}

fn apply_doc(
    doc: &KdlDocument,
    config: &mut ConfigFile,
    mut include_ctx: IncludeContext<'_>,
) -> anyhow::Result<()> {
    let mut seen_sections = BTreeSet::new();
    let mut seen_outputs = BTreeSet::new();
    let mut seen_virtual_outputs = BTreeSet::new();
    let mut seen_seats = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        match name {
            "include" => match &mut include_ctx {
                IncludeContext::Disabled => {
                    bail!("`include` directive requires loading config from a file path");
                }
                IncludeContext::Active { base_file, depth, active_stack, included_paths } => {
                    let (raw_path, optional) = parse_include_node(node)?;
                    let target_path = resolve_include_path(base_file, &raw_path)?;
                    if !included_paths.iter().any(|p| p == &target_path) {
                        included_paths.push(target_path.clone());
                    }
                    let child_input = match std::fs::read_to_string(&target_path) {
                        Ok(contents) => contents,
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound && optional => {
                            continue;
                        }
                        Err(err) => {
                            bail!(
                                "failed to read config include `{}` (included from `{}`): {err}",
                                target_path.display(),
                                base_file.display()
                            );
                        }
                    };
                    apply_file_recursive(
                        &target_path,
                        &child_input,
                        *depth + 1,
                        active_stack,
                        included_paths,
                        config,
                    )?;
                }
            },
            "general" => {
                mark_seen(&mut seen_sections, name, "config")?;
                let children = require_block(node, "general")?;
                parse_general(children, &mut config.general)?;
            }
            "xwayland" => {
                mark_seen(&mut seen_sections, name, "config")?;
                let children = require_block(node, "xwayland")?;
                parse_xwayland(children, &mut config.xwayland)?;
            }
            "session-management" => {
                mark_seen(&mut seen_sections, name, "config")?;
                let children = require_block(node, "session-management")?;
                parse_session_management(children, &mut config.session_management)?;
            }
            "color-management" => {
                mark_seen(&mut seen_sections, name, "config")?;
                let children = require_block(node, "color-management")?;
                parse_color_management(children, &mut config.color_management)?;
            }
            "night-light" => {
                mark_seen(&mut seen_sections, name, "config")?;
                let children = require_block(node, "night-light")?;
                parse_night_light(children, &mut config.night_light)?;
            }
            "tiling" => {
                mark_seen(&mut seen_sections, name, "config")?;
                let children = require_block(node, "tiling")?;
                parse_tiling(children, &mut config.tiling)?;
            }
            "decorations" => {
                mark_seen(&mut seen_sections, name, "config")?;
                let children = require_block(node, "decorations")?;
                parse_decorations(children, &mut config.decorations)?;
            }
            "effects" => {
                mark_seen(&mut seen_sections, name, "config")?;
                let children = require_block(node, "effects")?;
                parse_effects(children, &mut config.effects)?;
            }
            "animations" => {
                mark_seen(&mut seen_sections, name, "config")?;
                let children = require_block(node, "animations")?;
                let mut block = AnimationsConfigFile::default();
                parse_animations_doc(children, &mut block)?;
                config.animations.overlay_from(block);
            }
            "output" => {
                let connector = single_positional_string(node, "output")?;
                mark_seen(&mut seen_outputs, &connector, "output")?;
                let ctx = format!("output.{connector}");
                let children = require_children(node, &ctx)?;
                parse_output(children, &connector, &mut config.output)?;
            }
            "virtual-output" => {
                let vo_name = single_positional_string(node, "virtual-output")?;
                if vo_name.trim().is_empty() {
                    bail!("virtual-output name must not be empty");
                }
                mark_seen(&mut seen_virtual_outputs, &vo_name, "virtual-output")?;
                let ctx = format!("virtual-output.{vo_name}");
                let children = require_children(node, &ctx)?;
                let mut entry = VirtualOutputConfigFile {
                    name: vo_name.clone(),
                    mode: None,
                    scale: None,
                    position: None,
                    mirror: None,
                };
                parse_virtual_output(children, &vo_name, &mut entry)?;
                if let Some(existing) = config
                    .virtual_outputs
                    .iter_mut()
                    .find(|vo| vo.name == vo_name)
                {
                    *existing = entry;
                } else {
                    config.virtual_outputs.push(entry);
                }
            }
            "input" => {
                mark_seen(&mut seen_sections, name, "config")?;
                let children = require_block(node, "input")?;
                parse_input(children, &mut config.input)?;
            }
            "seat" => {
                let seat_name = single_positional_string(node, "seat")?;
                if !seen_seats.insert(seat_name.clone()) {
                    bail!("duplicate [[seat]] `{seat_name}`");
                }
                let seat_ctx = format!("seat.{seat_name}");
                let devices = match node.children() {
                    Some(children) => parse_seat_devices(children, &seat_ctx)?,
                    None => Vec::new(),
                };
                let entry = SeatConfigFile { name: seat_name.clone(), devices };
                if let Some(existing) = config.seat.iter_mut().find(|s| s.name == seat_name) {
                    *existing = entry;
                } else {
                    config.seat.push(entry);
                }
            }
            "binds" => {
                mark_seen(&mut seen_sections, name, "config")?;
                let children = require_block(node, "binds")?;
                parse_action_bindings_map(children, "binds", &mut config.bindings)?;
            }
            "mouse-binds" => {
                mark_seen(&mut seen_sections, name, "config")?;
                let children = require_block(node, "mouse-binds")?;
                parse_mouse_binds(children, &mut config.mouse_bindings)?;
            }
            "gestures" => {
                mark_seen(&mut seen_sections, name, "config")?;
                let children = require_block(node, "gestures")?;
                parse_action_bindings_map(children, "gestures", &mut config.gestures)?;
            }
            "idle" => {
                mark_seen(&mut seen_sections, name, "config")?;
                let children = require_block(node, "idle")?;
                parse_idle(children, &mut config.idle)?;
            }
            "shell" => {
                mark_seen(&mut seen_sections, name, "config")?;
                let children = require_block(node, "shell")?;
                if let Some(preset) = parse_shell_theme_preset(children) {
                    config.general.shell_theme_preset = preset;
                }
            }
            "window-rule" => {
                config.window_rules.push(parse_window_rule(node)?);
            }
            other => bail!("unknown top-level config section `{other}`"),
        }
    }

    Ok(())
}

fn parse_shell_theme_preset_value(raw: &str) -> Option<ShellThemePreset> {
    match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "clear_navy" => Some(ShellThemePreset::ClearNavy),
        "graphite_ice" => Some(ShellThemePreset::GraphiteIce),
        "tokyo_night" => Some(ShellThemePreset::TokyoNight),
        _ => None,
    }
}

fn parse_shell_theme_preset(children: &KdlDocument) -> Option<ShellThemePreset> {
    let mut resolved = None;
    for node in children.nodes() {
        if node.name().value() != "theme" {
            continue;
        }
        let inline_entry = node
            .entries()
            .iter()
            .rev()
            .find(|entry| entry.name().is_some_and(|prop| prop.value() == "preset"));
        let preset = if let Some(entry) = inline_entry {
            entry
                .value()
                .as_string()
                .and_then(parse_shell_theme_preset_value)
        } else {
            node.children().and_then(|theme_children| {
                let mut found = None;
                for child in theme_children.nodes() {
                    if child.name().value() != "preset" {
                        continue;
                    }
                    if let [value] = positional_values(child).as_slice() {
                        if let Some(preset) =
                            value.as_string().and_then(parse_shell_theme_preset_value)
                        {
                            found = Some(preset);
                        }
                    }
                }
                found
            })
        };
        if let Some(preset) = preset {
            resolved = Some(preset);
        }
    }
    resolved
}

fn parse_include_node(node: &KdlNode) -> anyhow::Result<(String, bool)> {
    let ctx = "include";
    reject_children(node, ctx)?;
    let args = positional_values(node);
    if args.len() != 1 {
        bail!("expected exactly 1 positional argument in `{ctx}`, got {}", args.len());
    }
    let raw_path = args[0]
        .as_string()
        .ok_or_else(|| anyhow::anyhow!("expected string in `{ctx}`"))?;
    if raw_path.is_empty() {
        bail!("`include` path must not be empty");
    }

    let mut optional = false;
    let mut seen_props = BTreeSet::new();
    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            continue;
        };
        let key = prop.value();
        mark_seen(&mut seen_props, key, ctx)?;
        match key {
            "optional" => {
                optional = entry.value().as_bool().ok_or_else(|| {
                    anyhow::anyhow!(
                        "expected boolean (#true or #false) for property `{key}` in `{ctx}`"
                    )
                })?;
            }
            other => bail!("unknown property `{other}` in `{ctx}`"),
        }
    }

    Ok((raw_path.to_string(), optional))
}

fn resolve_include_path(base_file: &Path, raw: &str) -> anyhow::Result<PathBuf> {
    let home = std::env::var_os("HOME");
    resolve_include_path_with_home(base_file, raw, home.as_deref())
}

fn resolve_include_path_with_home(
    base_file: &Path,
    raw: &str,
    home: Option<&OsStr>,
) -> anyhow::Result<PathBuf> {
    if raw == "~" || raw.starts_with("~/") {
        let home = home.filter(|h| !h.is_empty()).ok_or_else(|| {
            anyhow::anyhow!("cannot expand `~` in include `{raw}`: HOME is not set")
        })?;
        let home_path = Path::new(home);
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

#[cfg(test)]
pub(crate) fn parse_animations_config_file(input: &str) -> anyhow::Result<AnimationsConfigFile> {
    let doc = parse_doc(input)?;
    let mut out = AnimationsConfigFile::default();
    parse_animations_doc(&doc, &mut out)?;
    Ok(out)
}

fn parse_doc(input: &str) -> anyhow::Result<KdlDocument> {
    KdlDocument::parse_v2(input).map_err(|err| {
        let details = err
            .diagnostics
            .iter()
            .filter_map(|diag| {
                diag.message
                    .as_deref()
                    .or(diag.label.as_deref())
                    .map(str::to_string)
            })
            .collect::<Vec<_>>()
            .join("; ");
        if details.is_empty() {
            anyhow::anyhow!("failed to parse KDL v2 document")
        } else {
            anyhow::anyhow!("failed to parse KDL v2 document: {details}")
        }
    })
}

fn reject_properties(node: &KdlNode, ctx: &str) -> anyhow::Result<()> {
    if let Some(entry) = node.entries().iter().find(|e| e.name().is_some()) {
        let prop = entry.name().map(|id| id.value()).unwrap_or("<unknown>");
        bail!("unexpected property `{prop}` in `{ctx}`");
    }
    Ok(())
}

fn reject_args(node: &KdlNode, ctx: &str) -> anyhow::Result<()> {
    if node.entries().iter().any(|e| e.name().is_none()) {
        bail!("unexpected positional argument in `{ctx}`");
    }
    Ok(())
}

fn reject_children(node: &KdlNode, ctx: &str) -> anyhow::Result<()> {
    if node.children().is_some() {
        bail!("unexpected child block in `{ctx}`");
    }
    Ok(())
}

fn require_children<'a>(node: &'a KdlNode, ctx: &str) -> anyhow::Result<&'a KdlDocument> {
    node.children()
        .ok_or_else(|| anyhow::anyhow!("missing child block in `{ctx}`"))
}

fn require_block<'a>(node: &'a KdlNode, ctx: &str) -> anyhow::Result<&'a KdlDocument> {
    reject_args(node, ctx)?;
    reject_properties(node, ctx)?;
    require_children(node, ctx)
}

fn positional_values(node: &KdlNode) -> Vec<&KdlValue> {
    node.entries()
        .iter()
        .filter(|e| e.name().is_none())
        .map(|e| e.value())
        .collect()
}

fn single_value<'a>(node: &'a KdlNode, ctx: &str) -> anyhow::Result<&'a KdlValue> {
    reject_properties(node, ctx)?;
    reject_children(node, ctx)?;
    let args = positional_values(node);
    if args.len() != 1 {
        bail!("expected exactly 1 positional argument in `{ctx}`, got {}", args.len());
    }
    Ok(args[0])
}

fn single_positional_string(node: &KdlNode, ctx: &str) -> anyhow::Result<String> {
    reject_properties(node, ctx)?;
    let args = positional_values(node);
    if args.len() != 1 {
        bail!("expected exactly 1 positional argument in `{ctx}`, got {}", args.len());
    }
    args[0]
        .as_string()
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("expected string in `{ctx}`"))
}

fn single_string(node: &KdlNode, ctx: &str) -> anyhow::Result<String> {
    let value = single_value(node, ctx)?;
    value
        .as_string()
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("expected string in `{ctx}`"))
}

fn single_bool(node: &KdlNode, ctx: &str) -> anyhow::Result<bool> {
    let value = single_value(node, ctx)?;
    value
        .as_bool()
        .ok_or_else(|| anyhow::anyhow!("expected boolean (#true or #false) in `{ctx}`"))
}

fn single_i32(node: &KdlNode, ctx: &str) -> anyhow::Result<i32> {
    let value = single_value(node, ctx)?;
    let int = value
        .as_integer()
        .ok_or_else(|| anyhow::anyhow!("expected integer in `{ctx}`"))?;
    i32::try_from(int).map_err(|_| anyhow::anyhow!("integer {int} out of range for i32 in `{ctx}`"))
}

fn single_u32(node: &KdlNode, ctx: &str) -> anyhow::Result<u32> {
    let value = single_value(node, ctx)?;
    let int = value
        .as_integer()
        .ok_or_else(|| anyhow::anyhow!("expected non-negative integer in `{ctx}`"))?;
    u32::try_from(int).map_err(|_| anyhow::anyhow!("integer {int} out of range for u32 in `{ctx}`"))
}

fn single_u8(node: &KdlNode, ctx: &str) -> anyhow::Result<u8> {
    let value = single_value(node, ctx)?;
    let int = value
        .as_integer()
        .ok_or_else(|| anyhow::anyhow!("expected integer in 0..=255 in `{ctx}`"))?;
    u8::try_from(int).map_err(|_| anyhow::anyhow!("integer {int} out of range for u8 in `{ctx}`"))
}

fn value_as_u64(value: &KdlValue, ctx: &str) -> anyhow::Result<u64> {
    let int = value
        .as_integer()
        .ok_or_else(|| anyhow::anyhow!("expected non-negative integer in `{ctx}`"))?;
    u64::try_from(int).map_err(|_| anyhow::anyhow!("integer {int} out of range for u64 in `{ctx}`"))
}

fn value_as_f64(value: &KdlValue, ctx: &str) -> anyhow::Result<f64> {
    match value {
        KdlValue::Float(f) => Ok(*f),
        KdlValue::Integer(i) => Ok(*i as f64),
        _ => bail!("expected number in `{ctx}`"),
    }
}

fn single_f64(node: &KdlNode, ctx: &str) -> anyhow::Result<f64> {
    let value = single_value(node, ctx)?;
    value_as_f64(value, ctx)
}

fn value_as_f32(value: &KdlValue, ctx: &str) -> anyhow::Result<f32> {
    let v = value_as_f64(value, ctx)?;
    let cast = v as f32;
    if v.is_finite() && !cast.is_finite() {
        bail!("number {v} overflows f32 in `{ctx}`");
    }
    Ok(cast)
}

fn single_f32(node: &KdlNode, ctx: &str) -> anyhow::Result<f32> {
    let value = single_value(node, ctx)?;
    value_as_f32(value, ctx)
}

fn mark_seen(seen: &mut BTreeSet<String>, key: &str, ctx: &str) -> anyhow::Result<()> {
    if !seen.insert(key.to_string()) {
        bail!("duplicate `{key}` in `{ctx}`");
    }
    Ok(())
}

fn parse_general(doc: &KdlDocument, out: &mut GeneralConfigFile) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        let ctx = format!("general.{name}");
        match name {
            "cursor-theme" => {
                mark_seen(&mut seen, name, "general")?;
                out.cursor_theme = single_string(node, &ctx)?;
            }
            "cursor-size" => {
                mark_seen(&mut seen, name, "general")?;
                out.cursor_size = single_u32(node, &ctx)?;
            }
            "outer-gap" => {
                mark_seen(&mut seen, name, "general")?;
                out.outer_gap = single_i32(node, &ctx)?;
            }
            "inner-gap" => {
                mark_seen(&mut seen, name, "general")?;
                out.inner_gap = single_i32(node, &ctx)?;
            }
            "renderer" => {
                mark_seen(&mut seen, name, "general")?;
                out.renderer = single_string(node, &ctx)?;
            }
            "import-environment" => {
                mark_seen(&mut seen, name, "general")?;
                out.import_environment = single_bool(node, &ctx)?;
            }
            "allow-tearing" => {
                mark_seen(&mut seen, name, "general")?;
                out.allow_tearing = single_bool(node, &ctx)?;
            }
            "send-content-type" => {
                mark_seen(&mut seen, name, "general")?;
                out.send_content_type = single_bool(node, &ctx)?;
            }
            "fullscreen-hides-top-layer" => {
                mark_seen(&mut seen, name, "general")?;
                out.fullscreen_hides_top_layer = single_bool(node, &ctx)?;
            }
            "vrr" => {
                mark_seen(&mut seen, name, "general")?;
                out.vrr = single_string(node, &ctx)?;
            }
            "drr" => {
                mark_seen(&mut seen, name, "general")?;
                out.drr = single_string(node, &ctx)?;
            }
            "drr-idle-ms" => {
                mark_seen(&mut seen, name, "general")?;
                out.drr_idle_ms = single_u32(node, &ctx)?;
            }
            "supersample-2x" => {
                mark_seen(&mut seen, name, "general")?;
                out.supersample_2x = single_string(node, &ctx)?;
            }
            "supersample-filter" => {
                mark_seen(&mut seen, name, "general")?;
                out.supersample_filter = single_string(node, &ctx)?;
            }
            "workspaces" => {
                mark_seen(&mut seen, name, "general")?;
                out.workspaces = single_u32(node, &ctx)? as usize;
            }
            "anr-timeout-ms" => {
                mark_seen(&mut seen, name, "general")?;
                out.anr_timeout_ms = single_u32(node, &ctx)?;
            }
            "exec-once" => {
                reject_properties(node, &ctx)?;
                reject_children(node, &ctx)?;
                let args = positional_values(node);
                if args.is_empty() {
                    bail!("`general.exec-once` requires at least 1 string argument");
                }
                for arg in args {
                    let cmd = arg
                        .as_string()
                        .ok_or_else(|| anyhow::anyhow!("expected string in `{ctx}`"))?;
                    out.exec_once.push(cmd.to_string());
                }
            }
            other => bail!("unknown node `{other}` in `general`"),
        }
    }

    Ok(())
}

fn parse_xwayland(doc: &KdlDocument, out: &mut XwaylandConfigFile) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        let ctx = format!("xwayland.{name}");
        mark_seen(&mut seen, name, "xwayland")?;
        match name {
            "enabled" => out.enabled = single_bool(node, &ctx)?,
            "scaling-mode" => out.scaling_mode = single_string(node, &ctx)?,
            other => bail!("unknown node `{other}` in `xwayland`"),
        }
    }

    Ok(())
}

fn parse_session_management(
    doc: &KdlDocument,
    out: &mut SessionManagementConfigFile,
) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        let ctx = format!("session-management.{name}");
        mark_seen(&mut seen, name, "session-management")?;
        match name {
            "enabled" => out.enabled = single_bool(node, &ctx)?,
            other => bail!("unknown node `{other}` in `session-management`"),
        }
    }

    Ok(())
}

fn parse_color_management(
    doc: &KdlDocument,
    out: &mut ColorManagementConfigFile,
) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        let ctx = format!("color-management.{name}");
        mark_seen(&mut seen, name, "color-management")?;
        match name {
            "enabled" => out.enabled = single_bool(node, &ctx)?,
            other => bail!("unknown node `{other}` in `color-management`"),
        }
    }

    Ok(())
}

fn parse_night_light(doc: &KdlDocument, out: &mut NightLightConfigFile) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        let ctx = format!("night-light.{name}");
        mark_seen(&mut seen, name, "night-light")?;
        match name {
            "enabled" => out.enabled = Some(single_bool(node, &ctx)?),
            "temperature" => out.temperature = Some(single_u32(node, &ctx)?),
            "night-brightness" => out.night_brightness = Some(single_f32(node, &ctx)?),
            other => bail!("unknown node `{other}` in `night-light`"),
        }
    }

    Ok(())
}

fn parse_tiling(doc: &KdlDocument, out: &mut TilingConfigFile) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        mark_seen(&mut seen, name, "tiling")?;
        match name {
            "drag" => {
                let children = require_block(node, "tiling.drag")?;
                parse_tiling_drag(children, &mut out.drag)?;
            }
            other => bail!("unknown node `{other}` in `tiling`"),
        }
    }

    Ok(())
}

fn parse_tiling_drag(doc: &KdlDocument, out: &mut TilingDragConfigFile) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        let ctx = format!("tiling.drag.{name}");
        mark_seen(&mut seen, name, "tiling.drag")?;
        match name {
            "threshold" => out.threshold = single_i32(node, &ctx)?,
            "precise-mouse-move" => out.precise_mouse_move = single_bool(node, &ctx)?,
            "split-ratio" => out.split_ratio = single_f32(node, &ctx)?,
            "preview-scale" => out.preview_scale = single_f32(node, &ctx)?,
            other => bail!("unknown node `{other}` in `tiling.drag`"),
        }
    }

    Ok(())
}

fn parse_decorations(doc: &KdlDocument, out: &mut DecorationsConfigFile) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        let ctx = format!("decorations.{name}");
        mark_seen(&mut seen, name, "decorations")?;
        match name {
            "rounding" => out.rounding = single_i32(node, &ctx)?,
            "rounding-power" => out.rounding_power = single_f32(node, &ctx)?,
            "resize-grab-extent" => out.resize_grab_extent = single_i32(node, &ctx)?,
            "border" => {
                let children = require_block(node, "decorations.border")?;
                parse_border(children, &mut out.border)?;
            }
            "shadow" => {
                let children = require_block(node, "decorations.shadow")?;
                parse_shadow(children, &mut out.shadow)?;
            }
            other => bail!("unknown node `{other}` in `decorations`"),
        }
    }

    Ok(())
}

fn parse_border(doc: &KdlDocument, out: &mut BorderDecorationConfigFile) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        let ctx = format!("decorations.border.{name}");
        mark_seen(&mut seen, name, "decorations.border")?;
        match name {
            "size" => out.size = single_i32(node, &ctx)?,
            "active-start-color" => out.active_start_color = single_string(node, &ctx)?,
            "active-end-color" => out.active_end_color = single_string(node, &ctx)?,
            "inactive-start-color" => out.inactive_start_color = single_string(node, &ctx)?,
            "inactive-end-color" => out.inactive_end_color = single_string(node, &ctx)?,
            "gradient-angle-degrees" => out.gradient_angle_degrees = single_i32(node, &ctx)?,
            other => bail!("unknown node `{other}` in `decorations.border`"),
        }
    }

    Ok(())
}

fn parse_shadow(doc: &KdlDocument, out: &mut ShadowDecorationConfigFile) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        let ctx = format!("decorations.shadow.{name}");
        mark_seen(&mut seen, name, "decorations.shadow")?;
        match name {
            "radius" => out.radius = single_i32(node, &ctx)?,
            "offset-x" => out.offset_x = single_i32(node, &ctx)?,
            "offset-y" => out.offset_y = single_i32(node, &ctx)?,
            "color" => out.color = single_string(node, &ctx)?,
            "power" => out.power = single_f32(node, &ctx)?,
            other => bail!("unknown node `{other}` in `decorations.shadow`"),
        }
    }

    Ok(())
}

fn parse_effects(doc: &KdlDocument, out: &mut EffectsConfigFile) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        mark_seen(&mut seen, name, "effects")?;
        match name {
            "blur" => {
                let children = require_block(node, "effects.blur")?;
                parse_blur(children, &mut out.blur)?;
            }
            "opacity" => {
                let children = require_block(node, "effects.opacity")?;
                parse_opacity(children, &mut out.opacity)?;
            }
            other => bail!("unknown node `{other}` in `effects`"),
        }
    }

    Ok(())
}

fn parse_blur(doc: &KdlDocument, out: &mut BlurConfigFile) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        let ctx = format!("effects.blur.{name}");
        mark_seen(&mut seen, name, "effects.blur")?;
        match name {
            "enabled" => out.enabled = single_bool(node, &ctx)?,
            "radius" => out.radius = single_i32(node, &ctx)?,
            "passes" => out.passes = single_u8(node, &ctx)?,
            other => bail!("unknown node `{other}` in `effects.blur`"),
        }
    }

    Ok(())
}

fn parse_opacity(doc: &KdlDocument, out: &mut OpacityConfigFile) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        let ctx = format!("effects.opacity.{name}");
        mark_seen(&mut seen, name, "effects.opacity")?;
        match name {
            "active-alpha" => out.active_alpha = single_u8(node, &ctx)?,
            "inactive-alpha" => out.inactive_alpha = single_u8(node, &ctx)?,
            "inactive-dim" => out.inactive_dim = single_u8(node, &ctx)?,
            other => bail!("unknown node `{other}` in `effects.opacity`"),
        }
    }

    Ok(())
}

fn parse_animations_doc(doc: &KdlDocument, out: &mut AnimationsConfigFile) -> anyhow::Result<()> {
    let mut seen_beziers = BTreeSet::new();
    let mut seen_nodes = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        match name {
            "bezier" => {
                let ctx = "animations.bezier";
                reject_properties(node, ctx)?;
                reject_children(node, ctx)?;
                let args = positional_values(node);
                if args.len() != 5 {
                    bail!(
                        "expected 5 positional arguments (<name> x1 y1 x2 y2) in `{ctx}`, got {}",
                        args.len()
                    );
                }
                let bezier_name = args[0]
                    .as_string()
                    .ok_or_else(|| anyhow::anyhow!("expected string bezier name in `{ctx}`"))?
                    .to_string();
                mark_seen(&mut seen_beziers, &bezier_name, ctx)?;
                let x1 = value_as_f64(args[1], ctx)?;
                let y1 = value_as_f64(args[2], ctx)?;
                let x2 = value_as_f64(args[3], ctx)?;
                let y2 = value_as_f64(args[4], ctx)?;
                out.bezier
                    .insert(bezier_name, BezierFile { points: Some([x1, y1, x2, y2]) });
            }
            "global" | "windows" | "windows-in" | "windows-out" | "windows-move" | "fade"
            | "fade-in" | "fade-out" | "workspaces" | "workspaces-in" | "workspaces-out" => {
                mark_seen(&mut seen_nodes, name, "animations")?;
                let slot = match name {
                    "global" => &mut out.global,
                    "windows" => &mut out.windows,
                    "windows-in" => &mut out.windows_in,
                    "windows-out" => &mut out.windows_out,
                    "windows-move" => &mut out.windows_move,
                    "fade" => &mut out.fade,
                    "fade-in" => &mut out.fade_in,
                    "fade-out" => &mut out.fade_out,
                    "workspaces" => &mut out.workspaces,
                    "workspaces-in" => &mut out.workspaces_in,
                    "workspaces-out" => &mut out.workspaces_out,
                    _ => unreachable!(),
                };
                let anim = slot.get_or_insert_with(Default::default);
                parse_animation_node(node, &format!("animations.{name}"), anim)?;
            }
            other => bail!("unknown node `{other}` in `animations`"),
        }
    }

    Ok(())
}

fn parse_animation_node(
    node: &KdlNode,
    ctx: &str,
    anim: &mut AnimationNodeFile,
) -> anyhow::Result<()> {
    reject_args(node, ctx)?;
    let mut seen_fields = BTreeSet::new();

    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            continue;
        };
        let key = prop.value();
        mark_seen(&mut seen_fields, key, ctx)?;
        let field_ctx = format!("{ctx}.{key}");
        let value = entry.value();
        match key {
            "enabled" => {
                anim.enabled = Some(value.as_bool().ok_or_else(|| {
                    anyhow::anyhow!("expected boolean (#true or #false) in `{field_ctx}`")
                })?);
            }
            "speed" => {
                anim.speed = Some(value_as_f64(value, &field_ctx)?);
            }
            "bezier" => {
                anim.bezier = Some(
                    value
                        .as_string()
                        .map(str::to_string)
                        .ok_or_else(|| anyhow::anyhow!("expected string in `{field_ctx}`"))?,
                );
            }
            "style" => {
                anim.style = Some(
                    value
                        .as_string()
                        .map(str::to_string)
                        .ok_or_else(|| anyhow::anyhow!("expected string in `{field_ctx}`"))?,
                );
            }
            other => bail!("unknown property `{other}` in `{ctx}`"),
        }
    }

    if let Some(children) = node.children() {
        for child in children.nodes() {
            let key = child.name().value();
            let field_ctx = format!("{ctx}.{key}");
            match key {
                "enabled" => {
                    mark_seen(&mut seen_fields, key, ctx)?;
                    anim.enabled = Some(single_bool(child, &field_ctx)?);
                }
                "speed" => {
                    mark_seen(&mut seen_fields, key, ctx)?;
                    anim.speed = Some(single_f64(child, &field_ctx)?);
                }
                "bezier" => {
                    mark_seen(&mut seen_fields, key, ctx)?;
                    anim.bezier = Some(single_string(child, &field_ctx)?);
                }
                "style" => {
                    mark_seen(&mut seen_fields, key, ctx)?;
                    anim.style = Some(single_string(child, &field_ctx)?);
                }
                other => bail!("unknown node `{other}` in `{ctx}`"),
            }
        }
    }

    Ok(())
}

const MAX_OUTPUT_COORD: i32 = 1 << 24;

fn parse_output_coord(value: &KdlValue, axis: &str, ctx: &str) -> anyhow::Result<i32> {
    let int = value
        .as_integer()
        .ok_or_else(|| anyhow::anyhow!("expected integer {axis} in `{ctx}`"))?;
    let coord = i32::try_from(int)
        .map_err(|_| anyhow::anyhow!("integer {int} out of range for i32 in `{ctx}`"))?;
    if !(-MAX_OUTPUT_COORD..=MAX_OUTPUT_COORD).contains(&coord) {
        bail!(
            "{axis} coordinate {coord} in `{ctx}` out of range (-{MAX_OUTPUT_COORD}..={MAX_OUTPUT_COORD})"
        );
    }
    Ok(coord)
}

fn parse_output_position(node: &KdlNode, ctx: &str) -> anyhow::Result<(i32, i32)> {
    reject_children(node, ctx)?;
    let pos = positional_values(node);
    let named: Vec<_> = node
        .entries()
        .iter()
        .filter_map(|e| e.name().map(|id| (id.value(), e.value())))
        .collect();

    if !pos.is_empty() && !named.is_empty() {
        bail!("cannot mix positional arguments and named properties in `{ctx}`");
    }

    if !named.is_empty() {
        let mut x = None;
        let mut y = None;
        let mut seen_props = BTreeSet::new();
        for (key, value) in named {
            mark_seen(&mut seen_props, key, ctx)?;
            match key {
                "x" => x = Some(parse_output_coord(value, "x", ctx)?),
                "y" => y = Some(parse_output_coord(value, "y", ctx)?),
                other => bail!("unknown property `{other}` in `{ctx}`"),
            }
        }
        let x = x.ok_or_else(|| anyhow::anyhow!("missing `x` property in `{ctx}`"))?;
        let y = y.ok_or_else(|| anyhow::anyhow!("missing `y` property in `{ctx}`"))?;
        Ok((x, y))
    } else {
        if pos.len() != 2 {
            bail!(
                "expected `x=<int> y=<int>` or 2 positional arguments (<x> <y>) in `{ctx}`, got {}",
                pos.len()
            );
        }
        let x = parse_output_coord(pos[0], "x", ctx)?;
        let y = parse_output_coord(pos[1], "y", ctx)?;
        Ok((x, y))
    }
}

fn parse_output(
    doc: &KdlDocument,
    connector: &str,
    out: &mut OutputConfigFile,
) -> anyhow::Result<()> {
    let parent_ctx = format!("output.{connector}");
    let mut seen = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        let ctx = format!("{parent_ctx}.{name}");
        mark_seen(&mut seen, name, &parent_ctx)?;
        match name {
            "mode" => {
                out.modes
                    .insert(connector.to_string(), single_string(node, &ctx)?);
            }
            "position" => {
                out.positions
                    .insert(connector.to_string(), parse_output_position(node, &ctx)?);
            }
            "enabled" => {
                out.enabled
                    .insert(connector.to_string(), single_bool(node, &ctx)?);
            }
            "scale" => {
                let value = single_value(node, &ctx)?;
                let scale = match value {
                    KdlValue::String(s) => OutputScaleSettingFile::Text(s.clone()),
                    KdlValue::Float(f) => OutputScaleSettingFile::Number(*f),
                    KdlValue::Integer(i) => OutputScaleSettingFile::Number(*i as f64),
                    _ => bail!("expected string or number in `{ctx}`"),
                };
                out.scales.insert(connector.to_string(), scale);
            }
            "tearing" => {
                out.tearing
                    .insert(connector.to_string(), single_bool(node, &ctx)?);
            }
            "vrr" => {
                out.vrr
                    .insert(connector.to_string(), single_string(node, &ctx)?);
            }
            "drr" => {
                out.drr
                    .insert(connector.to_string(), single_string(node, &ctx)?);
            }
            "supersample-2x" => {
                out.supersample_2x
                    .insert(connector.to_string(), single_string(node, &ctx)?);
            }
            "workspaces" => {
                out.workspaces
                    .insert(connector.to_string(), single_u32(node, &ctx)? as usize);
            }
            "mirror" => {
                out.mirrors
                    .insert(connector.to_string(), single_string(node, &ctx)?);
            }
            "color" => {
                let children = require_block(node, &ctx)?;
                let color = out.color.entry(connector.to_string()).or_default();
                parse_output_color(children, &ctx, color)?;
            }
            other => bail!("unknown node `{other}` in `{parent_ctx}`"),
        }
    }

    Ok(())
}

fn parse_virtual_output(
    doc: &KdlDocument,
    name: &str,
    out: &mut VirtualOutputConfigFile,
) -> anyhow::Result<()> {
    let parent_ctx = format!("virtual-output.{name}");
    let mut seen = BTreeSet::new();

    for node in doc.nodes() {
        let child_name = node.name().value();
        let ctx = format!("{parent_ctx}.{child_name}");
        mark_seen(&mut seen, child_name, &parent_ctx)?;
        match child_name {
            "mode" => {
                let raw = single_string(node, &ctx)?;
                let parsed = crate::config::parse_output_mode_str(&raw)
                    .with_context(|| format!("invalid mode in `{ctx}`"))?;
                if parsed.width > 16384 || parsed.height > 16384 {
                    bail!("invalid mode `{raw}` in `{ctx}`: dimensions exceed 16384");
                }
                out.mode = Some(raw);
            }
            "scale" => {
                let scale = single_f64(node, &ctx)?;
                if crate::state::FractionalScale::try_from_f64(scale).is_none() {
                    bail!("invalid scale in `{ctx}`: must be finite and positive");
                }
                out.scale = Some(scale);
            }
            "position" => {
                out.position = Some(parse_output_position(node, &ctx)?);
            }
            "mirror" => {
                out.mirror = Some(single_string(node, &ctx)?);
            }
            other => bail!("unknown node `{other}` in `{parent_ctx}`"),
        }
    }

    Ok(())
}

fn parse_output_color(
    doc: &KdlDocument,
    parent_ctx: &str,
    out: &mut OutputColorFile,
) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        let ctx = format!("{parent_ctx}.{name}");
        mark_seen(&mut seen, name, parent_ctx)?;
        match name {
            "tf" => out.tf = single_string(node, &ctx)?,
            "primaries" => out.primaries = single_string(node, &ctx)?,
            "mode" => out.mode = single_string(node, &ctx)?,
            "sdr-white" => out.sdr_white = Some(single_f64(node, &ctx)?),
            "bitdepth" => out.bitdepth = single_u8(node, &ctx)?,
            "min-luminance" => out.min_luminance = Some(single_f64(node, &ctx)?),
            "max-luminance" => out.max_luminance = Some(single_f64(node, &ctx)?),
            "max-fall" => out.max_fall = Some(single_f64(node, &ctx)?),
            other => bail!("unknown node `{other}` in `{parent_ctx}`"),
        }
    }

    Ok(())
}

fn parse_input(doc: &KdlDocument, out: &mut InputConfigFile) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        match name {
            "keyboard" => {
                mark_seen(&mut seen, name, "input")?;
                let children = require_block(node, "input.keyboard")?;
                parse_keyboard_children(children, &mut out.keyboard)?;
            }
            "touchpad" => {
                mark_seen(&mut seen, name, "input")?;
                let children = require_block(node, "input.touchpad")?;
                parse_pointer_device_children(children, "input.touchpad", &mut out.touchpad)?;
            }
            "mouse" => {
                mark_seen(&mut seen, name, "input")?;
                let children = require_block(node, "input.mouse")?;
                parse_pointer_device_children(children, "input.mouse", &mut out.mouse)?;
            }
            "device" => {
                let matched = parse_device_match_properties(node, "input.device")?;
                let mut settings = PointerDeviceConfigFile::default();
                if let Some(children) = node.children() {
                    parse_pointer_device_children(children, "input.device", &mut settings)?;
                }
                out.devices.push(InputDeviceConfigFile {
                    name: matched.name,
                    sysname: matched.sysname,
                    id_path: matched.id_path,
                    settings,
                });
            }
            other => bail!("unknown node `{other}` in `input`"),
        }
    }

    Ok(())
}

fn parse_keyboard_children(doc: &KdlDocument, out: &mut KeyboardConfigFile) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        let ctx = format!("input.keyboard.{name}");
        mark_seen(&mut seen, name, "input.keyboard")?;
        match name {
            "layout" => out.layout = Some(single_string(node, &ctx)?),
            "variant" => out.variant = Some(single_string(node, &ctx)?),
            "options" => out.options = Some(single_string(node, &ctx)?),
            "repeat-rate" => out.repeat_rate = Some(single_i32(node, &ctx)?),
            "repeat-delay" => out.repeat_delay = Some(single_i32(node, &ctx)?),
            other => bail!("unknown node `{other}` in `input.keyboard`"),
        }
    }

    Ok(())
}

fn parse_device_match_properties(node: &KdlNode, ctx: &str) -> anyhow::Result<DeviceMatchFile> {
    reject_args(node, ctx)?;
    let mut matched = DeviceMatchFile::default();
    let mut seen_props = BTreeSet::new();

    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            continue;
        };
        let key = prop.value();
        mark_seen(&mut seen_props, key, ctx)?;
        let target = match key {
            "name" => &mut matched.name,
            "sysname" => &mut matched.sysname,
            "id-path" => &mut matched.id_path,
            other => bail!("unknown property `{other}` in `{ctx}`"),
        };
        let value = entry
            .value()
            .as_string()
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("expected string for property `{key}` in `{ctx}`"))?;
        *target = Some(value);
    }

    Ok(matched)
}

fn parse_pointer_device_children(
    doc: &KdlDocument,
    parent_ctx: &str,
    out: &mut PointerDeviceConfigFile,
) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        let ctx = format!("{parent_ctx}.{name}");
        mark_seen(&mut seen, name, parent_ctx)?;
        match name {
            "tap" => out.tap = Some(single_bool(node, &ctx)?),
            "tap-button-map" => {
                let s = single_string(node, &ctx)?;
                out.tap_button_map = Some(match s.as_str() {
                    "lrm" => TapButtonMapConfig::Lrm,
                    "lmr" => TapButtonMapConfig::Lmr,
                    _ => bail!(
                        "invalid tap-button-map `{s}` in `{ctx}`; expected \"lrm\" or \"lmr\""
                    ),
                });
            }
            "tap-and-drag" => out.tap_and_drag = Some(single_bool(node, &ctx)?),
            "drag-lock" => out.drag_lock = Some(single_bool(node, &ctx)?),
            "natural-scroll" => out.natural_scroll = Some(single_bool(node, &ctx)?),
            "dwt" => out.dwt = Some(single_bool(node, &ctx)?),
            "dwtp" => out.dwtp = Some(single_bool(node, &ctx)?),
            "click-method" => {
                let s = single_string(node, &ctx)?;
                out.click_method = Some(match s.as_str() {
                    "button-areas" => ClickMethodConfig::ButtonAreas,
                    "clickfinger" => ClickMethodConfig::Clickfinger,
                    _ => bail!(
                        "invalid click-method `{s}` in `{ctx}`; expected \"button-areas\" or \"clickfinger\""
                    ),
                });
            }
            "scroll-method" => {
                let s = single_string(node, &ctx)?;
                out.scroll_method = Some(match s.as_str() {
                    "no-scroll" => ScrollMethodConfig::NoScroll,
                    "two-finger" => ScrollMethodConfig::TwoFinger,
                    "edge" => ScrollMethodConfig::Edge,
                    "on-button-down" => ScrollMethodConfig::OnButtonDown,
                    _ => bail!(
                        "invalid scroll-method `{s}` in `{ctx}`; expected \"no-scroll\", \"two-finger\", \"edge\", or \"on-button-down\""
                    ),
                });
            }
            "scroll-button" => out.scroll_button = Some(single_u32(node, &ctx)?),
            "scroll-button-lock" => out.scroll_button_lock = Some(single_bool(node, &ctx)?),
            "scroll-factor" => {
                let factor = single_f64(node, &ctx)?;
                if !factor.is_finite()
                    || !(crate::config::MIN_SCROLL_FACTOR..=crate::config::MAX_SCROLL_FACTOR)
                        .contains(&factor)
                {
                    bail!(
                        "invalid scroll-factor `{factor}` in `{ctx}`; expected a number in {}..={}",
                        crate::config::MIN_SCROLL_FACTOR,
                        crate::config::MAX_SCROLL_FACTOR
                    );
                }
                out.scroll_factor = Some(factor);
            }
            "smooth-scroll" => out.smooth_scroll = Some(single_bool(node, &ctx)?),
            "accel-speed" => out.accel_speed = Some(single_f64(node, &ctx)?),
            "accel-profile" => {
                let s = single_string(node, &ctx)?;
                out.accel_profile = Some(match s.as_str() {
                    "adaptive" => AccelProfileConfig::Adaptive,
                    "flat" => AccelProfileConfig::Flat,
                    _ => bail!(
                        "invalid accel-profile `{s}` in `{ctx}`; expected \"adaptive\" or \"flat\""
                    ),
                });
            }
            "left-handed" => out.left_handed = Some(single_bool(node, &ctx)?),
            "middle-emulation" => out.middle_emulation = Some(single_bool(node, &ctx)?),
            other => bail!("unknown node `{other}` in `{parent_ctx}`"),
        }
    }

    Ok(())
}

fn parse_seat_devices(doc: &KdlDocument, parent_ctx: &str) -> anyhow::Result<Vec<DeviceMatchFile>> {
    let mut devices = Vec::new();

    for node in doc.nodes() {
        let name = node.name().value();
        if name != "device" {
            bail!("unknown node `{name}` in `{parent_ctx}`; expected `device`");
        }
        let device_ctx = format!("{parent_ctx}.device");
        reject_children(node, &device_ctx)?;
        devices.push(parse_device_match_properties(node, &device_ctx)?);
    }

    Ok(devices)
}

fn parse_action_block(node: &KdlNode, ctx: &str) -> anyhow::Result<ActionFile> {
    reject_args(node, ctx)?;
    reject_properties(node, ctx)?;
    let children = require_children(node, ctx)?;
    let nodes = children.nodes();
    if nodes.len() != 1 {
        bail!("expected exactly 1 action node in `{ctx}`, got {}", nodes.len());
    }
    let action_node = &nodes[0];
    let action = action_node.name().value();
    let action_ctx = format!("{ctx}.{action}");
    reject_properties(action_node, &action_ctx)?;
    reject_children(action_node, &action_ctx)?;

    match action {
        "quit"
        | "reload-config"
        | "workspace-next"
        | "workspace-previous"
        | "close"
        | "focus-next"
        | "focus-previous"
        | "toggle-floating"
        | "toggle-fullscreen"
        | "toggle-maximize"
        | "toggle-monocle"
        | "toggle-shortcuts-inhibit"
        | "power-off-outputs"
        | "power-on-outputs"
        | "toggle-night-light"
        | "undim"
        | "window-switcher-next"
        | "window-switcher-prev" => {
            reject_args(action_node, &action_ctx)?;
            Ok(ActionFile {
                action: action.to_string(),
                command: None,
                index: None,
                brightness: None,
            })
        }
        "spawn" => {
            let cmd = single_string(action_node, &action_ctx)?;
            Ok(ActionFile {
                action: action.to_string(),
                command: Some(cmd),
                index: None,
                brightness: None,
            })
        }
        "workspace-index" | "move-to-workspace" => {
            let idx = single_u32(action_node, &action_ctx)?;
            Ok(ActionFile {
                action: action.to_string(),
                command: None,
                index: Some(idx),
                brightness: None,
            })
        }
        "dim" => {
            let args = positional_values(action_node);
            let brightness = match args.len() {
                0 => None,
                1 => Some(value_as_f32(args[0], &action_ctx)?),
                n => bail!("expected 0 or 1 positional arguments in `{action_ctx}`, got {n}"),
            };
            Ok(ActionFile {
                action: action.to_string(),
                command: None,
                index: None,
                brightness,
            })
        }
        other => bail!("unknown action `{other}` in `{ctx}`"),
    }
}

fn is_null_unbind(node: &KdlNode) -> bool {
    node.children().is_none()
        && node.entries().iter().all(|e| e.name().is_none())
        && matches!(positional_values(node).as_slice(), [KdlValue::Null])
}

fn parse_action_bindings_map(
    doc: &KdlDocument,
    section: &str,
    out: &mut BTreeMap<String, ActionFile>,
) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();

    for child in doc.nodes() {
        let key = child.name().value();
        mark_seen(&mut seen, key, section)?;
        if is_null_unbind(child) {
            out.remove(key);
            continue;
        }
        let ctx = format!("{section}.{key}");
        let action = parse_action_block(child, &ctx)?;
        out.insert(key.to_string(), action);
    }

    Ok(())
}

fn parse_mouse_binds(
    doc: &KdlDocument,
    out: &mut BTreeMap<String, MouseBindingAction>,
) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();

    for child in doc.nodes() {
        let key = child.name().value();
        mark_seen(&mut seen, key, "mouse-binds")?;
        if is_null_unbind(child) {
            out.remove(key);
            continue;
        }
        let ctx = format!("mouse-binds.{key}");
        let block = require_block(child, &ctx)?;
        let nodes = block.nodes();
        if nodes.len() != 1 {
            bail!("expected exactly 1 action node in `{ctx}`, got {}", nodes.len());
        }
        let action_node = &nodes[0];
        let action_name = action_node.name().value();
        let action_ctx = format!("{ctx}.{action_name}");
        reject_args(action_node, &action_ctx)?;
        reject_properties(action_node, &action_ctx)?;
        reject_children(action_node, &action_ctx)?;
        let action = match action_name {
            "move-window" => MouseBindingAction::MoveWindow,
            "resize-window" => MouseBindingAction::ResizeWindow,
            other => bail!("unknown mouse binding action `{other}` in `{ctx}`"),
        };
        out.insert(key.to_string(), action);
    }

    Ok(())
}

fn parse_idle(doc: &KdlDocument, out: &mut IdleConfigFile) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();
    let mut file_timeouts = Vec::new();

    for node in doc.nodes() {
        let name = node.name().value();
        let ctx = format!("idle.{name}");
        match name {
            "before-sleep" => {
                mark_seen(&mut seen, name, "idle")?;
                out.before_sleep = Some(parse_action_block(node, &ctx)?);
            }
            "after-sleep" => {
                mark_seen(&mut seen, name, "idle")?;
                out.after_sleep = Some(parse_action_block(node, &ctx)?);
            }
            "on-lock" => {
                mark_seen(&mut seen, name, "idle")?;
                out.on_lock = Some(parse_action_block(node, &ctx)?);
            }
            "on-unlock" => {
                mark_seen(&mut seen, name, "idle")?;
                out.on_unlock = Some(parse_action_block(node, &ctx)?);
            }
            "timeout" => file_timeouts.push(parse_idle_timeout(node)?),
            other => bail!("unknown node `{other}` in `idle`"),
        }
    }

    if !file_timeouts.is_empty() {
        out.timeouts = file_timeouts;
    }

    Ok(())
}

fn parse_idle_timeout(node: &KdlNode) -> anyhow::Result<IdleTimeoutFile> {
    let ctx = "idle.timeout";
    let args = positional_values(node);
    if args.len() != 1 {
        bail!("expected exactly 1 positional argument in `{ctx}`, got {}", args.len());
    }
    let timeout = value_as_u64(args[0], ctx)?;

    let mut ignore_inhibitors = false;
    let mut seen_props = BTreeSet::new();
    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            continue;
        };
        let key = prop.value();
        mark_seen(&mut seen_props, key, ctx)?;
        match key {
            "ignore-inhibitors" => {
                ignore_inhibitors = entry.value().as_bool().ok_or_else(|| {
                    anyhow::anyhow!(
                        "expected boolean (#true or #false) for property `{key}` in `{ctx}`"
                    )
                })?;
            }
            other => bail!("unknown property `{other}` in `{ctx}`"),
        }
    }

    let children = require_children(node, ctx)?;
    let mut on_timeout = None;
    let mut on_resume = None;
    let mut seen_children = BTreeSet::new();
    for child in children.nodes() {
        let child_name = child.name().value();
        let child_ctx = format!("{ctx}.{child_name}");
        mark_seen(&mut seen_children, child_name, ctx)?;
        match child_name {
            "on-timeout" => on_timeout = Some(parse_action_block(child, &child_ctx)?),
            "on-resume" => on_resume = Some(parse_action_block(child, &child_ctx)?),
            other => bail!("unknown node `{other}` in `{ctx}`"),
        }
    }

    let on_timeout =
        on_timeout.ok_or_else(|| anyhow::anyhow!("missing `on-timeout` in `{ctx}`"))?;
    Ok(IdleTimeoutFile { timeout, on_timeout, on_resume, ignore_inhibitors })
}

fn parse_window_rule_match_props(
    node: &KdlNode,
    ctx: &str,
) -> anyhow::Result<(Option<String>, Option<String>)> {
    let mut seen_props = BTreeSet::new();
    let mut app_id = None;
    let mut title = None;

    for entry in node.entries() {
        let Some(prop) = entry.name() else {
            continue;
        };
        let key = prop.value();
        mark_seen(&mut seen_props, key, ctx)?;
        let slot = match key {
            "app-id" => &mut app_id,
            "title" => &mut title,
            other => bail!("unknown property `{other}` in `{ctx}`"),
        };
        let val = entry
            .value()
            .as_string()
            .ok_or_else(|| anyhow::anyhow!("expected string for property `{key}` in `{ctx}`"))?;
        if val.is_empty() {
            bail!("`{ctx}.{key}` must not be empty");
        }
        *slot = Some(val.to_string());
    }

    Ok((app_id, title))
}

fn parse_window_rule(node: &KdlNode) -> anyhow::Result<WindowRuleFile> {
    reject_args(node, "window-rule")?;
    let children = require_children(node, "window-rule")?;
    let (inline_app_id, inline_title) = parse_window_rule_match_props(node, "window-rule")?;
    let has_inline_match = inline_app_id.is_some() || inline_title.is_some();

    let mut rule = WindowRuleFile {
        app_id: inline_app_id,
        title: inline_title,
        ..Default::default()
    };
    let mut seen = BTreeSet::new();
    let mut has_match = has_inline_match;

    for child in children.nodes() {
        let name = child.name().value();
        let ctx = format!("window-rule.{name}");
        match name {
            "match" => {
                if has_inline_match {
                    bail!(
                        "cannot mix inline `window-rule` match properties with a child `match` node"
                    );
                }
                mark_seen(&mut seen, name, "window-rule")?;
                reject_args(child, &ctx)?;
                reject_children(child, &ctx)?;
                let (app_id, title) = parse_window_rule_match_props(child, &ctx)?;
                if app_id.is_none() && title.is_none() {
                    bail!("`{ctx}` requires at least one of `app-id` or `title`");
                }
                rule.app_id = app_id;
                rule.title = title;
                has_match = true;
            }
            "mode" => {
                mark_seen(&mut seen, name, "window-rule")?;
                let value = single_string(child, &ctx)?;
                let mode = match value.as_str() {
                    "tiled" => WindowRuleMode::Tiled,
                    "floating" => WindowRuleMode::Floating,
                    "maximized" => WindowRuleMode::Maximized,
                    "fullscreen" => WindowRuleMode::Fullscreen,
                    other => bail!(
                        "unknown mode `{other}` in `{ctx}`; expected `tiled`, `floating`, `maximized`, or `fullscreen`"
                    ),
                };
                rule.mode = Some(mode);
            }
            "center" => {
                mark_seen(&mut seen, name, "window-rule")?;
                rule.center = Some(single_bool(child, &ctx)?);
            }
            "size" => {
                mark_seen(&mut seen, name, "window-rule")?;
                reject_properties(child, &ctx)?;
                reject_children(child, &ctx)?;
                let args = positional_values(child);
                if args.len() != 2 {
                    bail!(
                        "expected 2 positional arguments (<width> <height>) in `{ctx}`, got {}",
                        args.len()
                    );
                }
                let parse_dim = |val: &KdlValue, axis: &str| -> anyhow::Result<i32> {
                    let int = val
                        .as_integer()
                        .ok_or_else(|| anyhow::anyhow!("expected integer {axis} in `{ctx}`"))?;
                    let dim = i32::try_from(int).map_err(|_| {
                        anyhow::anyhow!("integer {int} out of range for i32 in `{ctx}`")
                    })?;
                    if dim <= 0 {
                        bail!("{axis} in `{ctx}` must be greater than 0, got {dim}");
                    }
                    Ok(dim)
                };
                let w = parse_dim(args[0], "width")?;
                let h = parse_dim(args[1], "height")?;
                rule.size = Some((w, h));
            }
            "workspace" => {
                mark_seen(&mut seen, name, "window-rule")?;
                reject_children(child, &ctx)?;
                let args = positional_values(child);
                if args.len() != 1 {
                    bail!(
                        "expected 1 positional argument (<index>) in `{ctx}`, got {}",
                        args.len()
                    );
                }
                let int = args[0]
                    .as_integer()
                    .ok_or_else(|| anyhow::anyhow!("expected integer in `{ctx}`"))?;
                let index = u32::try_from(int).map_err(|_| {
                    anyhow::anyhow!("integer {int} out of range for u32 in `{ctx}`")
                })?;
                if index < 1 {
                    bail!("`{ctx}` must be >= 1, got {index}");
                }
                let mut follow = false;
                let mut seen_props = BTreeSet::new();
                for entry in child.entries() {
                    let Some(prop) = entry.name() else {
                        continue;
                    };
                    let key = prop.value();
                    mark_seen(&mut seen_props, key, &ctx)?;
                    match key {
                        "follow" => {
                            follow = entry.value().as_bool().ok_or_else(|| {
                                anyhow::anyhow!("expected boolean for property `follow` in `{ctx}`")
                            })?;
                        }
                        other => bail!("unknown property `{other}` in `{ctx}`"),
                    }
                }
                rule.workspace = Some(WindowRuleWorkspace { index, follow });
            }
            "workspace-layout" => {
                mark_seen(&mut seen, name, "window-rule")?;
                let value = single_string(child, &ctx)?;
                let layout = match value.as_str() {
                    "tiled" => WorkspaceRuleLayout::Tiled,
                    "monocle" => WorkspaceRuleLayout::Monocle,
                    other => bail!(
                        "unknown workspace-layout `{other}` in `{ctx}`; expected `tiled` or `monocle`"
                    ),
                };
                rule.workspace_layout = Some(layout);
            }
            other => bail!("unknown node `{other}` in `window-rule`"),
        }
    }

    if !has_match {
        bail!("missing `match` in `window-rule`");
    }
    if rule.mode.is_none()
        && rule.center.is_none()
        && rule.size.is_none()
        && rule.workspace.is_none()
        && rule.workspace_layout.is_none()
    {
        bail!(
            "`window-rule` must specify at least one action (`mode`, `center`, `size`, `workspace`, `workspace-layout`)"
        );
    }

    Ok(rule)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_document_produces_default_config_file() {
        let parsed = parse_config_file("").expect("empty document should parse");
        let defaults = ConfigFile::default();

        assert_eq!(parsed.general.cursor_theme, defaults.general.cursor_theme);
        assert_eq!(parsed.general.cursor_size, defaults.general.cursor_size);
        assert_eq!(parsed.general.outer_gap, defaults.general.outer_gap);
        assert_eq!(parsed.general.inner_gap, defaults.general.inner_gap);
        assert_eq!(parsed.general.renderer, defaults.general.renderer);
        assert_eq!(parsed.general.import_environment, defaults.general.import_environment);
        assert_eq!(parsed.general.allow_tearing, defaults.general.allow_tearing);
        assert_eq!(parsed.general.send_content_type, defaults.general.send_content_type);
        assert_eq!(
            parsed.general.fullscreen_hides_top_layer,
            defaults.general.fullscreen_hides_top_layer
        );
        assert_eq!(parsed.general.vrr, defaults.general.vrr);
        assert_eq!(parsed.general.drr, defaults.general.drr);
        assert_eq!(parsed.general.drr_idle_ms, defaults.general.drr_idle_ms);
        assert_eq!(parsed.general.supersample_2x, defaults.general.supersample_2x);
        assert_eq!(parsed.general.supersample_filter, defaults.general.supersample_filter);
        assert_eq!(parsed.general.anr_timeout_ms, defaults.general.anr_timeout_ms);
        assert!(parsed.general.exec_once.is_empty());

        assert_eq!(parsed.xwayland.enabled, defaults.xwayland.enabled);
        assert_eq!(parsed.xwayland.scaling_mode, defaults.xwayland.scaling_mode);
        assert_eq!(parsed.session_management.enabled, defaults.session_management.enabled);
        assert_eq!(parsed.color_management.enabled, defaults.color_management.enabled);
        assert_eq!(parsed.night_light.enabled, None);
        assert_eq!(parsed.night_light.temperature, None);
        assert_eq!(parsed.night_light.night_brightness, None);

        assert_eq!(parsed.tiling.drag.threshold, defaults.tiling.drag.threshold);
        assert_eq!(parsed.tiling.drag.precise_mouse_move, defaults.tiling.drag.precise_mouse_move);
        assert_eq!(parsed.tiling.drag.split_ratio, defaults.tiling.drag.split_ratio);
        assert_eq!(parsed.tiling.drag.preview_scale, defaults.tiling.drag.preview_scale);

        assert_eq!(parsed.decorations.rounding, defaults.decorations.rounding);
        assert_eq!(parsed.decorations.rounding_power, defaults.decorations.rounding_power);
        assert_eq!(parsed.decorations.resize_grab_extent, defaults.decorations.resize_grab_extent);
        assert_eq!(parsed.decorations.border.size, defaults.decorations.border.size);
        assert_eq!(parsed.decorations.shadow.radius, defaults.decorations.shadow.radius);
        assert_eq!(parsed.effects.blur.enabled, defaults.effects.blur.enabled);
        assert_eq!(parsed.effects.opacity.active_alpha, defaults.effects.opacity.active_alpha);
    }

    #[test]
    fn parses_general_xwayland_session_color_and_night_light() {
        let kdl = r#"
            general {
                cursor-theme "Adwaita"
                cursor-size 32
                outer-gap 12
                inner-gap 6
                renderer "amdgpu"
                import-environment #false
                allow-tearing #false
                send-content-type #false
                fullscreen-hides-top-layer #false
                vrr "auto"
                drr "auto"
                drr-idle-ms 1500
                anr-timeout-ms 3000
                exec-once "quickshell" "waybar"
                exec-once "mako"
            }

            xwayland {
                enabled #false
                scaling-mode "downscaled"
            }

            session-management {
                enabled #false
            }

            color-management {
                enabled #false
            }

            night-light {
                enabled #true
                temperature 4200
                night-brightness 1
            }
        "#;

        let parsed = parse_config_file(kdl).expect("valid config should parse");

        assert_eq!(parsed.general.cursor_theme, "Adwaita");
        assert_eq!(parsed.general.cursor_size, 32);
        assert_eq!(parsed.general.outer_gap, 12);
        assert_eq!(parsed.general.inner_gap, 6);
        assert_eq!(parsed.general.renderer, "amdgpu");
        assert!(!parsed.general.import_environment);
        assert!(!parsed.general.allow_tearing);
        assert!(!parsed.general.send_content_type);
        assert!(!parsed.general.fullscreen_hides_top_layer);
        assert_eq!(parsed.general.vrr, "auto");
        assert_eq!(parsed.general.drr, "auto");
        assert_eq!(parsed.general.drr_idle_ms, 1500);
        assert_eq!(parsed.general.anr_timeout_ms, 3000);
        assert_eq!(parsed.general.exec_once, vec!["quickshell", "waybar", "mako"]);

        assert!(!parsed.xwayland.enabled);
        assert_eq!(parsed.xwayland.scaling_mode, "downscaled");
        assert!(!parsed.session_management.enabled);
        assert!(!parsed.color_management.enabled);
        assert_eq!(parsed.night_light.enabled, Some(true));
        assert_eq!(parsed.night_light.temperature, Some(4200));
        assert_eq!(parsed.night_light.night_brightness, Some(1.0));
    }

    #[test]
    fn parses_tiling_decorations_and_effects() {
        let kdl = r##"
            tiling {
                drag {
                    threshold 8
                    precise-mouse-move #true
                    split-ratio 1
                    preview-scale 0.75
                }
            }

            decorations {
                rounding 10
                rounding-power 2
                resize-grab-extent 14
                border {
                    size 3
                    active-start-color "#112233ff"
                    active-end-color "#445566ff"
                    inactive-start-color "#778899ff"
                    inactive-end-color "#aabbccff"
                    gradient-angle-degrees 45
                }
                shadow {
                    radius 16
                    offset-x -4
                    offset-y 10
                    color "#000000aa"
                    power 2
                }
            }

            effects {
                blur {
                    enabled #true
                    radius 18
                    passes 3
                }
                opacity {
                    active-alpha 240
                    inactive-alpha 200
                    inactive-dim 40
                }
            }
        "##;

        let parsed = parse_config_file(kdl).expect("valid visual sections should parse");

        assert_eq!(parsed.tiling.drag.threshold, 8);
        assert!(parsed.tiling.drag.precise_mouse_move);
        assert_eq!(parsed.tiling.drag.split_ratio, 1.0);
        assert_eq!(parsed.tiling.drag.preview_scale, 0.75);

        assert_eq!(parsed.decorations.rounding, 10);
        assert_eq!(parsed.decorations.rounding_power, 2.0);
        assert_eq!(parsed.decorations.resize_grab_extent, 14);
        assert_eq!(parsed.decorations.border.size, 3);
        assert_eq!(parsed.decorations.border.active_start_color, "#112233ff");
        assert_eq!(parsed.decorations.border.active_end_color, "#445566ff");
        assert_eq!(parsed.decorations.border.inactive_start_color, "#778899ff");
        assert_eq!(parsed.decorations.border.inactive_end_color, "#aabbccff");
        assert_eq!(parsed.decorations.border.gradient_angle_degrees, 45);
        assert_eq!(parsed.decorations.shadow.radius, 16);
        assert_eq!(parsed.decorations.shadow.offset_x, -4);
        assert_eq!(parsed.decorations.shadow.offset_y, 10);
        assert_eq!(parsed.decorations.shadow.color, "#000000aa");
        assert_eq!(parsed.decorations.shadow.power, 2.0);

        assert!(parsed.effects.blur.enabled);
        assert_eq!(parsed.effects.blur.radius, 18);
        assert_eq!(parsed.effects.blur.passes, 3);
        assert_eq!(parsed.effects.opacity.active_alpha, 240);
        assert_eq!(parsed.effects.opacity.inactive_alpha, 200);
        assert_eq!(parsed.effects.opacity.inactive_dim, 40);
    }

    #[test]
    fn rejects_unknown_nodes_duplicate_sections_bare_booleans_and_wrong_types() {
        assert!(parse_config_file("unknown-section {}").is_err());
        assert!(parse_config_file("general { unknown-key 1; }").is_err());
        assert!(parse_config_file("general {} \ngeneral {}").is_err());
        assert!(parse_config_file("general { outer-gap 1; outer-gap 2; }").is_err());
        assert!(parse_config_file("general { allow-tearing true; }").is_err());
        assert!(parse_config_file("general { outer-gap 1.5; }").is_err());
        assert!(parse_config_file("general { cursor-size -1; }").is_err());
        assert!(parse_config_file("general { exec-once; }").is_err());
        assert!(parse_config_file("general { exec-once 42; }").is_err());
        assert!(parse_config_file("general 1 {}").is_err());
        assert!(parse_config_file("general prop=1 {}").is_err());
        assert!(parse_config_file("general").is_err());
        assert!(parse_config_file("tiling { drag 1 { threshold 2; }; }").is_err());
        assert!(parse_config_file("tiling { drag a=1 { threshold 2; }; }").is_err());
        assert!(parse_config_file("tiling { drag; }").is_err());
        assert!(parse_config_file("tiling { drag {} \n drag {}; }").is_err());
        assert!(parse_config_file("effects { blur { passes 300; }; }").is_err());
        assert!(parse_config_file("night-light { night-brightness \"bright\"; }").is_err());
    }

    #[test]
    fn parses_animations_with_properties_and_child_blocks_and_rejects_duplicates() {
        let anim_kdl = r#"
            bezier "easeOutQuint" 0.23 1 0.32 1
            bezier "linear" 0 0 1 1

            global enabled=#true speed=1 bezier="default" style="none"
            windows enabled=#true {
                speed 1.5
                bezier "easeOutQuint"
                style "popin 87%"
            }
            windows-in {
                enabled #false
                speed 4.1
                bezier "easeOutQuint"
                style "slide"
            }
            windows-out enabled=#true speed=1.49 bezier="linear" style="popin 87%"
            windows-move enabled=#true speed=4 bezier="easeOutQuint"
            fade enabled=#true speed=3.03 bezier="linear"
            fade-in enabled=#true speed=1.73 bezier="linear"
            fade-out enabled=#true speed=1.46 bezier="linear"
            workspaces enabled=#true speed=1.94 bezier="linear" style="fade"
            workspaces-in enabled=#true speed=1.21 bezier="linear" style="fade"
            workspaces-out enabled=#true speed=1.94 bezier="linear" style="fade"
        "#;

        let standalone =
            parse_animations_config_file(anim_kdl).expect("standalone animations doc should parse");
        assert_eq!(
            standalone.bezier.get("easeOutQuint").and_then(|b| b.points),
            Some([0.23, 1.0, 0.32, 1.0])
        );
        assert_eq!(
            standalone.bezier.get("linear").and_then(|b| b.points),
            Some([0.0, 0.0, 1.0, 1.0])
        );

        let wrapped = format!("animations {{\n{anim_kdl}\n}}");
        let parsed = parse_config_file(&wrapped).expect("animations section should parse");

        let global = parsed.animations.global.as_ref().expect("global present");
        assert_eq!(global.enabled, Some(true));
        assert_eq!(global.speed, Some(1.0));
        assert_eq!(global.bezier.as_deref(), Some("default"));
        assert_eq!(global.style.as_deref(), Some("none"));

        let windows = parsed.animations.windows.as_ref().expect("windows present");
        assert_eq!(windows.enabled, Some(true));
        assert_eq!(windows.speed, Some(1.5));
        assert_eq!(windows.bezier.as_deref(), Some("easeOutQuint"));
        assert_eq!(windows.style.as_deref(), Some("popin 87%"));

        let windows_in = parsed.animations.windows_in.as_ref().expect("windows-in");
        assert_eq!(windows_in.enabled, Some(false));
        assert_eq!(windows_in.speed, Some(4.1));
        assert_eq!(windows_in.style.as_deref(), Some("slide"));

        assert_eq!(
            parsed
                .animations
                .windows_move
                .as_ref()
                .and_then(|n| n.speed),
            Some(4.0)
        );
        assert!(parsed.animations.windows_out.is_some());
        assert!(parsed.animations.fade.is_some());
        assert!(parsed.animations.fade_in.is_some());
        assert!(parsed.animations.fade_out.is_some());
        assert!(parsed.animations.workspaces.is_some());
        assert!(parsed.animations.workspaces_in.is_some());
        assert!(parsed.animations.workspaces_out.is_some());

        // Duplicate bezier name
        assert!(parse_animations_config_file("bezier \"a\" 0 0 1 1\nbezier \"a\" 0.1 0.2 0.3 0.4")
            .is_err());
        // Duplicate animation node
        assert!(parse_animations_config_file("windows enabled=#true\nwindows speed=1.0").is_err());
        // Same field specified as property and child node
        assert!(parse_animations_config_file("windows enabled=#true { enabled #false; }").is_err());
        // Duplicate child field
        assert!(parse_animations_config_file("windows { speed 1; speed 2; }").is_err());
        // Duplicate property on animation node
        assert!(parse_animations_config_file("windows enabled=#true enabled=#false").is_err());
        // Unknown property / child / node / bezier errors
        assert!(parse_animations_config_file("windows unknown=1").is_err());
        assert!(parse_animations_config_file("windows { unknown 1; }").is_err());
        assert!(parse_animations_config_file("unknown-anim enabled=#true").is_err());
        assert!(parse_animations_config_file("windows \"extra\"").is_err());
        assert!(parse_animations_config_file("bezier \"a\" 0 0 1").is_err());
        assert!(parse_animations_config_file("bezier \"a\" 0 0 1 \"bad\"").is_err());
        assert!(parse_animations_config_file("bezier \"a\" 0 0 1 1 prop=1").is_err());
        assert!(parse_animations_config_file("bezier \"a\" 0 0 1 1 { x 1; }").is_err());
        // Duplicate top-level animations section
        assert!(parse_config_file("animations {}\nanimations {}").is_err());
    }

    #[test]
    fn parses_repeatable_outputs_and_rejects_duplicate_connector_names() {
        let kdl = r#"
            output "DP-1" {
                scale 1.5
                tearing #true
                vrr "auto"
                color {
                    tf "srgb"
                    primaries "edid"
                    mode "hdr"
                    sdr-white 203
                    bitdepth 10
                    min-luminance 0
                    max-luminance 1000
                    max-fall 400.5
                }
            }

            output "eDP-1" {
                scale "auto"
                tearing #false
                vrr "off"
                color {
                    mode "sdr"
                }
            }

            output "HDMI-A-1" {
                scale 2
            }
        "#;

        let parsed = parse_config_file(kdl).expect("outputs should parse");
        assert!(matches!(
            parsed.output.scales.get("DP-1"),
            Some(OutputScaleSettingFile::Number(n)) if (*n - 1.5).abs() < f64::EPSILON
        ));
        assert!(matches!(
            parsed.output.scales.get("eDP-1"),
            Some(OutputScaleSettingFile::Text(s)) if s == "auto"
        ));
        assert!(matches!(
            parsed.output.scales.get("HDMI-A-1"),
            Some(OutputScaleSettingFile::Number(n)) if (*n - 2.0).abs() < f64::EPSILON
        ));
        assert_eq!(parsed.output.tearing.get("DP-1"), Some(&true));
        assert_eq!(parsed.output.tearing.get("eDP-1"), Some(&false));
        assert_eq!(parsed.output.vrr.get("DP-1").map(String::as_str), Some("auto"));
        assert_eq!(parsed.output.vrr.get("eDP-1").map(String::as_str), Some("off"));

        let dp1_color = parsed.output.color.get("DP-1").expect("DP-1 color present");
        assert_eq!(dp1_color.tf, "srgb");
        assert_eq!(dp1_color.primaries, "edid");
        assert_eq!(dp1_color.mode, "hdr");
        assert_eq!(dp1_color.sdr_white, Some(203.0));
        assert_eq!(dp1_color.bitdepth, 10);
        assert_eq!(dp1_color.min_luminance, Some(0.0));
        assert_eq!(dp1_color.max_luminance, Some(1000.0));
        assert_eq!(dp1_color.max_fall, Some(400.5));

        let edp_color = parsed
            .output
            .color
            .get("eDP-1")
            .expect("eDP-1 color present");
        assert_eq!(edp_color.tf, "gamma22");
        assert_eq!(edp_color.primaries, "srgb");
        assert_eq!(edp_color.mode, "sdr");
        assert_eq!(edp_color.bitdepth, 8);
        assert_eq!(edp_color.sdr_white, None);

        // Duplicate connector name
        assert!(parse_config_file("output \"DP-1\" {}\noutput \"DP-1\" {}").is_err());
        // Missing name / extra arg / property / missing children
        assert!(parse_config_file("output {}").is_err());
        assert!(parse_config_file("output \"DP-1\" \"extra\" {}").is_err());
        assert!(parse_config_file("output 1 {}").is_err());
        assert!(parse_config_file("output \"DP-1\" prop=1 {}").is_err());
        assert!(parse_config_file("output \"DP-1\"").is_err());
        // Duplicate child keys & unknown nodes & wrong types
        assert!(parse_config_file("output \"DP-1\" { scale 1; scale 2; }").is_err());
        assert!(parse_config_file("output \"DP-1\" { unknown 1; }").is_err());
        assert!(parse_config_file("output \"DP-1\" { scale #true; }").is_err());
        assert!(
            parse_config_file("output \"DP-1\" { color { bitdepth 8; bitdepth 10; }; }").is_err()
        );
        assert!(parse_config_file("output \"DP-1\" { color { bitdepth 10.5; }; }").is_err());
        assert!(parse_config_file("output \"DP-1\" { color { unknown 1; }; }").is_err());
    }

    #[test]
    fn parses_input_touchpad_mouse_and_device_overrides() {
        let kdl = r#"
            input {
                touchpad {
                    tap #true
                    tap-button-map "lrm"
                    tap-and-drag #true
                    drag-lock #false
                    natural-scroll #true
                    dwt #true
                    dwtp #false
                    click-method "clickfinger"
                    scroll-method "two-finger"
                    scroll-button 273
                    scroll-button-lock #false
                    accel-speed 0
                    accel-profile "adaptive"
                    left-handed #false
                    middle-emulation #true
                }
                mouse {
                    tap #false
                    tap-button-map "lmr"
                    click-method "button-areas"
                    scroll-method "on-button-down"
                    scroll-button 274
                    scroll-button-lock #true
                    accel-speed -0.25
                    accel-profile "flat"
                    left-handed #true
                    middle-emulation #false
                }
                device name="Logitech G Pro" sysname="event4" id-path="pci-0000:00:14.0-usb-0:1" {
                    scroll-method "edge"
                    accel-speed -1
                }
                device name="TrackPoint"
            }
        "#;

        let parsed = parse_config_file(kdl).expect("input config should parse");
        assert_eq!(parsed.input.touchpad.tap, Some(true));
        assert_eq!(parsed.input.touchpad.tap_button_map, Some(TapButtonMapConfig::Lrm));
        assert_eq!(parsed.input.touchpad.tap_and_drag, Some(true));
        assert_eq!(parsed.input.touchpad.drag_lock, Some(false));
        assert_eq!(parsed.input.touchpad.natural_scroll, Some(true));
        assert_eq!(parsed.input.touchpad.dwt, Some(true));
        assert_eq!(parsed.input.touchpad.dwtp, Some(false));
        assert_eq!(parsed.input.touchpad.click_method, Some(ClickMethodConfig::Clickfinger));
        assert_eq!(parsed.input.touchpad.scroll_method, Some(ScrollMethodConfig::TwoFinger));
        assert_eq!(parsed.input.touchpad.scroll_button, Some(273));
        assert_eq!(parsed.input.touchpad.scroll_button_lock, Some(false));
        assert_eq!(parsed.input.touchpad.accel_speed, Some(0.0));
        assert_eq!(parsed.input.touchpad.accel_profile, Some(AccelProfileConfig::Adaptive));
        assert_eq!(parsed.input.touchpad.left_handed, Some(false));
        assert_eq!(parsed.input.touchpad.middle_emulation, Some(true));

        assert_eq!(parsed.input.mouse.tap, Some(false));
        assert_eq!(parsed.input.mouse.tap_button_map, Some(TapButtonMapConfig::Lmr));
        assert_eq!(parsed.input.mouse.click_method, Some(ClickMethodConfig::ButtonAreas));
        assert_eq!(parsed.input.mouse.scroll_method, Some(ScrollMethodConfig::OnButtonDown));
        assert_eq!(parsed.input.mouse.scroll_button, Some(274));
        assert_eq!(parsed.input.mouse.scroll_button_lock, Some(true));
        assert_eq!(parsed.input.mouse.accel_speed, Some(-0.25));
        assert_eq!(parsed.input.mouse.accel_profile, Some(AccelProfileConfig::Flat));
        assert_eq!(parsed.input.mouse.left_handed, Some(true));
        assert_eq!(parsed.input.mouse.middle_emulation, Some(false));

        assert_eq!(parsed.input.devices.len(), 2);
        let d0 = &parsed.input.devices[0];
        assert_eq!(d0.name.as_deref(), Some("Logitech G Pro"));
        assert_eq!(d0.sysname.as_deref(), Some("event4"));
        assert_eq!(d0.id_path.as_deref(), Some("pci-0000:00:14.0-usb-0:1"));
        assert_eq!(d0.settings.scroll_method, Some(ScrollMethodConfig::Edge));
        assert_eq!(d0.settings.accel_speed, Some(-1.0));

        let d1 = &parsed.input.devices[1];
        assert_eq!(d1.name.as_deref(), Some("TrackPoint"));
        assert_eq!(d1.sysname, None);
        assert_eq!(d1.id_path, None);
        assert_eq!(d1.settings.accel_speed, None);

        // Error cases
        assert!(parse_config_file("input {}\ninput {}").is_err());
        assert!(parse_config_file("input { touchpad {}\ntouchpad {} }").is_err());
        assert!(parse_config_file("input { mouse {}\nmouse {} }").is_err());
        assert!(parse_config_file("input { unknown {} }").is_err());
        assert!(parse_config_file("input { touchpad { tap-button-map \"rlm\"; } }").is_err());
        assert!(parse_config_file("input { touchpad { click-method \"areas\"; } }").is_err());
        assert!(parse_config_file("input { touchpad { scroll-method \"two_finger\"; } }").is_err());
        assert!(parse_config_file("input { touchpad { accel-profile \"fast\"; } }").is_err());
        assert!(parse_config_file("input { touchpad { tap #true; tap #false; } }").is_err());
        assert!(parse_config_file("input { device \"pos\" {} }").is_err());
        assert!(parse_config_file("input { device unknown=\"x\" {} }").is_err());
        let unknown_non_string = parse_config_file("input { device unknown=1 {} }").unwrap_err();
        assert!(unknown_non_string.to_string().contains("unknown property"));
        assert!(parse_config_file("input { device name=\"a\" name=\"b\" {} }").is_err());
        assert!(parse_config_file("input { device name=1 {} }").is_err());
        assert!(parse_config_file("input { device name=\"a\" { unknown #true; } }").is_err());
    }

    #[test]
    fn parses_and_validates_scroll_factor_and_smooth_scroll() {
        let kdl = r#"
            input {
                mouse {
                    scroll-factor 0.5
                    smooth-scroll #true
                }
                device name="Logitech G Pro" {
                    scroll-factor 2.5
                    smooth-scroll #false
                }
            }
        "#;
        let parsed = parse_config_file(kdl).expect("scroll settings should parse");
        assert_eq!(parsed.input.mouse.scroll_factor, Some(0.5));
        assert_eq!(parsed.input.mouse.smooth_scroll, Some(true));
        assert_eq!(parsed.input.devices.len(), 1);
        assert_eq!(parsed.input.devices[0].settings.scroll_factor, Some(2.5));
        assert_eq!(parsed.input.devices[0].settings.smooth_scroll, Some(false));

        for bad in ["0.0", "-1.0", "25.0"] {
            let err = parse_config_file(&format!("input {{ mouse {{ scroll-factor {bad}; }} }}"))
                .unwrap_err();
            assert!(err.to_string().contains("scroll-factor"), "{err:#}");
        }
    }

    #[test]
    fn parses_repeatable_seats_and_device_match_properties() {
        let kdl = r#"
            seat "seat1" {
                device name="Logitech USB Receiver" sysname="event7" id-path="pci-0000:00:14.0-usb-0:2"
                device name="Keychron K2"
            }
            seat "seat2"
            seat "seat3" {}
        "#;

        let parsed = parse_config_file(kdl).expect("seats should parse");
        assert_eq!(parsed.seat.len(), 3);

        assert_eq!(parsed.seat[0].name, "seat1");
        assert_eq!(parsed.seat[0].devices.len(), 2);
        assert_eq!(parsed.seat[0].devices[0].name.as_deref(), Some("Logitech USB Receiver"));
        assert_eq!(parsed.seat[0].devices[0].sysname.as_deref(), Some("event7"));
        assert_eq!(parsed.seat[0].devices[0].id_path.as_deref(), Some("pci-0000:00:14.0-usb-0:2"));
        assert_eq!(parsed.seat[0].devices[1].name.as_deref(), Some("Keychron K2"));
        assert_eq!(parsed.seat[0].devices[1].sysname, None);
        assert_eq!(parsed.seat[0].devices[1].id_path, None);

        assert_eq!(parsed.seat[1].name, "seat2");
        assert!(parsed.seat[1].devices.is_empty());
        assert_eq!(parsed.seat[2].name, "seat3");
        assert!(parsed.seat[2].devices.is_empty());

        // Error cases
        assert!(parse_config_file("seat").is_err());
        assert!(parse_config_file("seat \"a\" \"b\"").is_err());
        assert!(parse_config_file("seat 1").is_err());
        assert!(parse_config_file("seat \"seat1\" prop=1").is_err());
        assert!(parse_config_file("seat \"seat1\" { unknown; }").is_err());
        assert!(parse_config_file("seat \"seat1\" { device \"pos\"; }").is_err());
        assert!(parse_config_file("seat \"seat1\" { device name=\"a\" {}; }").is_err());
        assert!(parse_config_file("seat \"seat1\" { device unknown=\"a\"; }").is_err());
        assert!(parse_config_file("seat \"seat1\" { device name=\"a\" name=\"b\"; }").is_err());
        assert!(parse_config_file("seat \"seat1\" { device sysname=1; }").is_err());
    }

    #[test]
    fn parses_binds_mouse_binds_gestures_and_all_18_actions() {
        let kdl = r#"
            binds {
                Super+Return { spawn "foot"; }
                Super+Shift+E { quit; }
                Super+Shift+R { reload-config; }
                Super+Page_Down { workspace-next; }
                Super+Page_Up { workspace-previous; }
                Super+Q { close; }
                Super+J { focus-next; }
                Super+K { focus-previous; }
                Super+F { toggle-floating; }
                Super+Shift+F { toggle-fullscreen; }
                Super+Escape { toggle-shortcuts-inhibit; }
                Super+O { power-off-outputs; }
                Super+Shift+O { power-on-outputs; }
                Super+N { toggle-night-light; }
                Super+D { dim; }
                Super+Shift+D { dim 0.45; }
                Super+U { undim; }
                Super+1 { workspace-index 1; }
                Super+Shift+1 { move-to-workspace 2; }
            }

            mouse-binds {
                Super+mouse:left { move-window; }
                Super+mouse:right { resize-window; }
            }

            gestures {
                swipe:3:left { workspace-next; }
                swipe:3:right { workspace-previous; }
                swipe:4:up { spawn "rofi -show drun"; }
            }
        "#;

        let parsed = parse_config_file(kdl).expect("binds, mouse-binds, and gestures should parse");
        assert_eq!(parsed.bindings.len(), 19);

        let spawn = parsed.bindings.get("Super+Return").expect("spawn binding");
        assert_eq!(spawn.action, "spawn");
        assert_eq!(spawn.command.as_deref(), Some("foot"));
        assert_eq!(spawn.index, None);
        assert_eq!(spawn.brightness, None);

        for (key, expected_action) in [
            ("Super+Shift+E", "quit"),
            ("Super+Shift+R", "reload-config"),
            ("Super+Page_Down", "workspace-next"),
            ("Super+Page_Up", "workspace-previous"),
            ("Super+Q", "close"),
            ("Super+J", "focus-next"),
            ("Super+K", "focus-previous"),
            ("Super+F", "toggle-floating"),
            ("Super+Shift+F", "toggle-fullscreen"),
            ("Super+Escape", "toggle-shortcuts-inhibit"),
            ("Super+O", "power-off-outputs"),
            ("Super+Shift+O", "power-on-outputs"),
            ("Super+N", "toggle-night-light"),
            ("Super+U", "undim"),
        ] {
            let entry = parsed.bindings.get(key).expect(expected_action);
            assert_eq!(entry.action, expected_action);
            assert_eq!(entry.command, None);
            assert_eq!(entry.index, None);
            assert_eq!(entry.brightness, None);
        }

        let dim_default = parsed.bindings.get("Super+D").expect("dim default");
        assert_eq!(dim_default.action, "dim");
        assert_eq!(dim_default.brightness, None);

        let dim_explicit = parsed.bindings.get("Super+Shift+D").expect("dim explicit");
        assert_eq!(dim_explicit.action, "dim");
        assert_eq!(dim_explicit.brightness, Some(0.45));

        let ws_idx = parsed.bindings.get("Super+1").expect("workspace-index");
        assert_eq!(ws_idx.action, "workspace-index");
        assert_eq!(ws_idx.index, Some(1));

        let move_ws = parsed
            .bindings
            .get("Super+Shift+1")
            .expect("move-to-workspace");
        assert_eq!(move_ws.action, "move-to-workspace");
        assert_eq!(move_ws.index, Some(2));

        assert_eq!(
            parsed.mouse_bindings.get("Super+mouse:left"),
            Some(&MouseBindingAction::MoveWindow)
        );
        assert_eq!(
            parsed.mouse_bindings.get("Super+mouse:right"),
            Some(&MouseBindingAction::ResizeWindow)
        );

        assert_eq!(parsed.gestures.len(), 3);
        assert_eq!(
            parsed
                .gestures
                .get("swipe:3:left")
                .map(|a| a.action.as_str()),
            Some("workspace-next")
        );
        assert_eq!(
            parsed
                .gestures
                .get("swipe:4:up")
                .and_then(|a| a.command.as_deref()),
            Some("rofi -show drun")
        );

        // Error cases: duplicates, unknown actions, wrong args/properties/children
        assert!(parse_config_file("binds {}\nbinds {}").is_err());
        assert!(parse_config_file("mouse-binds {}\nmouse-binds {}").is_err());
        assert!(parse_config_file("gestures {}\ngestures {}").is_err());
        assert!(parse_config_file("binds { Super+Q { close; }; Super+Q { quit; }; }").is_err());
        assert!(
            parse_config_file(
                "mouse-binds { Super+mouse:left { move-window; }; Super+mouse:left { resize-window; }; }"
            )
            .is_err()
        );
        assert!(parse_config_file("gestures { swipe:3:left { close; }; swipe:3:left { quit; }; }")
            .is_err());
        assert!(parse_config_file("binds { Super+Q { unknown-action; }; }").is_err());
        assert!(parse_config_file("binds { Super+Q { quit 1; }; }").is_err());
        assert!(parse_config_file("binds { Super+Q { spawn; }; }").is_err());
        assert!(parse_config_file("binds { Super+Q { spawn \"a\" \"b\"; }; }").is_err());
        assert!(parse_config_file("binds { Super+Q { workspace-index; }; }").is_err());
        assert!(parse_config_file("binds { Super+Q { workspace-index -1; }; }").is_err());
        assert!(parse_config_file("binds { Super+Q { move-to-workspace 1.5; }; }").is_err());
        assert!(parse_config_file("binds { Super+Q { dim 0.5 0.6; }; }").is_err());
        assert!(parse_config_file("binds { Super+Q { dim \"half\"; }; }").is_err());
        assert!(parse_config_file("binds { Super+Q {}; }").is_err());
        assert!(parse_config_file("binds { Super+Q { close; quit; }; }").is_err());
        assert!(parse_config_file("binds { Super+Q \"arg\" { close; }; }").is_err());
        assert!(parse_config_file("binds { Super+Q p=1 { close; }; }").is_err());
        assert!(parse_config_file("binds { Super+Q { close p=1; }; }").is_err());
        assert!(parse_config_file("binds { Super+Q { close { x; }; }; }").is_err());
        assert!(parse_config_file("mouse-binds { Super+mouse:left { close; }; }").is_err());
        assert!(parse_config_file("mouse-binds { Super+mouse:left { move-window 1; }; }").is_err());
        assert!(
            parse_config_file("mouse-binds { Super+mouse:left { resize-window p=1; }; }").is_err()
        );
        assert!(parse_config_file("mouse-binds { Super+mouse:left { move-window {}; }; }").is_err());
    }

    #[test]
    fn parses_idle_hooks_and_timeouts_and_rejects_missing_on_timeout() {
        let kdl = r#"
            idle {
                before-sleep { spawn "swaylock"; }
                after-sleep { power-on-outputs; }
                on-lock { power-off-outputs; }
                on-unlock { undim; }

                timeout 150 ignore-inhibitors=#true {
                    on-timeout { dim 0.3; }
                    on-resume { undim; }
                }

                timeout 300 {
                    on-timeout { power-off-outputs; }
                }
            }
        "#;

        let parsed = parse_config_file(kdl).expect("idle config should parse");
        assert_eq!(
            parsed
                .idle
                .before_sleep
                .as_ref()
                .and_then(|a| a.command.as_deref()),
            Some("swaylock")
        );
        assert_eq!(
            parsed.idle.after_sleep.as_ref().map(|a| a.action.as_str()),
            Some("power-on-outputs")
        );
        assert_eq!(
            parsed.idle.on_lock.as_ref().map(|a| a.action.as_str()),
            Some("power-off-outputs")
        );
        assert_eq!(parsed.idle.on_unlock.as_ref().map(|a| a.action.as_str()), Some("undim"));

        assert_eq!(parsed.idle.timeouts.len(), 2);
        let t0 = &parsed.idle.timeouts[0];
        assert_eq!(t0.timeout, 150);
        assert!(t0.ignore_inhibitors);
        assert_eq!(t0.on_timeout.action, "dim");
        assert_eq!(t0.on_timeout.brightness, Some(0.3));
        assert_eq!(t0.on_resume.as_ref().map(|a| a.action.as_str()), Some("undim"));

        let t1 = &parsed.idle.timeouts[1];
        assert_eq!(t1.timeout, 300);
        assert!(!t1.ignore_inhibitors);
        assert_eq!(t1.on_timeout.action, "power-off-outputs");
        assert!(t1.on_resume.is_none());

        // Error cases
        assert!(parse_config_file("idle {}\nidle {}").is_err());
        assert!(parse_config_file("idle { unknown {}; }").is_err());
        assert!(parse_config_file("idle { before-sleep { undim; }; before-sleep { undim; }; }")
            .is_err());
        assert!(parse_config_file("idle { before-sleep 1 { undim; }; }").is_err());
        assert!(parse_config_file("idle { before-sleep p=1 { undim; }; }").is_err());
        assert!(parse_config_file("idle { timeout 60 {}; }").is_err());
        assert!(parse_config_file("idle { timeout 60 { on-resume { undim; }; }; }").is_err());
        assert!(parse_config_file("idle { timeout 60; }").is_err());
        assert!(parse_config_file("idle { timeout { on-timeout { undim; }; }; }").is_err());
        assert!(parse_config_file("idle { timeout 60 120 { on-timeout { undim; }; }; }").is_err());
        assert!(parse_config_file("idle { timeout -5 { on-timeout { undim; }; }; }").is_err());
        assert!(parse_config_file("idle { timeout 60.5 { on-timeout { undim; }; }; }").is_err());
        assert!(parse_config_file(
            "idle { timeout 60 ignore-inhibitors=\"yes\" { on-timeout { undim; }; }; }"
        )
        .is_err());
        assert!(parse_config_file(
            "idle { timeout 60 ignore-inhibitors=#true ignore-inhibitors=#false { on-timeout { undim; }; }; }"
        )
        .is_err());
        assert!(parse_config_file("idle { timeout 60 extra=#true { on-timeout { undim; }; }; }")
            .is_err());
        assert!(parse_config_file(
            "idle { timeout 60 { on-timeout { dim; }; on-timeout { undim; }; }; }"
        )
        .is_err());
        assert!(parse_config_file(
            "idle { timeout 60 { on-timeout { dim; }; unknown { undim; }; }; }"
        )
        .is_err());
    }

    #[test]
    fn full_kdl_document_compiles_through_runtime_config_compile() {
        use std::path::PathBuf;

        use crate::{
            animation_config::{AnimationNode, AnimationStyle},
            config::{
                DrrMode, OutputColorMode, OutputColorPrimaries, OutputColorTransfer,
                OutputScaleSetting, RendererSelection, RuntimeConfig, SwipeDirection, VrrMode,
                XwaylandScalingMode,
            },
            night_light::NightBrightness,
            state::FractionalScale,
            xkb::Xkb,
        };

        let kdl = r##"
            general {
                cursor-theme "Bibata"
                cursor-size 28
                outer-gap 10
                inner-gap 5
                renderer "vulkan"
                import-environment #false
                allow-tearing #false
                send-content-type #false
                fullscreen-hides-top-layer #false
                vrr "auto"
                exec-once "waybar"
                exec-once "mako"
            }

            xwayland {
                enabled #false
                scaling-mode "downscaled"
            }

            session-management {
                enabled #false
            }

            color-management {
                enabled #false
            }

            night-light {
                enabled #true
                temperature 4000
                night-brightness 0.8
            }

            tiling {
                drag {
                    threshold 12
                    precise-mouse-move #true
                    split-ratio 1.2
                    preview-scale 0.75
                }
            }

            decorations {
                rounding 8
                rounding-power 2.5
                resize-grab-extent 16
                border {
                    size 2
                    active-start-color "#112233ff"
                    active-end-color "#445566ff"
                    inactive-start-color "#778899ff"
                    inactive-end-color "#aabbccff"
                    gradient-angle-degrees 90
                }
                shadow {
                    radius 12
                    offset-x 2
                    offset-y 6
                    color "#000000aa"
                    power 3.0
                }
            }

            effects {
                blur {
                    enabled #true
                    radius 16
                    passes 3
                }
                opacity {
                    active-alpha 245
                    inactive-alpha 210
                    inactive-dim 20
                }
            }

            animations {
                bezier "smooth" 0.25 1 0.5 1
                global enabled=#true speed=2.0 bezier="smooth" style=""
                windows enabled=#true speed=3.0 bezier="smooth" style="popin 80%"
                workspaces enabled=#true speed=2.5 bezier="smooth" style="slide"
            }

            binds {
                Super+Return { spawn "foot"; }
                Super+Q { close; }
                Super+1 { workspace-index 1; }
            }

            mouse-binds {
                Super+mouse:left { move-window; }
                Super+mouse:right { resize-window; }
            }

            gestures {
                swipe:3:left { workspace-next; }
                swipe:4:up { toggle-fullscreen; }
            }

            output "DP-1" {
                scale 1.5
                tearing #true
                vrr "on"
                color {
                    tf "srgb"
                    primaries "edid"
                    mode "hdr"
                    sdr-white 203
                    bitdepth 10
                    min-luminance 0.05
                    max-luminance 1000
                    max-fall 400
                }
            }

            output "eDP-1" {
                scale "auto"
                tearing #false
                vrr "off"
                drr "auto"
            }

            idle {
                before-sleep { spawn "swaylock"; }
                after-sleep { power-on-outputs; }
                on-lock { dim 0.2; }
                on-unlock { undim; }
                timeout 180 ignore-inhibitors=#true {
                    on-timeout { dim 0.4; }
                    on-resume { undim; }
                }
                timeout 600 {
                    on-timeout { power-off-outputs; }
                }
            }

            input {
                touchpad {
                    tap #false
                    tap-button-map "lmr"
                    natural-scroll #true
                    click-method "clickfinger"
                    scroll-method "two-finger"
                    accel-speed 0.25
                    accel-profile "flat"
                }
                mouse {
                    natural-scroll #false
                    scroll-method "on-button-down"
                    scroll-button 274
                    scroll-button-lock #true
                    accel-speed -0.5
                    accel-profile "adaptive"
                    left-handed #true
                    middle-emulation #true
                }
                device name="TrackPoint" {
                    scroll-method "edge"
                    accel-speed 0.1
                }
            }

            seat "seat1" {
                device name="Keychron K2" sysname="event3"
                device id-path="pci-0000:00:14.0-usb-0:1"
            }
        "##;

        let parsed = parse_config_file(kdl).expect("full KDL document should parse");
        let compiled = RuntimeConfig::compile(PathBuf::from("config.kdl"), parsed, &Xkb::new())
            .expect("full KDL document should compile");

        assert_eq!(compiled.path(), PathBuf::from("config.kdl"));

        assert_eq!(compiled.general.cursor_theme, "Bibata");
        assert_eq!(compiled.general.cursor_size, 28);
        assert_eq!(compiled.general.outer_gap, 10);
        assert_eq!(compiled.general.inner_gap, 5);
        assert_eq!(compiled.general.renderer, RendererSelection::Vulkan);
        assert!(!compiled.general.import_environment);
        assert!(!compiled.general.allow_tearing);
        assert!(!compiled.general.send_content_type);
        assert!(!compiled.general.fullscreen_hides_top_layer);
        assert_eq!(compiled.general.vrr, VrrMode::Auto);
        assert_eq!(compiled.general.exec_once, vec!["waybar", "mako"]);

        assert!(!compiled.xwayland.enabled);
        assert_eq!(compiled.xwayland.scaling_mode, XwaylandScalingMode::Downscaled);
        assert!(!compiled.session_management.enabled);
        assert!(!compiled.color_management.enabled);

        assert!(compiled.night_light.enabled);
        assert_eq!(compiled.night_light.temperature, 4000);
        assert_eq!(compiled.night_light.night_brightness, NightBrightness::from_f32(0.8).unwrap());

        assert_eq!(compiled.tiling.drag.threshold, 12);
        assert!(compiled.tiling.drag.precise_mouse_move);
        assert!((compiled.tiling.drag.split_ratio.get() - 1.2).abs() < 1e-6);
        assert!((compiled.tiling.drag.preview_scale.get() - 0.75).abs() < 1e-6);

        assert_eq!(compiled.decorations.rounding, 8);
        assert!((compiled.decorations.rounding_power.get() - 2.5).abs() < 1e-6);
        assert_eq!(compiled.decorations.resize_grab_extent, 16);
        assert_eq!(compiled.decorations.border.size, 2);
        assert_eq!(compiled.decorations.border.gradient_angle_degrees, 90);
        assert_eq!(compiled.decorations.shadow.radius, 12);
        assert_eq!(compiled.decorations.shadow.offset_x, 2);
        assert_eq!(compiled.decorations.shadow.offset_y, 6);
        assert!((compiled.decorations.shadow.power.get() - 3.0).abs() < 1e-6);

        assert!(compiled.effects.blur.enabled);
        assert_eq!(compiled.effects.blur.radius, 16);
        assert_eq!(compiled.effects.blur.passes, 3);
        assert_eq!(compiled.effects.opacity.active_alpha, 245);
        assert_eq!(compiled.effects.opacity.inactive_alpha, 210);
        assert_eq!(compiled.effects.opacity.inactive_dim, 20);

        let windows_anim = compiled.animations.node(AnimationNode::Windows);
        assert!(windows_anim.enabled());
        assert_eq!(windows_anim.speed(), 3.0);
        assert_eq!(windows_anim.style(), AnimationStyle::Popin { percent: 80 });
        assert_eq!(compiled.animations.workspace().style(), AnimationStyle::Slide { edge: None });

        assert_eq!(compiled.bindings.len(), 3);
        assert_eq!(compiled.mouse_bindings.len(), 2);
        assert_eq!(compiled.gesture_bindings.len(), 2);
        assert_eq!(compiled.gesture_bindings[0].fingers, 3);
        assert_eq!(compiled.gesture_bindings[0].direction, SwipeDirection::Left);
        assert_eq!(compiled.gesture_bindings[1].fingers, 4);
        assert_eq!(compiled.gesture_bindings[1].direction, SwipeDirection::Up);

        assert_eq!(
            compiled.output_scale("DP-1"),
            Some(OutputScaleSetting::Fixed(FractionalScale::try_from_f64(1.5).unwrap()))
        );
        assert_eq!(compiled.output_scale("eDP-1"), Some(OutputScaleSetting::Auto));
        assert!(compiled.output_allows_tearing("DP-1"));
        assert!(!compiled.output_allows_tearing("eDP-1"));
        assert_eq!(compiled.output_vrr_entry("DP-1"), Some(VrrMode::On));
        assert_eq!(compiled.output_vrr_entry("eDP-1"), Some(VrrMode::Off));
        assert_eq!(compiled.general.drr, DrrMode::Battery);
        assert_eq!(compiled.general.drr_idle_ms, 3000);
        assert_eq!(compiled.output_drr_entry("eDP-1"), Some(DrrMode::Auto));

        let dp1_color = compiled.output_color("DP-1");
        assert_eq!(dp1_color.tf, OutputColorTransfer::Srgb);
        assert_eq!(dp1_color.primaries, OutputColorPrimaries::Edid);
        assert_eq!(dp1_color.mode, OutputColorMode::Hdr);
        assert_eq!(dp1_color.sdr_white, 203.0);
        assert!(dp1_color.sdr_white_explicit);
        assert_eq!(dp1_color.bitdepth, 10);
        assert_eq!(dp1_color.min_luminance, Some(0.05));
        assert_eq!(dp1_color.max_luminance, Some(1000.0));
        assert_eq!(dp1_color.max_fall, Some(400.0));

        assert!(compiled.idle.before_sleep.is_some());
        assert!(compiled.idle.after_sleep.is_some());
        assert!(compiled.idle.on_lock.is_some());
        assert!(compiled.idle.on_unlock.is_some());
        assert_eq!(compiled.idle.timeouts.len(), 2);
        assert_eq!(compiled.idle.timeouts[0].timeout_secs, 180);
        assert!(compiled.idle.timeouts[0].ignore_inhibitors);
        assert!(compiled.idle.timeouts[0].on_resume.is_some());
        assert_eq!(compiled.idle.timeouts[1].timeout_secs, 600);
        assert!(!compiled.idle.timeouts[1].ignore_inhibitors);
        assert!(compiled.idle.timeouts[1].on_resume.is_none());

        assert_eq!(compiled.input.touchpad.tap, Some(false));
        assert_eq!(compiled.input.touchpad.tap_button_map, Some(TapButtonMapConfig::Lmr));
        assert_eq!(compiled.input.mouse.scroll_button, Some(274));
        assert_eq!(compiled.input.devices.len(), 1);
        assert_eq!(compiled.input.devices[0].match_rule.name.as_deref(), Some("TrackPoint"));

        assert_eq!(compiled.seats.len(), 1);
        assert_eq!(compiled.seats[0].name, "seat1");
        assert_eq!(compiled.seats[0].devices.len(), 2);
        assert_eq!(compiled.seats[0].devices[0].name.as_deref(), Some("Keychron K2"));
        assert_eq!(compiled.seats[0].devices[0].sysname.as_deref(), Some("event3"));
        assert_eq!(
            compiled.seats[0].devices[1].id_path.as_deref(),
            Some("pci-0000:00:14.0-usb-0:1")
        );
    }

    #[test]
    fn rejects_f32_overflow_and_coerces_integer_dim_brightness() {
        let night_overflow = parse_config_file("night-light { night-brightness 1e300; }")
            .expect_err("1e300 night-brightness should overflow f32");
        assert!(night_overflow.to_string().contains("overflows f32"));

        let dim_overflow = parse_config_file("binds { Super+D { dim 1e300; }; }")
            .expect_err("1e300 dim brightness should overflow f32");
        assert!(dim_overflow.to_string().contains("overflows f32"));

        let dim_int =
            parse_config_file("binds { Super+D { dim 1; }; }").expect("dim 1 should coerce to f32");
        assert_eq!(dim_int.bindings["Super+D"].brightness, Some(1.0));
    }

    #[test]
    fn example_kdl_config_parses_and_compiles() {
        use std::path::PathBuf;

        use crate::{
            config::{RuntimeConfig, TilingDragConfig},
            xkb::Xkb,
        };

        let input = include_str!("../config.kdl.example");
        let parsed = parse_config_file(input).expect("config.kdl.example should parse");
        let compiled =
            RuntimeConfig::compile(PathBuf::from("config.kdl.example"), parsed, &Xkb::new())
                .expect("config.kdl.example should compile");
        assert_eq!(compiled.tiling.drag, TilingDragConfig::default());
        assert_eq!(compiled.bindings.len(), 19);
        assert_eq!(compiled.mouse_bindings.len(), 2);
        assert_eq!(compiled.gesture_bindings.len(), 2);
    }

    #[test]
    fn include_overlays_scalars_maps_outputs_animations_idle_and_seats() {
        let dir = crate::test_support::Temp::new_dir().unwrap();
        let root_dir = dir.to_path_buf();
        let base_path = root_dir.join("base.kdl");
        let hooks_path = root_dir.join("idle-hooks.kdl");
        let override_path = root_dir.join("override.kdl");
        let empty_path = root_dir.join("empty.kdl");
        let root_path = root_dir.join("config.kdl");

        std::fs::write(
            &base_path,
            r##"
            general {
                cursor-theme "Adwaita"
                outer-gap 12
                inner-gap 4
                exec-once "waybar"
            }

            decorations {
                rounding 8
                border {
                    size 2
                    active-start-color "#112233ff"
                }
            }

            input {
                touchpad {
                    tap #true
                    natural-scroll #false
                }
                device name="Base Mouse" {
                    accel-speed 0.2
                }
            }

            binds {
                Super+Return { spawn "foot"; }
                Super+Escape { toggle-shortcuts-inhibit; }
                Super+Q { close; }
            }

            mouse-binds {
                Super+mouse:left { move-window; }
                Super+mouse:right { resize-window; }
            }

            gestures {
                swipe:3:left { workspace-next; }
                swipe:3:right { workspace-previous; }
            }

            output "DP-1" {
                scale 1.5
                vrr "auto"
                color {
                    mode "hdr"
                    tf "srgb"
                    primaries "edid"
                    bitdepth 8
                }
            }

            animations {
                bezier "a" 0.1 0.2 0.3 0.4
                bezier "b" 0 0 1 1
                windows enabled=#true speed=2.0 bezier="a" style="slide"
            }

            idle {
                before-sleep { spawn "swaylock"; }
                on-lock { dim 0.2; }
                timeout 100 { on-timeout { dim 0.5; } }
                timeout 200 { on-timeout { power-off-outputs; } }
            }

            seat "seat1" {
                device name="Base Keyboard"
            }
            seat "seat2" {
                device name="Aux Mouse"
            }
            "##,
        )
        .unwrap();

        // File with only idle hook (no timeouts) must preserve inherited timeouts.
        std::fs::write(
            &hooks_path,
            r#"
            idle {
                on-unlock { undim; }
            }
            "#,
        )
        .unwrap();

        std::fs::write(&empty_path, "").unwrap();

        std::fs::write(
            &override_path,
            r#"
            general {
                inner-gap 8
                exec-once "mako"
            }

            decorations {
                border {
                    size 4
                }
            }

            input {
                touchpad {
                    natural-scroll #true
                }
                device name="Override Mouse" {
                    accel-speed -0.5
                }
            }

            binds {
                Super+Return { spawn "alacritty"; }
                Super+Escape #null
                Super+NonExistent #null
            }

            mouse-binds {
                Super+mouse:right #null
            }

            gestures {
                swipe:3:right #null
                swipe:4:up { toggle-fullscreen; }
            }

            output "DP-1" {
                color {
                    bitdepth 10
                }
            }

            animations {
                bezier "b" 0.25 1 0.5 1
                windows speed=3.5
            }

            idle {
                timeout 300 { on-timeout { power-off-outputs; } }
            }

            seat "seat1" {
                device name="Override Keyboard"
            }
            seat "seat3" {
                device name="Tablet"
            }
            "#,
        )
        .unwrap();

        let root_kdl = r#"
            include "base.kdl"
            include "empty.kdl"
            general {
                outer-gap 16
            }
            include "idle-hooks.kdl"
            include "override.kdl"
            include "empty.kdl"
        "#;
        std::fs::write(&root_path, root_kdl).unwrap();

        let (parsed, included) =
            parse_config_file_from_path(&root_path, root_kdl).expect("includes should merge");

        assert_eq!(included, vec![base_path, empty_path, hooks_path, override_path]);

        // Scalar overlay preserves sibling fields; root between base and override works in order.
        assert_eq!(parsed.general.cursor_theme, "Adwaita");
        assert_eq!(parsed.general.outer_gap, 16);
        assert_eq!(parsed.general.inner_gap, 8);
        assert_eq!(parsed.general.exec_once, vec!["waybar", "mako"]);

        assert_eq!(parsed.decorations.rounding, 8);
        assert_eq!(parsed.decorations.border.size, 4);
        assert_eq!(parsed.decorations.border.active_start_color, "#112233ff");

        assert_eq!(parsed.input.touchpad.tap, Some(true));
        assert_eq!(parsed.input.touchpad.natural_scroll, Some(true));
        assert_eq!(parsed.input.devices.len(), 2);
        assert_eq!(parsed.input.devices[0].name.as_deref(), Some("Base Mouse"));
        assert_eq!(parsed.input.devices[1].name.as_deref(), Some("Override Mouse"));

        // Binds, mouse-binds, gestures: override + #null unbind (idempotent for absent keys).
        assert_eq!(
            parsed
                .bindings
                .get("Super+Return")
                .and_then(|a| a.command.as_deref()),
            Some("alacritty")
        );
        assert!(!parsed.bindings.contains_key("Super+Escape"));
        assert!(!parsed.bindings.contains_key("Super+NonExistent"));
        assert_eq!(parsed.bindings.get("Super+Q").map(|a| a.action.as_str()), Some("close"));

        assert_eq!(
            parsed.mouse_bindings.get("Super+mouse:left"),
            Some(&MouseBindingAction::MoveWindow)
        );
        assert!(!parsed.mouse_bindings.contains_key("Super+mouse:right"));

        assert_eq!(
            parsed
                .gestures
                .get("swipe:3:left")
                .map(|a| a.action.as_str()),
            Some("workspace-next")
        );
        assert!(!parsed.gestures.contains_key("swipe:3:right"));
        assert_eq!(
            parsed.gestures.get("swipe:4:up").map(|a| a.action.as_str()),
            Some("toggle-fullscreen")
        );

        // Output color merges per-field and preserves output-level scale/vrr.
        assert!(matches!(
            parsed.output.scales.get("DP-1"),
            Some(OutputScaleSettingFile::Number(n)) if (*n - 1.5).abs() < f64::EPSILON
        ));
        assert_eq!(parsed.output.vrr.get("DP-1").map(String::as_str), Some("auto"));
        let dp1_color = parsed.output.color.get("DP-1").expect("DP-1 color present");
        assert_eq!(dp1_color.mode, "hdr");
        assert_eq!(dp1_color.tf, "srgb");
        assert_eq!(dp1_color.primaries, "edid");
        assert_eq!(dp1_color.bitdepth, 10);

        // Animations merge beziers by key and overlay Option fields per node.
        assert_eq!(
            parsed.animations.bezier.get("a").and_then(|b| b.points),
            Some([0.1, 0.2, 0.3, 0.4])
        );
        assert_eq!(
            parsed.animations.bezier.get("b").and_then(|b| b.points),
            Some([0.25, 1.0, 0.5, 1.0])
        );
        let windows_anim = parsed.animations.windows.as_ref().expect("windows anim");
        assert_eq!(windows_anim.enabled, Some(true));
        assert_eq!(windows_anim.speed, Some(3.5));
        assert_eq!(windows_anim.bezier.as_deref(), Some("a"));
        assert_eq!(windows_anim.style.as_deref(), Some("slide"));

        // Idle: hooks preserved across files; timeouts preserved when omitted, replaced when defined.
        assert_eq!(
            parsed
                .idle
                .before_sleep
                .as_ref()
                .and_then(|a| a.command.as_deref()),
            Some("swaylock")
        );
        assert_eq!(parsed.idle.on_lock.as_ref().map(|a| a.action.as_str()), Some("dim"));
        assert_eq!(parsed.idle.on_unlock.as_ref().map(|a| a.action.as_str()), Some("undim"));
        assert_eq!(parsed.idle.timeouts.len(), 1);
        assert_eq!(parsed.idle.timeouts[0].timeout, 300);

        // Seat: same-name replacement in place, new seats appended.
        assert_eq!(parsed.seat.len(), 3);
        assert_eq!(parsed.seat[0].name, "seat1");
        assert_eq!(parsed.seat[0].devices[0].name.as_deref(), Some("Override Keyboard"));
        assert_eq!(parsed.seat[1].name, "seat2");
        assert_eq!(parsed.seat[2].name, "seat3");
    }

    #[test]
    fn include_optional_missing_file_is_skipped_and_recorded_for_watching() {
        let dir = crate::test_support::Temp::new_dir().unwrap();
        let root_dir = dir.to_path_buf();
        let root_path = root_dir.join("config.kdl");
        let missing_one = root_dir.join("missing.kdl");
        let missing_two = root_dir.join("sub/also-missing.kdl");

        let root_kdl = r#"
            include optional=#true "missing.kdl"
            include optional=#true "sub/also-missing.kdl"
            include optional=#true "missing.kdl"
            general {
                outer-gap 10
            }
        "#;

        let (parsed, included) = parse_config_file_from_path(&root_path, root_kdl)
            .expect("optional missing should skip");
        assert_eq!(parsed.general.outer_gap, 10);
        assert_eq!(included, vec![missing_one, missing_two]);
    }

    #[test]
    fn include_rejects_missing_required_file_cycles_depth_limit_and_same_file_duplicates() {
        // In-memory parse_config_file rejects include.
        let no_path_err = parse_config_file("include \"base.kdl\"").unwrap_err();
        assert!(no_path_err.to_string().contains("file path"));

        let dir = crate::test_support::Temp::new_dir().unwrap();
        let root_dir = dir.to_path_buf();
        let root_path = root_dir.join("config.kdl");

        // Missing required include names both including file and target.
        let missing_target = root_dir.join("missing.kdl");
        let missing_err =
            parse_config_file_from_path(&root_path, "include \"missing.kdl\"").unwrap_err();
        let missing_msg = missing_err.to_string();
        assert!(missing_msg.contains(&root_path.display().to_string()), "{missing_msg}");
        assert!(missing_msg.contains(&missing_target.display().to_string()), "{missing_msg}");

        let explicit_req_err =
            parse_config_file_from_path(&root_path, "include optional=#false \"missing.kdl\"")
                .unwrap_err();
        assert!(explicit_req_err
            .to_string()
            .contains(&missing_target.display().to_string()));

        // Invalid include node syntax.
        for bad_include in [
            "include",
            "include \"\"",
            "include 1",
            "include \"a.kdl\" \"b.kdl\"",
            "include \"a.kdl\" unknown=#true",
            "include \"a.kdl\" optional=\"yes\"",
            "include \"a.kdl\" optional=#true optional=#false",
            "include \"a.kdl\" { child; }",
        ] {
            assert!(
                parse_config_file_from_path(&root_path, bad_include).is_err(),
                "expected error for `{bad_include}`"
            );
        }

        // Direct self-cycle.
        let self_path = root_dir.join("self.kdl");
        std::fs::write(&self_path, "include \"self.kdl\"").unwrap();
        let self_cycle_err =
            parse_config_file_from_path(&root_path, "include \"self.kdl\"").unwrap_err();
        assert!(self_cycle_err
            .to_string()
            .contains("circular config include detected"));

        // Indirect cycle a -> b -> a.
        let a_path = root_dir.join("a.kdl");
        let b_path = root_dir.join("b.kdl");
        std::fs::write(&a_path, "include \"b.kdl\"").unwrap();
        std::fs::write(&b_path, "include \"a.kdl\"").unwrap();
        let indirect_err =
            parse_config_file_from_path(&root_path, "include \"a.kdl\"").unwrap_err();
        assert!(indirect_err
            .to_string()
            .contains("circular config include detected"));

        // Depth limit: 16 nested includes allowed, 17th rejected.
        let depth_dir = root_dir.join("depth");
        std::fs::create_dir_all(&depth_dir).unwrap();
        for level in 1..=17 {
            let file = depth_dir.join(format!("l{level}.kdl"));
            if level < 17 {
                std::fs::write(&file, format!("include \"l{}.kdl\"", level + 1)).unwrap();
            } else {
                std::fs::write(&file, "general { outer-gap 42; }").unwrap();
            }
        }
        // Starting at l1 (depth 0) reaches l17 at depth 16 -> allowed.
        let l1_path = depth_dir.join("l1.kdl");
        let l1_input = std::fs::read_to_string(&l1_path).unwrap();
        let (ok_depth, _) =
            parse_config_file_from_path(&l1_path, &l1_input).expect("depth 16 should succeed");
        assert_eq!(ok_depth.general.outer_gap, 42);

        // Including l1 from root_path puts l17 at depth 17 -> rejected.
        let depth_err =
            parse_config_file_from_path(&root_path, "include \"depth/l1.kdl\"").unwrap_err();
        assert!(depth_err
            .to_string()
            .contains("include depth exceeded maximum (16)"));

        // Same-file duplicate rejection is preserved (including seats & #null unbind).
        let dup_seat_path = root_dir.join("dup-seat.kdl");
        std::fs::write(&dup_seat_path, "seat \"seat1\"\nseat \"seat1\"\n").unwrap();
        let dup_seat_err =
            parse_config_file_from_path(&root_path, "include \"dup-seat.kdl\"").unwrap_err();
        assert!(dup_seat_err
            .to_string()
            .contains("duplicate [[seat]] `seat1`"));

        for dup_kdl in [
            "general {}\ngeneral {}",
            "binds { Super+Q { close; }; Super+Q #null; }",
            "binds { Super+Q #null { close; }; }",
            "binds { Super+Q #null p=1; }",
            "mouse-binds { Super+mouse:left #null { move-window; }; }",
            "output \"DP-1\" {}\noutput \"DP-1\" {}",
        ] {
            assert!(
                parse_config_file_from_path(&root_path, dup_kdl).is_err(),
                "expected error for `{dup_kdl}`"
            );
        }
    }

    #[test]
    fn include_resolves_relative_and_tilde_paths() {
        let base_file = Path::new("/home/alice/.config/tema/config.kdl");
        let home = Some(OsStr::new("/home/alice"));

        assert_eq!(
            resolve_include_path_with_home(base_file, "~", home).unwrap(),
            PathBuf::from("/home/alice")
        );
        assert_eq!(
            resolve_include_path_with_home(base_file, "~/extra.kdl", home).unwrap(),
            PathBuf::from("/home/alice/extra.kdl")
        );
        assert_eq!(
            resolve_include_path_with_home(base_file, "~/.config/tema/local.kdl", home).unwrap(),
            PathBuf::from("/home/alice/.config/tema/local.kdl")
        );
        assert!(resolve_include_path_with_home(base_file, "~/extra.kdl", None).is_err());
        assert!(
            resolve_include_path_with_home(base_file, "~/extra.kdl", Some(OsStr::new(""))).is_err()
        );

        assert_eq!(
            resolve_include_path_with_home(base_file, "/etc/tema/base.kdl", home).unwrap(),
            PathBuf::from("/etc/tema/base.kdl")
        );
        assert_eq!(
            resolve_include_path_with_home(base_file, "sub/extra.kdl", home).unwrap(),
            PathBuf::from("/home/alice/.config/tema/sub/extra.kdl")
        );
        assert_eq!(
            resolve_include_path_with_home(
                Path::new("/home/alice/.config/tema/sub/c.kdl"),
                "../shared.kdl",
                home,
            )
            .unwrap(),
            PathBuf::from("/home/alice/.config/tema/sub/../shared.kdl")
        );
    }

    #[test]
    fn parses_window_switcher_next_and_prev_bindings() {
        let kdl = r#"
            binds {
                "Alt+Tab" { window-switcher-next; }
                "Alt+Shift+Tab" { window-switcher-prev; }
            }
        "#;

        let parsed = parse_config_file(kdl).expect("window switcher bindings should parse");
        assert_eq!(parsed.bindings.len(), 2);

        for (key, expected_action) in
            [("Alt+Tab", "window-switcher-next"), ("Alt+Shift+Tab", "window-switcher-prev")]
        {
            let entry = parsed.bindings.get(key).expect(expected_action);
            assert_eq!(entry.action, expected_action);
            assert_eq!(entry.command, None);
            assert_eq!(entry.index, None);
            assert_eq!(entry.brightness, None);
        }

        assert!(parse_config_file("binds { \"Alt+Tab\" { window-switcher-next 1; } }").is_err());
        assert!(parse_config_file("binds { \"Alt+Shift+Tab\" { window-switcher-prev \"x\"; } }")
            .is_err());
    }

    #[test]
    fn permissive_parse_recovers_sections_children_idle_animations_and_self_include() {
        let dir = crate::test_support::Temp::new_dir().unwrap();
        let root_path = dir.to_path_buf().join("config.kdl");
        let input = r#"
            include "config.kdl"
            general {
                outer-gap 14
                bogus-child 1
                exec-once "waybar"
                exec-once "mako"
                outer-gap 99
            }
            output "DP-1" {
                scale 1.5
                bogus-out #true
                tearing #true
            }
            idle {
                before-sleep { bogus-action; }
                timeout 60 {
                    on-timeout { dim 0.5; }
                }
                timeout "not-a-number" {
                    on-timeout { undim; }
                }
                timeout 120 {
                    on-timeout { power-off-outputs; }
                }
            }
            animations {
                bezier "ease1" 0.1 0.2 0.3 0.4
                bezier "ease2" 0.5 0.6 0.7 0.8
                bezier "ease1" 0.9 0.9 0.9 0.9
                bogus-anim enabled=#true
                windows enabled=#true speed=2.0
            }
            input {
                device name="mouse1" { natural-scroll #true; }
                device name="mouse2" { left-handed #true; }
            }
        "#;
        std::fs::write(&root_path, input).unwrap();

        let (parsed, included, errors) =
            parse_config_file_with_base_permissive(&root_path, input).unwrap();

        assert!(included.contains(&root_path));
        assert!(errors
            .iter()
            .any(|e| e.contains("circular config include detected")));
        assert!(errors
            .iter()
            .any(|e| e.contains("unknown node `bogus-child` in `general`")));
        assert!(errors
            .iter()
            .any(|e| e.contains("duplicate `outer-gap` in `general`")));
        assert!(errors
            .iter()
            .any(|e| e.contains("unknown node `bogus-out` in `output.DP-1`")));
        assert!(errors
            .iter()
            .any(|e| e.contains("unknown action `bogus-action`")));
        assert!(errors
            .iter()
            .any(|e| e.contains("duplicate `ease1` in `animations.bezier`")));
        assert!(errors
            .iter()
            .any(|e| e.contains("unknown node `bogus-anim` in `animations`")));

        assert_eq!(parsed.general.outer_gap, 14);
        assert_eq!(parsed.general.exec_once, vec!["waybar".to_string(), "mako".to_string()]);
        assert_eq!(parsed.output.tearing.get("DP-1"), Some(&true));
        assert!(matches!(
            parsed.output.scales.get("DP-1"),
            Some(OutputScaleSettingFile::Number(n)) if (*n - 1.5).abs() < f64::EPSILON
        ));
        assert_eq!(parsed.idle.timeouts.len(), 2);
        assert_eq!(parsed.idle.timeouts[0].timeout, 60);
        assert_eq!(parsed.idle.timeouts[1].timeout, 120);
        assert_eq!(parsed.animations.bezier.len(), 2);
        assert!(parsed.animations.windows.is_some());
        assert_eq!(parsed.input.devices.len(), 2);
    }

    #[test]
    fn accepts_top_level_shell_block_and_ignores_its_children() {
        let kdl = r#"
            general {
                outer-gap 8
            }

            shell {
                theme preset="tokyo_night"
                bar position="top" height=40
                switcher style="dock"
            }

            binds {
                Super+Q { close; }
            }
        "#;

        let parsed = parse_config_file(kdl).expect("top-level shell block should be accepted");
        assert_eq!(parsed.general.outer_gap, 8);
        assert!(parsed.bindings.contains_key("Super+Q"));
    }

    #[test]
    fn rejects_duplicate_or_non_block_shell_section() {
        for bad_kdl in
            ["shell preset=\"clear_navy\"", "shell", "shell \"arg\" {}", "shell {}\nshell {}"]
        {
            assert!(parse_config_file(bad_kdl).is_err(), "expected error for `{bad_kdl}`");
        }
    }

    #[test]
    fn permissive_parse_handles_shell_block_includes_and_reports_invalid_shell() {
        let dir = crate::test_support::Temp::new_dir().unwrap();
        let inc_path = dir.to_path_buf().join("shell.kdl");
        let root_path = dir.to_path_buf().join("config.kdl");

        // 1. Valid `shell` in both included and root files produces 0 errors.
        std::fs::write(&inc_path, "shell {\n    theme preset=\"graphite_ice\"\n}\n").unwrap();
        let valid_root = r#"
            include "shell.kdl"
            general { outer-gap 10 }
            shell { bar position="top" height=40 }
        "#;
        std::fs::write(&root_path, valid_root).unwrap();
        let (parsed, included, errors) =
            parse_config_file_with_base_permissive(&root_path, valid_root).unwrap();
        assert!(included.contains(&inc_path));
        assert!(errors.is_empty(), "expected no errors, got: {errors:?}");
        assert_eq!(parsed.general.outer_gap, 10);

        // 2. Duplicate / non-block `shell` reports errors while recovering sibling sections.
        let invalid_root = r#"
            general { outer-gap 12 }
            shell preset="clear_navy"
            shell {}
        "#;
        let (parsed_bad, _, bad_errors) =
            parse_config_file_with_base_permissive(&root_path, invalid_root).unwrap();
        assert_eq!(parsed_bad.general.outer_gap, 12);
        assert!(bad_errors.iter().any(|e| e.contains("shell")), "got: {bad_errors:?}");
        assert!(bad_errors.iter().any(|e| e.contains("duplicate `shell`")), "got: {bad_errors:?}");
    }

    #[test]
    fn parses_toggle_maximize_action() {
        let parsed = parse_config_file("binds { Super+M { toggle-maximize; }; }")
            .expect("toggle-maximize binding should parse");
        let entry = parsed.bindings.get("Super+M").expect("Super+M binding");
        assert_eq!(entry.action, "toggle-maximize");
        assert_eq!(entry.command, None);
        assert_eq!(entry.index, None);
        assert_eq!(entry.brightness, None);

        assert!(parse_config_file("binds { Super+M { toggle-maximize \"extra\"; }; }").is_err());
    }

    #[test]
    fn parses_toggle_monocle_action() {
        let parsed = parse_config_file("binds { Super+M { toggle-monocle; }; }")
            .expect("toggle-monocle binding should parse");
        let entry = parsed.bindings.get("Super+M").expect("Super+M binding");
        assert_eq!(entry.action, "toggle-monocle");
        assert_eq!(entry.command, None);
        assert_eq!(entry.index, None);
        assert_eq!(entry.brightness, None);

        assert!(parse_config_file("binds { Super+M { toggle-monocle \"extra\"; }; }").is_err());
    }

    #[test]
    fn parses_window_rules_and_rejects_invalid_ones() {
        let valid_kdl = r#"
            window-rule {
                match app-id="tema-settings"
                mode "floating"
                center #true
                size 900 640
                workspace 2 follow=#true
            }
            window-rule {
                match app-id="org.example.*" title="*Preferences*"
                mode "tiled"
                workspace 3 follow=#false
            }
            window-rule {
                match app-id="monocle-app"
                mode "maximized"
            }
            window-rule {
                match app-id="game"
                mode "fullscreen"
            }
        "#;

        let parsed = parse_config_file(valid_kdl).expect("valid window-rule blocks should parse");
        assert_eq!(
            parsed.window_rules,
            vec![
                WindowRuleFile {
                    app_id: Some("tema-settings".to_string()),
                    title: None,
                    mode: Some(WindowRuleMode::Floating),
                    center: Some(true),
                    size: Some((900, 640)),
                    workspace: Some(WindowRuleWorkspace { index: 2, follow: true }),
                    workspace_layout: None,
                },
                WindowRuleFile {
                    app_id: Some("org.example.*".to_string()),
                    title: Some("*Preferences*".to_string()),
                    mode: Some(WindowRuleMode::Tiled),
                    center: None,
                    size: None,
                    workspace: Some(WindowRuleWorkspace { index: 3, follow: false }),
                    workspace_layout: None,
                },
                WindowRuleFile {
                    app_id: Some("monocle-app".to_string()),
                    title: None,
                    mode: Some(WindowRuleMode::Maximized),
                    center: None,
                    size: None,
                    workspace: None,
                    workspace_layout: None,
                },
                WindowRuleFile {
                    app_id: Some("game".to_string()),
                    title: None,
                    mode: Some(WindowRuleMode::Fullscreen),
                    center: None,
                    size: None,
                    workspace: None,
                    workspace_layout: None,
                },
            ]
        );

        let invalid_cases = [
            // missing `match`
            "window-rule { mode \"floating\"; }",
            // no actions
            "window-rule { match app-id=\"foo\"; }",
            // removed `floating` node
            "window-rule { match app-id=\"foo\"; floating #true; }",
            // unknown mode
            "window-rule { match app-id=\"foo\"; mode \"bogus\"; }",
            // size 0 100
            "window-rule { match app-id=\"foo\"; size 0 100; }",
            // workspace 0
            "window-rule { match app-id=\"foo\"; workspace 0; }",
            // unknown property on workspace
            "window-rule { match app-id=\"foo\"; workspace 2 bogus=#true; }",
            // non-bool follow on workspace
            "window-rule { match app-id=\"foo\"; workspace 2 follow=\"yes\"; }",
            // duplicate follow on workspace
            "window-rule { match app-id=\"foo\"; workspace 2 follow=#true follow=#false; }",
            // duplicate child
            "window-rule { match app-id=\"foo\"; mode \"floating\"; mode \"tiled\"; }",
            // unknown property in match
            "window-rule { match app-id=\"foo\" class=\"bar\"; mode \"floating\"; }",
            // empty app-id
            "window-rule { match app-id=\"\"; mode \"floating\"; }",
        ];

        for bad_kdl in invalid_cases {
            assert!(parse_config_file(bad_kdl).is_err(), "expected error for `{bad_kdl}`");
        }
    }

    #[test]
    fn parses_inline_window_rule_and_rejects_mixed_match() {
        let valid_kdl = r#"
            window-rule app-id="tema-settings" {
                mode "floating"
                center #true
                size 900 640
            }
            window-rule app-id="firefox" title="*Picture-in-Picture*" {
                mode "floating"
            }
            window-rule title="*Picture-in-Picture*" {
                mode "floating"
            }
            window-rule {
                match app-id="org.example.*"
                workspace 3
            }
        "#;

        let parsed = parse_config_file(valid_kdl).expect("inline window-rules should parse");
        assert_eq!(
            parsed.window_rules,
            vec![
                WindowRuleFile {
                    app_id: Some("tema-settings".to_string()),
                    title: None,
                    mode: Some(WindowRuleMode::Floating),
                    center: Some(true),
                    size: Some((900, 640)),
                    workspace: None,
                    workspace_layout: None,
                },
                WindowRuleFile {
                    app_id: Some("firefox".to_string()),
                    title: Some("*Picture-in-Picture*".to_string()),
                    mode: Some(WindowRuleMode::Floating),
                    center: None,
                    size: None,
                    workspace: None,
                    workspace_layout: None,
                },
                WindowRuleFile {
                    app_id: None,
                    title: Some("*Picture-in-Picture*".to_string()),
                    mode: Some(WindowRuleMode::Floating),
                    center: None,
                    size: None,
                    workspace: None,
                    workspace_layout: None,
                },
                WindowRuleFile {
                    app_id: Some("org.example.*".to_string()),
                    title: None,
                    mode: None,
                    center: None,
                    size: None,
                    workspace: Some(WindowRuleWorkspace { index: 3, follow: false }),
                    workspace_layout: None,
                },
            ]
        );

        let invalid_cases = [
            // mixing inline app-id and child match
            r#"window-rule app-id="tema-settings" { match title="*Foo*"; mode "floating"; }"#,
            // mixing inline title and child match
            r#"window-rule title="*Foo*" { match app-id="tema-settings"; mode "floating"; }"#,
            // unknown inline property
            r#"window-rule foo="bar" { mode "floating"; }"#,
            // empty inline app-id
            r#"window-rule app-id="" { mode "floating"; }"#,
            // empty inline title
            r#"window-rule title="" { mode "floating"; }"#,
            // duplicate inline property
            r#"window-rule app-id="a" app-id="b" { mode "floating"; }"#,
            // non-string inline property
            r#"window-rule app-id=123 { mode "floating"; }"#,
            // positional argument on window-rule
            r#"window-rule "tema-settings" { mode "floating"; }"#,
            // missing child block
            r#"window-rule app-id="foo""#,
        ];

        for bad_kdl in invalid_cases {
            assert!(parse_config_file(bad_kdl).is_err(), "expected error for `{bad_kdl}`");
        }

        let permissive_kdl = r#"
            window-rule app-id="tema-settings" {
                mode "floating"
            }
            window-rule app-id="bad" {
                match title="*Nope*"
                mode "floating"
            }
            window-rule title="*Picture-in-Picture*" {
                mode "floating"
            }
        "#;
        let (permissive_parsed, _, errors) =
            parse_config_file_with_base_permissive(Path::new("config.kdl"), permissive_kdl)
                .expect("permissive parse should recover");
        assert_eq!(
            permissive_parsed.window_rules,
            vec![
                WindowRuleFile {
                    app_id: Some("tema-settings".to_string()),
                    title: None,
                    mode: Some(WindowRuleMode::Floating),
                    center: None,
                    size: None,
                    workspace: None,
                    workspace_layout: None,
                },
                WindowRuleFile {
                    app_id: None,
                    title: Some("*Picture-in-Picture*".to_string()),
                    mode: Some(WindowRuleMode::Floating),
                    center: None,
                    size: None,
                    workspace: None,
                    workspace_layout: None,
                },
            ]
        );
        assert_eq!(errors.len(), 1, "expected 1 error, got: {errors:?}");
        assert!(
            errors[0].contains(
                "cannot mix inline `window-rule` match properties with a child `match` node"
            ),
            "got: {:?}",
            errors
        );
    }

    #[test]
    fn parses_window_rule_workspace_layout_and_rejects_invalid() {
        let valid_kdl = r#"
            window-rule app-id="emacs" {
                workspace-layout "monocle"
            }
            window-rule {
                match app-id="term"
                workspace 2 follow=#false
                workspace-layout "tiled"
            }
        "#;

        let parsed =
            parse_config_file(valid_kdl).expect("window-rule workspace-layout blocks should parse");
        assert_eq!(
            parsed.window_rules,
            vec![
                WindowRuleFile {
                    app_id: Some("emacs".to_string()),
                    title: None,
                    mode: None,
                    center: None,
                    size: None,
                    workspace: None,
                    workspace_layout: Some(WorkspaceRuleLayout::Monocle),
                },
                WindowRuleFile {
                    app_id: Some("term".to_string()),
                    title: None,
                    mode: None,
                    center: None,
                    size: None,
                    workspace: Some(WindowRuleWorkspace { index: 2, follow: false }),
                    workspace_layout: Some(WorkspaceRuleLayout::Tiled),
                },
            ]
        );

        let invalid_cases = [
            r#"window-rule app-id="emacs" { workspace-layout "bogus"; }"#,
            r#"window-rule app-id="emacs" { workspace-layout #true; }"#,
            r#"window-rule app-id="emacs" { workspace-layout "monocle"; workspace-layout "tiled"; }"#,
        ];
        for bad_kdl in invalid_cases {
            assert!(parse_config_file(bad_kdl).is_err(), "expected error for `{bad_kdl}`");
        }
    }

    #[test]
    fn parses_virtual_outputs_and_rejects_invalid_mode_and_name() {
        let kdl = r#"
            virtual-output "HEADLESS-1" {
                mode "1920x1080@60"
                scale 1.5
                position 1920 0
            }
            virtual-output "V1" {}
            virtual-output "V2" {
                mode "2560x1440"
                scale 2
                position x=-100 y=200
            }
        "#;

        let parsed = parse_config_file(kdl).expect("virtual outputs should parse");
        assert_eq!(parsed.virtual_outputs.len(), 3);
        assert_eq!(parsed.virtual_outputs[0].name, "HEADLESS-1");
        assert_eq!(parsed.virtual_outputs[0].mode.as_deref(), Some("1920x1080@60"));
        assert_eq!(parsed.virtual_outputs[0].scale, Some(1.5));
        assert_eq!(parsed.virtual_outputs[0].position, Some((1920, 0)));

        assert_eq!(parsed.virtual_outputs[1].name, "V1");
        assert_eq!(parsed.virtual_outputs[1].mode, None);
        assert_eq!(parsed.virtual_outputs[1].scale, None);
        assert_eq!(parsed.virtual_outputs[1].position, None);

        assert_eq!(parsed.virtual_outputs[2].name, "V2");
        assert_eq!(parsed.virtual_outputs[2].mode.as_deref(), Some("2560x1440"));
        assert_eq!(parsed.virtual_outputs[2].scale, Some(2.0));
        assert_eq!(parsed.virtual_outputs[2].position, Some((-100, 200)));

        let xkb = crate::xkb::Xkb::new();
        let compiled =
            crate::config::RuntimeConfig::compile(PathBuf::from("config.kdl"), parsed, &xkb)
                .expect("virtual outputs should compile");
        assert_eq!(
            compiled.virtual_outputs,
            vec![
                crate::config::VirtualOutputConfig {
                    name: "HEADLESS-1".to_string(),
                    width: 1920,
                    height: 1080,
                    refresh_millihz: 60_000,
                    scale: Some(1.5),
                    position: Some((1920, 0)),
                    mirror: None,
                },
                crate::config::VirtualOutputConfig {
                    name: "V1".to_string(),
                    width: 1920,
                    height: 1080,
                    refresh_millihz: 60_000,
                    scale: None,
                    position: None,
                    mirror: None,
                },
                crate::config::VirtualOutputConfig {
                    name: "V2".to_string(),
                    width: 2560,
                    height: 1440,
                    refresh_millihz: 60_000,
                    scale: Some(2.0),
                    position: Some((-100, 200)),
                    mirror: None,
                },
            ]
        );

        let invalid_cases = [
            r#"virtual-output "" {}"#,
            r#"virtual-output "   " {}"#,
            r#"virtual-output {}"#,
            r#"virtual-output "V1""#,
            r#"virtual-output "V1" {}
               virtual-output "V1" {}"#,
            r#"virtual-output "V1" { mode "not-a-mode"; }"#,
            r#"virtual-output "V1" { mode "0x1080@60"; }"#,
            r#"virtual-output "V1" { mode "1920x1080@0"; }"#,
            r#"virtual-output "V1" { mode "20000x1080"; }"#,
            r#"virtual-output "V1" { scale 0; }"#,
            r#"virtual-output "V1" { scale -1.0; }"#,
            r#"virtual-output "V1" { scale "auto"; }"#,
            r#"virtual-output "V1" { position 10; }"#,
            r#"virtual-output "V1" { unknown 1; }"#,
            r#"virtual-output "V1" { mode "1920x1080"; mode "1280x720"; }"#,
        ];
        for bad_kdl in invalid_cases {
            assert!(parse_config_file(bad_kdl).is_err(), "expected error for `{bad_kdl}`");
        }

        let permissive_kdl = r#"
            virtual-output "" {}
            virtual-output "HEADLESS-1" {
                mode "bad"
                position 100 200
            }
        "#;
        let (permissive_parsed, _, errors) =
            parse_config_file_with_base_permissive(Path::new("config.kdl"), permissive_kdl)
                .expect("permissive parse should recover");
        assert_eq!(errors.len(), 2, "got: {errors:?}");
        assert_eq!(permissive_parsed.virtual_outputs.len(), 1);
        assert_eq!(permissive_parsed.virtual_outputs[0].name, "HEADLESS-1");
        assert_eq!(permissive_parsed.virtual_outputs[0].mode, None);
        assert_eq!(permissive_parsed.virtual_outputs[0].position, Some((100, 200)));
    }

    #[test]
    fn parses_output_mirror_and_rejects_self_cycle_and_chain() {
        let valid_kdl = r#"
            output "HDMI-A-1" {
                mirror "eDP-1"
            }
            virtual-output "HEADLESS-1" {
                mode "1920x1080@60"
                mirror "eDP-1"
            }
        "#;
        let parsed = parse_config_file(valid_kdl).expect("valid mirror config should parse");
        assert_eq!(parsed.output.mirrors.get("HDMI-A-1").map(String::as_str), Some("eDP-1"));
        assert_eq!(parsed.virtual_outputs[0].mirror.as_deref(), Some("eDP-1"));

        let xkb = crate::xkb::Xkb::new();
        let compiled =
            crate::config::RuntimeConfig::compile(PathBuf::from("config.kdl"), parsed, &xkb)
                .expect("valid mirror config should compile");
        assert_eq!(compiled.output_mirror("HDMI-A-1"), Some("eDP-1"));
        assert_eq!(compiled.output_mirror("HEADLESS-1"), Some("eDP-1"));
        assert_eq!(compiled.output_mirror("eDP-1"), None);

        let invalid_cases = [
            // Empty source
            r#"output "HDMI-A-1" { mirror ""; }"#,
            r#"virtual-output "HEADLESS-1" { mirror "   "; }"#,
            // Self-mirror
            r#"output "DP-1" { mirror "DP-1"; }"#,
            r#"virtual-output "HEADLESS-1" { mirror "HEADLESS-1"; }"#,
            // Cycle: A -> B -> A
            r#"
                output "DP-1" { mirror "HDMI-A-1"; }
                output "HDMI-A-1" { mirror "DP-1"; }
            "#,
            // Chain: A -> B -> C
            r#"
                output "DP-1" { mirror "HDMI-A-1"; }
                output "HDMI-A-1" { mirror "eDP-1"; }
            "#,
            // Cross-kind chain: virtual-output -> output -> output
            r#"
                virtual-output "HEADLESS-1" { mirror "HDMI-A-1"; }
                output "HDMI-A-1" { mirror "eDP-1"; }
            "#,
            // Conflicting mirror on same name
            r#"
                output "HEADLESS-1" { mirror "DP-1"; }
                virtual-output "HEADLESS-1" { mirror "eDP-1"; }
            "#,
        ];
        for bad_kdl in invalid_cases {
            let parsed = parse_config_file(bad_kdl).expect("syntax should parse");
            assert!(
                crate::config::RuntimeConfig::compile(PathBuf::from("config.kdl"), parsed, &xkb)
                    .is_err(),
                "expected compile error for `{bad_kdl}`"
            );
        }
    }

    #[test]
    fn parses_shell_theme_preset_and_ignores_other_shell_nodes() {
        let tokyo = parse_config_file(
            r#"
            shell {
                switcher style=strip
                theme preset=tokyo_night
                launcher layout=palette
            }
            "#,
        )
        .expect("shell block with unquoted preset should parse");
        assert_eq!(tokyo.general.shell_theme_preset, ShellThemePreset::TokyoNight);

        let graphite = parse_config_file(
            r#"
            shell {
                theme preset="graphite-ice"
            }
            "#,
        )
        .expect("shell block with hyphenated preset should parse");
        assert_eq!(graphite.general.shell_theme_preset, ShellThemePreset::GraphiteIce);

        let clear = parse_config_file(
            r#"
            shell {
                theme {
                    preset "clear-navy"
                }
            }
            "#,
        )
        .expect("shell block with child preset node should parse");
        assert_eq!(clear.general.shell_theme_preset, ShellThemePreset::ClearNavy);

        let last_wins = parse_config_file(
            r#"
            shell {
                theme preset=tokyo_night
                theme preset="graphite-ice"
                theme font="Inter"
                theme preset="unknown_preset"
                unknown-child foo="bar" { nested 123; }
            }
            "#,
        )
        .expect("last valid theme preset should win and unknown nodes/presets are ignored");
        assert_eq!(last_wins.general.shell_theme_preset, ShellThemePreset::GraphiteIce);

        // Include overlay preservation: root `shell {}` without `theme` preserves included preset.
        let dir = crate::test_support::Temp::new_dir().unwrap();
        let inc_path = dir.to_path_buf().join("shell.kdl");
        let root_path = dir.to_path_buf().join("config.kdl");
        std::fs::write(&inc_path, "shell {\n    theme preset=\"graphite_ice\"\n}\n").unwrap();
        let root_kdl = r#"
            include "shell.kdl"
            shell {
                bar position="top" height=40
                theme preset="nonexistent"
            }
        "#;
        std::fs::write(&root_path, root_kdl).unwrap();

        let (strict_parsed, _) = parse_config_file_with_base(&root_path, root_kdl).unwrap();
        assert_eq!(strict_parsed.general.shell_theme_preset, ShellThemePreset::GraphiteIce);

        let (perm_parsed, _, perm_errors) =
            parse_config_file_with_base_permissive(&root_path, root_kdl).unwrap();
        assert!(perm_errors.is_empty(), "expected no errors, got: {perm_errors:?}");
        assert_eq!(perm_parsed.general.shell_theme_preset, ShellThemePreset::GraphiteIce);
    }

    #[test]
    fn shell_theme_with_text_rendering_parses_cleanly() {
        let parsed = parse_config_file(
            r#"
            shell {
                theme preset="tokyo_night" text-rendering="oled"
            }
            "#,
        )
        .expect("shell theme with text-rendering should parse cleanly");
        assert_eq!(parsed.general.shell_theme_preset, ShellThemePreset::TokyoNight);
    }

    #[test]
    fn include_parent_animation_override_clears_included_child_fields() {
        use crate::animation_config::{compile as compile_animations, AnimationStyle};

        let dir = crate::test_support::Temp::new_dir().unwrap();
        let root_dir = dir.to_path_buf();
        let base_path = root_dir.join("base.kdl");
        let root_path = root_dir.join("config.kdl");

        std::fs::write(
            &base_path,
            r#"
            animations {
                workspaces enabled=#true speed=1.94 bezier="almostLinear" style="slide"
                workspaces-in enabled=#true speed=1.21 bezier="almostLinear" style="slide"
                workspaces-out enabled=#true speed=1.94 bezier="almostLinear" style="slide"
            }
            "#,
        )
        .unwrap();

        // 1. Parent speed + style overrides included child speed + style.
        let styled_root = r#"
            include "base.kdl"
            animations {
                workspaces enabled=#true speed=2.4 bezier="easeInOutCubic" style="slidefade 20%"
            }
        "#;
        std::fs::write(&root_path, styled_root).unwrap();
        let (parsed, _) = parse_config_file_with_base(&root_path, styled_root).unwrap();
        let compiled = compile_animations(parsed.animations).unwrap();
        for anim in [compiled.workspace(), compiled.workspace_in(), compiled.workspace_out()] {
            assert!(anim.enabled());
            assert_eq!(anim.speed(), 2.4);
            assert_eq!(anim.style(), AnimationStyle::SlideFade { percent: 20 });
        }

        // 2. Parent enabled=#false disables included children in both strict and permissive modes.
        let disabled_root = r#"
            include "base.kdl"
            animations {
                workspaces enabled=#false
            }
        "#;
        std::fs::write(&root_path, disabled_root).unwrap();
        let (strict_parsed, _) = parse_config_file_with_base(&root_path, disabled_root).unwrap();
        let strict_compiled = compile_animations(strict_parsed.animations).unwrap();
        for anim in [
            strict_compiled.workspace(),
            strict_compiled.workspace_in(),
            strict_compiled.workspace_out(),
        ] {
            assert!(!anim.enabled());
        }

        let (perm_parsed, _, perm_errors) =
            parse_config_file_with_base_permissive(&root_path, disabled_root).unwrap();
        assert!(perm_errors.is_empty(), "expected no errors, got: {perm_errors:?}");
        let perm_compiled = compile_animations(perm_parsed.animations).unwrap();
        for anim in
            [perm_compiled.workspace(), perm_compiled.workspace_in(), perm_compiled.workspace_out()]
        {
            assert!(!anim.enabled());
        }

        // 3. Parent override + explicit child override in the same overlaying block preserves child.
        let child_override_root = r#"
            include "base.kdl"
            animations {
                workspaces enabled=#false
                workspaces-in enabled=#true
            }
        "#;
        std::fs::write(&root_path, child_override_root).unwrap();
        let (parsed, _) = parse_config_file_with_base(&root_path, child_override_root).unwrap();
        let compiled = compile_animations(parsed.animations).unwrap();
        assert!(!compiled.workspace().enabled());
        assert!(compiled.workspace_in().enabled());
        assert!(!compiled.workspace_out().enabled());
    }
}
