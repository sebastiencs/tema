use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use kdl::{KdlDocument, KdlIdentifier, KdlNode, KdlValue};

use super::{
    ast::{
        ensure_block_node, ensure_last_node_terminated, ensure_nested_block, ensure_output_block,
        find_or_append_top_node, parse_doc_v2, set_entry_value_preserving_format,
        upsert_child_scalar, upsert_property, write_atomic_preserving_symlink,
    },
    SettingsEditError,
};

pub const MAX_INCLUDE_DEPTH: usize = 16;
pub const MAX_OUTPUT_COORD: i32 = 1 << 24;
pub const MIN_NIGHT_TEMPERATURE_KELVIN: u32 = 1_000;
pub const MAX_NIGHT_TEMPERATURE_KELVIN: u32 = 10_000;
pub const DEFAULT_NIGHT_TEMPERATURE_KELVIN: u32 = 3_500;
pub const MIN_NIGHT_BRIGHTNESS: f32 = 0.1;
pub const MAX_NIGHT_BRIGHTNESS: f32 = 1.0;
pub const MIN_KEYBOARD_REPEAT_RATE: i32 = 1;
pub const MAX_KEYBOARD_REPEAT_RATE: i32 = 200;
pub const DEFAULT_KEYBOARD_REPEAT_RATE: i32 = 25;
pub const MIN_KEYBOARD_REPEAT_DELAY: i32 = 50;
pub const MAX_KEYBOARD_REPEAT_DELAY: i32 = 5_000;
pub const DEFAULT_KEYBOARD_REPEAT_DELAY: i32 = 250;

const IDLE_LOCK_CMD: &str = "loginctl lock-session";
const IDLE_SUSPEND_CMD: &str = "systemctl suspend";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ManagedIdleKind {
    ScreenBlank,
    Lock,
    Suspend,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum VrrMode {
    Off,
    #[default]
    On,
    Auto,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AccelProfile {
    #[default]
    Adaptive,
    Flat,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ScrollMethod {
    NoScroll,
    #[default]
    TwoFinger,
    Edge,
    OnButtonDown,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OutputScaleSetting {
    Auto,
    Factor(f64),
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct KeyBindingEntry {
    pub combo: String,
    pub action: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompositorSettings {
    pub outer_gap: u32,
    pub inner_gap: u32,
    pub vrr: VrrMode,
    pub night_light_enabled: bool,
    pub night_light_temperature: u32,
    pub night_light_brightness: f32,
    pub touchpad_tap: bool,
    pub touchpad_natural_scroll: bool,
    pub touchpad_dwt: bool,
    pub touchpad_left_handed: bool,
    pub touchpad_scroll_method: ScrollMethod,
    pub touchpad_accel_profile: AccelProfile,
    pub touchpad_accel_speed: f32,
    pub mouse_natural_scroll: bool,
    pub mouse_left_handed: bool,
    pub mouse_accel_profile: AccelProfile,
    pub mouse_accel_speed: f32,
    pub keyboard_layout: String,
    pub keyboard_variant: String,
    pub keyboard_options: String,
    pub keyboard_repeat_rate: i32,
    pub keyboard_repeat_delay: i32,
    pub output_scales: BTreeMap<String, OutputScaleSetting>,
    pub output_modes: BTreeMap<String, String>,
    pub output_positions: BTreeMap<String, (i32, i32)>,
    pub output_enabled: BTreeMap<String, bool>,
    pub idle_screen_blank_secs: Option<u64>,
    pub idle_lock_secs: Option<u64>,
    pub idle_suspend_secs: Option<u64>,
    pub bindings: Vec<KeyBindingEntry>,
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
            touchpad_tap: true,
            touchpad_natural_scroll: false,
            touchpad_dwt: true,
            touchpad_left_handed: false,
            touchpad_scroll_method: ScrollMethod::TwoFinger,
            touchpad_accel_profile: AccelProfile::Adaptive,
            touchpad_accel_speed: 0.0,
            mouse_natural_scroll: false,
            mouse_left_handed: false,
            mouse_accel_profile: AccelProfile::Adaptive,
            mouse_accel_speed: 0.0,
            keyboard_layout: "us".to_string(),
            keyboard_variant: String::new(),
            keyboard_options: String::new(),
            keyboard_repeat_rate: DEFAULT_KEYBOARD_REPEAT_RATE,
            keyboard_repeat_delay: DEFAULT_KEYBOARD_REPEAT_DELAY,
            output_scales: BTreeMap::new(),
            output_modes: BTreeMap::new(),
            output_positions: BTreeMap::new(),
            output_enabled: BTreeMap::new(),
            idle_screen_blank_secs: None,
            idle_lock_secs: None,
            idle_suspend_secs: None,
            bindings: Vec::new(),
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
    pub touchpad_tap: Option<bool>,
    pub touchpad_natural_scroll: Option<bool>,
    pub touchpad_dwt: Option<bool>,
    pub touchpad_left_handed: Option<bool>,
    pub touchpad_scroll_method: Option<ScrollMethod>,
    pub touchpad_accel_profile: Option<AccelProfile>,
    pub touchpad_accel_speed: Option<f32>,
    pub mouse_natural_scroll: Option<bool>,
    pub mouse_left_handed: Option<bool>,
    pub mouse_accel_profile: Option<AccelProfile>,
    pub mouse_accel_speed: Option<f32>,
    pub keyboard_layout: Option<String>,
    pub keyboard_variant: Option<String>,
    pub keyboard_options: Option<String>,
    pub keyboard_repeat_rate: Option<i32>,
    pub keyboard_repeat_delay: Option<i32>,
    /// Key = connector name (e.g. `"eDP-1"`), Value = `"auto"` or numeric scale.
    pub output_scales: BTreeMap<String, OutputScaleSetting>,
    /// Key = connector name (e.g. `"eDP-1"`), Value = mode string (e.g. `"1920x1080@60"`).
    pub output_modes: BTreeMap<String, String>,
    /// Key = connector name (e.g. `"eDP-1"`), Value = `(x, y)` logical coordinates.
    pub output_positions: BTreeMap<String, (i32, i32)>,
    /// Key = connector name (e.g. `"eDP-1"`), Value = enabled flag.
    pub output_enabled: BTreeMap<String, bool>,
    pub idle_screen_blank_secs: Option<Option<u64>>,
    pub idle_lock_secs: Option<Option<u64>>,
    pub idle_suspend_secs: Option<Option<u64>>,
    pub rebind: Option<(String, String)>,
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

fn accel_profile_str(profile: AccelProfile) -> &'static str {
    match profile {
        AccelProfile::Adaptive => "adaptive",
        AccelProfile::Flat => "flat",
    }
}

fn parse_accel_profile(s: &str, field: &str) -> Result<AccelProfile, SettingsEditError> {
    match s.trim().to_ascii_lowercase().as_str() {
        "adaptive" => Ok(AccelProfile::Adaptive),
        "flat" => Ok(AccelProfile::Flat),
        _ => Err(SettingsEditError::InvalidValue {
            field: field.into(),
            message: format!("expected \"adaptive\" or \"flat\", got `{s}`"),
        }),
    }
}

fn scroll_method_str(method: ScrollMethod) -> &'static str {
    match method {
        ScrollMethod::NoScroll => "no-scroll",
        ScrollMethod::TwoFinger => "two-finger",
        ScrollMethod::Edge => "edge",
        ScrollMethod::OnButtonDown => "on-button-down",
    }
}

fn parse_scroll_method(s: &str, field: &str) -> Result<ScrollMethod, SettingsEditError> {
    match s.trim().to_ascii_lowercase().as_str() {
        "no-scroll" => Ok(ScrollMethod::NoScroll),
        "two-finger" => Ok(ScrollMethod::TwoFinger),
        "edge" => Ok(ScrollMethod::Edge),
        "on-button-down" => Ok(ScrollMethod::OnButtonDown),
        _ => Err(SettingsEditError::InvalidValue {
            field: field.into(),
            message: format!(
                "expected \"no-scroll\", \"two-finger\", \"edge\", or \"on-button-down\", got `{s}`"
            ),
        }),
    }
}

fn parse_accel_speed(node: &KdlNode, field: &str) -> Result<f32, SettingsEditError> {
    let val = single_value(node, field)?;
    let num_f64 = match val {
        KdlValue::Float(f) => *f,
        KdlValue::Integer(i) => *i as f64,
        _ => {
            return Err(SettingsEditError::InvalidValue {
                field: field.into(),
                message: "expected number".into(),
            });
        }
    };
    let cast = num_f64 as f32;
    if !cast.is_finite() || !(-1.0_f32..=1.0_f32).contains(&cast) {
        return Err(SettingsEditError::InvalidValue {
            field: field.into(),
            message: format!("expected finite number in -1.0..=1.0, got {num_f64}"),
        });
    }
    Ok(cast)
}

fn validate_keyboard_str(
    raw: &str,
    field: &str,
    allow_empty: bool,
) -> Result<String, SettingsEditError> {
    let trimmed = raw.trim();
    if trimmed.contains('\0') {
        return Err(SettingsEditError::InvalidValue {
            field: field.into(),
            message: "must not contain NUL bytes".into(),
        });
    }
    if !allow_empty && trimmed.is_empty() {
        return Err(SettingsEditError::InvalidValue {
            field: field.into(),
            message: "must not be empty".into(),
        });
    }
    Ok(trimmed.to_string())
}

fn validate_i32_range(num: i32, field: &str, min: i32, max: i32) -> Result<i32, SettingsEditError> {
    if !(min..=max).contains(&num) {
        return Err(SettingsEditError::InvalidValue {
            field: field.into(),
            message: format!("expected integer in {min}..={max}, got {num}"),
        });
    }
    Ok(num)
}

fn parse_bounded_i32(
    node: &KdlNode,
    field: &str,
    min: i32,
    max: i32,
) -> Result<i32, SettingsEditError> {
    let val = single_value(node, field)?;
    let int = val
        .as_integer()
        .ok_or_else(|| SettingsEditError::InvalidValue {
            field: field.into(),
            message: "expected integer".into(),
        })?;
    let num = i32::try_from(int).map_err(|_| SettingsEditError::InvalidValue {
        field: field.into(),
        message: format!("integer {int} out of range for i32"),
    })?;
    validate_i32_range(num, field, min, max)
}

struct PointerSettingsTarget<'a> {
    natural_scroll: &'a mut bool,
    left_handed: &'a mut bool,
    accel_profile: &'a mut AccelProfile,
    accel_speed: &'a mut f32,
}

fn apply_common_pointer_node(
    node: &KdlNode,
    parent_ctx: &str,
    target: PointerSettingsTarget<'_>,
) -> Result<(), SettingsEditError> {
    match node.name().value() {
        "natural-scroll" => {
            *target.natural_scroll = single_bool(node, &format!("{parent_ctx}.natural-scroll"))?;
        }
        "left-handed" => {
            *target.left_handed = single_bool(node, &format!("{parent_ctx}.left-handed"))?;
        }
        "accel-profile" => {
            let field = format!("{parent_ctx}.accel-profile");
            let s = single_string(node, &field)?;
            *target.accel_profile = parse_accel_profile(&s, &field)?;
        }
        "accel-speed" => {
            *target.accel_speed = parse_accel_speed(node, &format!("{parent_ctx}.accel-speed"))?;
        }
        _ => {}
    }
    Ok(())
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

fn parse_output_coord(value: &KdlValue, axis: &str, field: &str) -> Result<i32, SettingsEditError> {
    let int = value
        .as_integer()
        .ok_or_else(|| SettingsEditError::InvalidValue {
            field: field.into(),
            message: format!("expected integer {axis}"),
        })?;
    let coord = i32::try_from(int).map_err(|_| SettingsEditError::InvalidValue {
        field: field.into(),
        message: format!("integer {int} out of range for i32"),
    })?;
    if !(-MAX_OUTPUT_COORD..=MAX_OUTPUT_COORD).contains(&coord) {
        return Err(SettingsEditError::InvalidValue {
            field: field.into(),
            message: format!(
                "{axis} coordinate {coord} out of range (-{MAX_OUTPUT_COORD}..={MAX_OUTPUT_COORD})"
            ),
        });
    }
    Ok(coord)
}

fn parse_output_position(node: &KdlNode, field: &str) -> Result<(i32, i32), SettingsEditError> {
    reject_children(node, field)?;
    let pos = positional_values(node);
    let named: Vec<_> = node
        .entries()
        .iter()
        .filter_map(|e| e.name().map(|id| (id.value(), e.value())))
        .collect();

    if !pos.is_empty() && !named.is_empty() {
        return Err(SettingsEditError::InvalidValue {
            field: field.into(),
            message: "cannot mix positional arguments and named properties".into(),
        });
    }

    if !named.is_empty() {
        let mut x = None;
        let mut y = None;
        let mut seen_props = BTreeSet::new();
        for (key, value) in named {
            if !seen_props.insert(key) {
                return Err(SettingsEditError::InvalidValue {
                    field: field.into(),
                    message: format!("duplicate property `{key}`"),
                });
            }
            match key {
                "x" => x = Some(parse_output_coord(value, "x", field)?),
                "y" => y = Some(parse_output_coord(value, "y", field)?),
                other => {
                    return Err(SettingsEditError::InvalidValue {
                        field: field.into(),
                        message: format!("unknown property `{other}`"),
                    });
                }
            }
        }
        let x = x.ok_or_else(|| SettingsEditError::InvalidValue {
            field: field.into(),
            message: "missing `x` property".into(),
        })?;
        let y = y.ok_or_else(|| SettingsEditError::InvalidValue {
            field: field.into(),
            message: "missing `y` property".into(),
        })?;
        Ok((x, y))
    } else {
        if pos.len() != 2 {
            return Err(SettingsEditError::InvalidValue {
                field: field.into(),
                message: format!(
                    "expected `x=<int> y=<int>` or 2 positional arguments (<x> <y>), got {}",
                    pos.len()
                ),
            });
        }
        let x = parse_output_coord(pos[0], "x", field)?;
        let y = parse_output_coord(pos[1], "y", field)?;
        Ok((x, y))
    }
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

fn classify_idle_timeout_node(node: &KdlNode) -> Option<(ManagedIdleKind, u64)> {
    if node.name().value() != "timeout" {
        return None;
    }
    let args = positional_values(node);
    if args.len() != 1 {
        return None;
    }
    let int = args[0].as_integer()?;
    let secs = u64::try_from(int).ok()?;
    if secs == 0 {
        return None;
    }

    let children = node.children()?;
    let mut on_timeout_nodes = children
        .nodes()
        .iter()
        .filter(|c| c.name().value() == "on-timeout");
    let on_timeout = on_timeout_nodes.next()?;
    if on_timeout_nodes.next().is_some() || !on_timeout.entries().is_empty() {
        return None;
    }
    let action_nodes = on_timeout.children()?.nodes();
    if action_nodes.len() != 1 {
        return None;
    }
    let action = &action_nodes[0];
    if action.children().is_some() || action.entries().iter().any(|e| e.name().is_some()) {
        return None;
    }

    let action_args = positional_values(action);
    match action.name().value() {
        "power-off-outputs" if action_args.is_empty() => Some((ManagedIdleKind::ScreenBlank, secs)),
        "spawn" if action_args.len() == 1 => match action_args[0].as_string() {
            Some(IDLE_LOCK_CMD) => Some((ManagedIdleKind::Lock, secs)),
            Some(IDLE_SUSPEND_CMD) => Some((ManagedIdleKind::Suspend, secs)),
            _ => None,
        },
        _ => None,
    }
}

fn remove_managed_idle_timeouts(doc: &mut KdlDocument, kind: ManagedIdleKind) {
    for node in doc.nodes_mut() {
        if node.name().value() == "idle" {
            if let Some(children) = node.children_mut() {
                children.nodes_mut().retain(
                    |child| !matches!(classify_idle_timeout_node(child), Some((k, _)) if k == kind),
                );
            }
        }
    }
}

fn build_managed_idle_timeout_node(
    kind: ManagedIdleKind,
    secs: u64,
) -> Result<KdlNode, SettingsEditError> {
    let snippet = match kind {
        ManagedIdleKind::ScreenBlank => format!(
            "    timeout {secs} {{\n        on-timeout {{ power-off-outputs; }}\n        on-resume {{ power-on-outputs; }}\n    }}\n"
        ),
        ManagedIdleKind::Lock => format!(
            "    timeout {secs} {{\n        on-timeout {{ spawn \"{IDLE_LOCK_CMD}\"; }}\n    }}\n"
        ),
        ManagedIdleKind::Suspend => format!(
            "    timeout {secs} {{\n        on-timeout {{ spawn \"{IDLE_SUSPEND_CMD}\"; }}\n    }}\n"
        ),
    };
    let mut parsed = parse_doc_v2(&snippet)?;
    Ok(parsed.nodes_mut().remove(0))
}

fn upsert_managed_idle_timeout(
    idle_children: &mut KdlDocument,
    kind: ManagedIdleKind,
    secs: u64,
) -> Result<(), SettingsEditError> {
    if let Some(keep_idx) = idle_children
        .nodes()
        .iter()
        .rposition(|n| matches!(classify_idle_timeout_node(n), Some((k, _)) if k == kind))
    {
        if let Some(entry) = idle_children.nodes_mut()[keep_idx]
            .entries_mut()
            .iter_mut()
            .find(|e| e.name().is_none())
        {
            set_entry_value_preserving_format(entry, KdlValue::Integer(i128::from(secs)));
        }
        let mut idx = 0;
        idle_children.nodes_mut().retain(|n| {
            let keep = idx == keep_idx
                || !matches!(classify_idle_timeout_node(n), Some((k, _)) if k == kind);
            idx += 1;
            keep
        });
        return Ok(());
    }

    ensure_last_node_terminated(idle_children);
    let node = build_managed_idle_timeout_node(kind, secs)?;
    idle_children.nodes_mut().push(node);
    Ok(())
}

fn is_null_unbind(node: &KdlNode) -> bool {
    node.children().is_none()
        && node.entries().iter().all(|e| e.name().is_none())
        && matches!(positional_values(node).as_slice(), [KdlValue::Null])
}

fn summarize_binding_action(node: &KdlNode) -> String {
    let Some(action) = node.children().and_then(|c| c.nodes().first()) else {
        return "(empty)".to_string();
    };
    let mut parts = vec![action.name().value().to_string()];
    for val in positional_values(action) {
        match val {
            KdlValue::String(s) => parts.push(format!("\"{s}\"")),
            KdlValue::Integer(i) => parts.push(i.to_string()),
            KdlValue::Float(f) => parts.push(f.to_string()),
            KdlValue::Bool(b) => parts.push(b.to_string()),
            other => parts.push(other.to_string()),
        }
    }
    parts.join(" ")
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
                    match child.name().value() {
                        "touchpad" => {
                            let tp_children = require_block(child, "input.touchpad")?;
                            for tp_node in tp_children.nodes() {
                                match tp_node.name().value() {
                                    "tap" => {
                                        settings.touchpad_tap =
                                            single_bool(tp_node, "input.touchpad.tap")?;
                                    }
                                    "dwt" => {
                                        settings.touchpad_dwt =
                                            single_bool(tp_node, "input.touchpad.dwt")?;
                                    }
                                    "scroll-method" => {
                                        let s =
                                            single_string(tp_node, "input.touchpad.scroll-method")?;
                                        settings.touchpad_scroll_method = parse_scroll_method(
                                            &s,
                                            "input.touchpad.scroll-method",
                                        )?;
                                    }
                                    _ => {
                                        apply_common_pointer_node(
                                            tp_node,
                                            "input.touchpad",
                                            PointerSettingsTarget {
                                                natural_scroll: &mut settings
                                                    .touchpad_natural_scroll,
                                                left_handed: &mut settings.touchpad_left_handed,
                                                accel_profile: &mut settings.touchpad_accel_profile,
                                                accel_speed: &mut settings.touchpad_accel_speed,
                                            },
                                        )?;
                                    }
                                }
                            }
                        }
                        "mouse" => {
                            let mouse_children = require_block(child, "input.mouse")?;
                            for mouse_node in mouse_children.nodes() {
                                apply_common_pointer_node(
                                    mouse_node,
                                    "input.mouse",
                                    PointerSettingsTarget {
                                        natural_scroll: &mut settings.mouse_natural_scroll,
                                        left_handed: &mut settings.mouse_left_handed,
                                        accel_profile: &mut settings.mouse_accel_profile,
                                        accel_speed: &mut settings.mouse_accel_speed,
                                    },
                                )?;
                            }
                        }
                        "keyboard" => {
                            let kb_children = require_block(child, "input.keyboard")?;
                            for kb_node in kb_children.nodes() {
                                match kb_node.name().value() {
                                    "layout" => {
                                        let s = single_string(kb_node, "input.keyboard.layout")?;
                                        settings.keyboard_layout = validate_keyboard_str(
                                            &s,
                                            "input.keyboard.layout",
                                            false,
                                        )?;
                                    }
                                    "variant" => {
                                        let s = single_string(kb_node, "input.keyboard.variant")?;
                                        settings.keyboard_variant = validate_keyboard_str(
                                            &s,
                                            "input.keyboard.variant",
                                            true,
                                        )?;
                                    }
                                    "options" => {
                                        let s = single_string(kb_node, "input.keyboard.options")?;
                                        settings.keyboard_options = validate_keyboard_str(
                                            &s,
                                            "input.keyboard.options",
                                            true,
                                        )?;
                                    }
                                    "repeat-rate" => {
                                        settings.keyboard_repeat_rate = parse_bounded_i32(
                                            kb_node,
                                            "input.keyboard.repeat-rate",
                                            MIN_KEYBOARD_REPEAT_RATE,
                                            MAX_KEYBOARD_REPEAT_RATE,
                                        )?;
                                    }
                                    "repeat-delay" => {
                                        settings.keyboard_repeat_delay = parse_bounded_i32(
                                            kb_node,
                                            "input.keyboard.repeat-delay",
                                            MIN_KEYBOARD_REPEAT_DELAY,
                                            MAX_KEYBOARD_REPEAT_DELAY,
                                        )?;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        _ => {}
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
                    match child.name().value() {
                        "scale" => {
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
                        "mode" => {
                            let mode_field = format!("{ctx}.mode");
                            let raw = single_string(child, &mode_field)?;
                            let trimmed = raw.trim();
                            if trimmed.is_empty() {
                                return Err(SettingsEditError::InvalidValue {
                                    field: mode_field,
                                    message: "output mode must not be empty".into(),
                                });
                            }
                            settings
                                .output_modes
                                .insert(connector.clone(), trimmed.to_string());
                        }
                        "position" => {
                            let pos_field = format!("{ctx}.position");
                            let pos = parse_output_position(child, &pos_field)?;
                            settings.output_positions.insert(connector.clone(), pos);
                        }
                        "enabled" => {
                            let enabled_field = format!("{ctx}.enabled");
                            let enabled = single_bool(child, &enabled_field)?;
                            settings.output_enabled.insert(connector.clone(), enabled);
                        }
                        _ => {}
                    }
                }
            }
            "idle" => {
                let children = require_block(node, "idle")?;
                if children
                    .nodes()
                    .iter()
                    .any(|c| c.name().value() == "timeout")
                {
                    settings.idle_screen_blank_secs = None;
                    settings.idle_lock_secs = None;
                    settings.idle_suspend_secs = None;
                    for child in children.nodes() {
                        if let Some((kind, secs)) = classify_idle_timeout_node(child) {
                            match kind {
                                ManagedIdleKind::ScreenBlank => {
                                    settings.idle_screen_blank_secs = Some(secs);
                                }
                                ManagedIdleKind::Lock => settings.idle_lock_secs = Some(secs),
                                ManagedIdleKind::Suspend => {
                                    settings.idle_suspend_secs = Some(secs);
                                }
                            }
                        }
                    }
                }
            }
            "binds" => {
                let children = require_block(node, "binds")?;
                for child in children.nodes() {
                    let combo = child.name().value().to_string();
                    if is_null_unbind(child) {
                        settings.bindings.retain(|b| b.combo != combo);
                    } else {
                        let action = summarize_binding_action(child);
                        if let Some(existing) =
                            settings.bindings.iter_mut().find(|b| b.combo == combo)
                        {
                            existing.action = action;
                        } else {
                            settings.bindings.push(KeyBindingEntry { combo, action });
                        }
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

fn round_night_brightness_per_mille(v: f32) -> f64 {
    (f64::from(v) * 1000.0).round() / 1000.0
}

fn round_accel_speed_hundredths(v: f32) -> f64 {
    let rounded = (f64::from(v) * 100.0).round() / 100.0;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

fn check_readback<T: PartialEq + std::fmt::Display>(
    field: &str,
    expected: T,
    actual: T,
) -> Result<(), SettingsEditError> {
    if actual != expected {
        return Err(SettingsEditError::InvalidValue {
            field: field.into(),
            message: format!("readback mismatch: expected {expected}, got {actual}"),
        });
    }
    Ok(())
}

fn check_readback_debug<T: PartialEq + std::fmt::Debug>(
    field: &str,
    expected: T,
    actual: T,
) -> Result<(), SettingsEditError> {
    if actual != expected {
        return Err(SettingsEditError::InvalidValue {
            field: field.into(),
            message: format!("readback mismatch: expected {expected:?}, got {actual:?}"),
        });
    }
    Ok(())
}

fn validate_output_connector(connector: &str) -> Result<(), SettingsEditError> {
    if connector.trim().is_empty() {
        return Err(SettingsEditError::InvalidValue {
            field: "output".into(),
            message: "output connector name must not be empty".into(),
        });
    }
    Ok(())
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
    for (field, speed) in [
        ("input.touchpad.accel-speed", patch.touchpad_accel_speed),
        ("input.mouse.accel-speed", patch.mouse_accel_speed),
    ] {
        if let Some(speed) = speed {
            if !speed.is_finite() || !(-1.0_f32..=1.0_f32).contains(&speed) {
                return Err(SettingsEditError::InvalidValue {
                    field: field.into(),
                    message: format!("expected finite number in -1.0..=1.0, got {speed}"),
                });
            }
        }
    }
    if let Some(layout) = &patch.keyboard_layout {
        validate_keyboard_str(layout, "input.keyboard.layout", false)?;
    }
    if let Some(variant) = &patch.keyboard_variant {
        validate_keyboard_str(variant, "input.keyboard.variant", true)?;
    }
    if let Some(options) = &patch.keyboard_options {
        validate_keyboard_str(options, "input.keyboard.options", true)?;
    }
    if let Some(rate) = patch.keyboard_repeat_rate {
        validate_i32_range(
            rate,
            "input.keyboard.repeat-rate",
            MIN_KEYBOARD_REPEAT_RATE,
            MAX_KEYBOARD_REPEAT_RATE,
        )?;
    }
    if let Some(delay) = patch.keyboard_repeat_delay {
        validate_i32_range(
            delay,
            "input.keyboard.repeat-delay",
            MIN_KEYBOARD_REPEAT_DELAY,
            MAX_KEYBOARD_REPEAT_DELAY,
        )?;
    }
    for (connector, scale) in &patch.output_scales {
        validate_output_connector(connector)?;
        if let OutputScaleSetting::Factor(f) = scale {
            if !f.is_finite() || !(0.25..=4.0).contains(f) {
                return Err(SettingsEditError::InvalidValue {
                    field: format!("output.{connector}.scale"),
                    message: format!("expected finite scale in 0.25..=4.0, got {f}"),
                });
            }
        }
    }
    for (connector, mode) in &patch.output_modes {
        validate_output_connector(connector)?;
        if mode.trim().is_empty() {
            return Err(SettingsEditError::InvalidValue {
                field: format!("output.{connector}.mode"),
                message: "output mode must not be empty".into(),
            });
        }
    }
    for (connector, &(x, y)) in &patch.output_positions {
        validate_output_connector(connector)?;
        for (axis, coord) in [("x", x), ("y", y)] {
            if !(-MAX_OUTPUT_COORD..=MAX_OUTPUT_COORD).contains(&coord) {
                return Err(SettingsEditError::InvalidValue {
                    field: format!("output.{connector}.position"),
                    message: format!(
                        "{axis} coordinate {coord} out of range (-{MAX_OUTPUT_COORD}..={MAX_OUTPUT_COORD})"
                    ),
                });
            }
        }
    }
    for connector in patch.output_enabled.keys() {
        validate_output_connector(connector)?;
    }
    for (field, timeout) in [
        ("idle.screen-blank", patch.idle_screen_blank_secs),
        ("idle.lock", patch.idle_lock_secs),
        ("idle.suspend", patch.idle_suspend_secs),
    ] {
        if let Some(Some(0)) = timeout {
            return Err(SettingsEditError::InvalidValue {
                field: field.into(),
                message: "idle timeout must be at least 1 second".into(),
            });
        }
    }
    if let Some((old, new)) = &patch.rebind {
        for (label, raw) in [("source shortcut", old), ("target shortcut", new)] {
            let trimmed = raw.trim();
            if trimmed.contains('\0') {
                return Err(SettingsEditError::InvalidValue {
                    field: "binds".into(),
                    message: format!("{label} must not contain NUL bytes"),
                });
            }
            if trimmed.is_empty() {
                return Err(SettingsEditError::InvalidValue {
                    field: "binds".into(),
                    message: format!("{label} must not be empty"),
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

    let has_keyboard_patch = patch.keyboard_layout.is_some()
        || patch.keyboard_variant.is_some()
        || patch.keyboard_options.is_some()
        || patch.keyboard_repeat_rate.is_some()
        || patch.keyboard_repeat_delay.is_some();
    let has_touchpad_patch = patch.touchpad_tap.is_some()
        || patch.touchpad_natural_scroll.is_some()
        || patch.touchpad_dwt.is_some()
        || patch.touchpad_left_handed.is_some()
        || patch.touchpad_scroll_method.is_some()
        || patch.touchpad_accel_profile.is_some()
        || patch.touchpad_accel_speed.is_some();
    let has_mouse_patch = patch.mouse_natural_scroll.is_some()
        || patch.mouse_left_handed.is_some()
        || patch.mouse_accel_profile.is_some()
        || patch.mouse_accel_speed.is_some();

    if has_keyboard_patch || has_touchpad_patch || has_mouse_patch {
        let input = ensure_block_node(&mut doc, "input");
        if has_keyboard_patch {
            let keyboard = ensure_nested_block(input, "keyboard", "    ");
            if let Some(layout) = &patch.keyboard_layout {
                upsert_child_scalar(
                    keyboard,
                    "layout",
                    KdlValue::String(layout.trim().to_string()),
                    "        ",
                );
            }
            if let Some(variant) = &patch.keyboard_variant {
                upsert_child_scalar(
                    keyboard,
                    "variant",
                    KdlValue::String(variant.trim().to_string()),
                    "        ",
                );
            }
            if let Some(options) = &patch.keyboard_options {
                upsert_child_scalar(
                    keyboard,
                    "options",
                    KdlValue::String(options.trim().to_string()),
                    "        ",
                );
            }
            if let Some(rate) = patch.keyboard_repeat_rate {
                upsert_child_scalar(
                    keyboard,
                    "repeat-rate",
                    KdlValue::Integer(i128::from(rate)),
                    "        ",
                );
            }
            if let Some(delay) = patch.keyboard_repeat_delay {
                upsert_child_scalar(
                    keyboard,
                    "repeat-delay",
                    KdlValue::Integer(i128::from(delay)),
                    "        ",
                );
            }
        }
        if has_touchpad_patch {
            let touchpad = ensure_nested_block(input, "touchpad", "    ");
            if let Some(tap) = patch.touchpad_tap {
                upsert_child_scalar(touchpad, "tap", KdlValue::Bool(tap), "        ");
            }
            if let Some(natural_scroll) = patch.touchpad_natural_scroll {
                upsert_child_scalar(
                    touchpad,
                    "natural-scroll",
                    KdlValue::Bool(natural_scroll),
                    "        ",
                );
            }
            if let Some(dwt) = patch.touchpad_dwt {
                upsert_child_scalar(touchpad, "dwt", KdlValue::Bool(dwt), "        ");
            }
            if let Some(left_handed) = patch.touchpad_left_handed {
                upsert_child_scalar(
                    touchpad,
                    "left-handed",
                    KdlValue::Bool(left_handed),
                    "        ",
                );
            }
            if let Some(scroll_method) = patch.touchpad_scroll_method {
                upsert_child_scalar(
                    touchpad,
                    "scroll-method",
                    KdlValue::String(scroll_method_str(scroll_method).into()),
                    "        ",
                );
            }
            if let Some(accel_profile) = patch.touchpad_accel_profile {
                upsert_child_scalar(
                    touchpad,
                    "accel-profile",
                    KdlValue::String(accel_profile_str(accel_profile).into()),
                    "        ",
                );
            }
            if let Some(accel_speed) = patch.touchpad_accel_speed {
                upsert_child_scalar(
                    touchpad,
                    "accel-speed",
                    KdlValue::Float(round_accel_speed_hundredths(accel_speed)),
                    "        ",
                );
            }
        }
        if has_mouse_patch {
            let mouse = ensure_nested_block(input, "mouse", "    ");
            if let Some(natural_scroll) = patch.mouse_natural_scroll {
                upsert_child_scalar(
                    mouse,
                    "natural-scroll",
                    KdlValue::Bool(natural_scroll),
                    "        ",
                );
            }
            if let Some(left_handed) = patch.mouse_left_handed {
                upsert_child_scalar(mouse, "left-handed", KdlValue::Bool(left_handed), "        ");
            }
            if let Some(accel_profile) = patch.mouse_accel_profile {
                upsert_child_scalar(
                    mouse,
                    "accel-profile",
                    KdlValue::String(accel_profile_str(accel_profile).into()),
                    "        ",
                );
            }
            if let Some(accel_speed) = patch.mouse_accel_speed {
                upsert_child_scalar(
                    mouse,
                    "accel-speed",
                    KdlValue::Float(round_accel_speed_hundredths(accel_speed)),
                    "        ",
                );
            }
        }
    }

    for (connector, scale) in &patch.output_scales {
        let output = ensure_output_block(&mut doc, connector);
        let value = match scale {
            OutputScaleSetting::Auto => KdlValue::String("auto".into()),
            OutputScaleSetting::Factor(f) => KdlValue::Float(*f),
        };
        upsert_child_scalar(output, "scale", value, "    ");
    }
    for (connector, mode) in &patch.output_modes {
        let output = ensure_output_block(&mut doc, connector);
        upsert_child_scalar(output, "mode", KdlValue::String(mode.trim().to_string()), "    ");
    }
    for (connector, &(x, y)) in &patch.output_positions {
        let output = ensure_output_block(&mut doc, connector);
        let pos_node = find_or_append_top_node(output, "position", "    ");
        pos_node.entries_mut().retain(|e| e.name().is_some());
        upsert_property(pos_node, "x", KdlValue::Integer(i128::from(x)));
        upsert_property(pos_node, "y", KdlValue::Integer(i128::from(y)));
    }
    for (connector, &enabled) in &patch.output_enabled {
        let output = ensure_output_block(&mut doc, connector);
        upsert_child_scalar(output, "enabled", KdlValue::Bool(enabled), "    ");
    }
    for (kind, patch_secs) in [
        (ManagedIdleKind::ScreenBlank, patch.idle_screen_blank_secs),
        (ManagedIdleKind::Lock, patch.idle_lock_secs),
        (ManagedIdleKind::Suspend, patch.idle_suspend_secs),
    ] {
        match patch_secs {
            None => {}
            Some(None) => remove_managed_idle_timeouts(&mut doc, kind),
            Some(Some(secs)) => {
                let idle = ensure_block_node(&mut doc, "idle");
                upsert_managed_idle_timeout(idle, kind, secs)?;
            }
        }
    }

    if let Some((old_combo, new_combo)) = &patch.rebind {
        let old = old_combo.trim();
        let new = new_combo.trim();
        if old != new {
            let binds_children = doc
                .nodes_mut()
                .iter_mut()
                .rev()
                .filter(|n| n.name().value() == "binds")
                .find_map(|binds_node| {
                    let has_old = binds_node.children().is_some_and(|c| {
                        c.nodes()
                            .iter()
                            .any(|child| !is_null_unbind(child) && child.name().value() == old)
                    });
                    if has_old {
                        binds_node.children_mut().as_mut()
                    } else {
                        None
                    }
                })
                .ok_or_else(|| SettingsEditError::InvalidValue {
                    field: "binds".into(),
                    message: format!("binding `{old}` not found in config"),
                })?;

            if binds_children
                .nodes()
                .iter()
                .any(|child| child.name().value() == new)
            {
                return Err(SettingsEditError::InvalidValue {
                    field: "binds".into(),
                    message: format!("shortcut `{new}` is already bound"),
                });
            }

            let target = binds_children
                .nodes_mut()
                .iter_mut()
                .rev()
                .find(|child| !is_null_unbind(child) && child.name().value() == old)
                .expect("checked has_old");
            target.set_name(KdlIdentifier::from(new));
        }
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
    if let Some(expected) = patch.touchpad_tap {
        check_readback("input.touchpad.tap", expected, readback.touchpad_tap)?;
    }
    if let Some(expected) = patch.touchpad_natural_scroll {
        check_readback(
            "input.touchpad.natural-scroll",
            expected,
            readback.touchpad_natural_scroll,
        )?;
    }
    if let Some(expected) = patch.touchpad_dwt {
        check_readback("input.touchpad.dwt", expected, readback.touchpad_dwt)?;
    }
    if let Some(expected) = patch.touchpad_left_handed {
        check_readback("input.touchpad.left-handed", expected, readback.touchpad_left_handed)?;
    }
    if let Some(expected) = patch.touchpad_scroll_method {
        check_readback_debug(
            "input.touchpad.scroll-method",
            expected,
            readback.touchpad_scroll_method,
        )?;
    }
    if let Some(expected) = patch.touchpad_accel_profile {
        check_readback_debug(
            "input.touchpad.accel-profile",
            expected,
            readback.touchpad_accel_profile,
        )?;
    }
    if let Some(raw_expected) = patch.touchpad_accel_speed {
        let expected = round_accel_speed_hundredths(raw_expected) as f32;
        check_readback("input.touchpad.accel-speed", expected, readback.touchpad_accel_speed)?;
    }
    if let Some(expected) = patch.mouse_natural_scroll {
        check_readback("input.mouse.natural-scroll", expected, readback.mouse_natural_scroll)?;
    }
    if let Some(expected) = patch.mouse_left_handed {
        check_readback("input.mouse.left-handed", expected, readback.mouse_left_handed)?;
    }
    if let Some(expected) = patch.mouse_accel_profile {
        check_readback_debug("input.mouse.accel-profile", expected, readback.mouse_accel_profile)?;
    }
    if let Some(raw_expected) = patch.mouse_accel_speed {
        let expected = round_accel_speed_hundredths(raw_expected) as f32;
        check_readback("input.mouse.accel-speed", expected, readback.mouse_accel_speed)?;
    }
    if let Some(expected) = &patch.keyboard_layout {
        check_readback_debug(
            "input.keyboard.layout",
            expected.trim(),
            readback.keyboard_layout.as_str(),
        )?;
    }
    if let Some(expected) = &patch.keyboard_variant {
        check_readback_debug(
            "input.keyboard.variant",
            expected.trim(),
            readback.keyboard_variant.as_str(),
        )?;
    }
    if let Some(expected) = &patch.keyboard_options {
        check_readback_debug(
            "input.keyboard.options",
            expected.trim(),
            readback.keyboard_options.as_str(),
        )?;
    }
    if let Some(expected) = patch.keyboard_repeat_rate {
        check_readback("input.keyboard.repeat-rate", expected, readback.keyboard_repeat_rate)?;
    }
    if let Some(expected) = patch.keyboard_repeat_delay {
        check_readback("input.keyboard.repeat-delay", expected, readback.keyboard_repeat_delay)?;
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
    for (connector, raw_expected) in &patch.output_modes {
        let expected = raw_expected.trim();
        if readback.output_modes.get(connector).map(String::as_str) != Some(expected) {
            return Err(SettingsEditError::InvalidValue {
                field: format!("output.{connector}.mode"),
                message: format!(
                    "readback mismatch: expected {expected:?}, got {:?}",
                    readback.output_modes.get(connector)
                ),
            });
        }
    }
    for (connector, expected) in &patch.output_positions {
        if readback.output_positions.get(connector) != Some(expected) {
            return Err(SettingsEditError::InvalidValue {
                field: format!("output.{connector}.position"),
                message: format!(
                    "readback mismatch: expected {expected:?}, got {:?}",
                    readback.output_positions.get(connector)
                ),
            });
        }
    }
    for (connector, expected) in &patch.output_enabled {
        if readback.output_enabled.get(connector) != Some(expected) {
            return Err(SettingsEditError::InvalidValue {
                field: format!("output.{connector}.enabled"),
                message: format!(
                    "readback mismatch: expected {expected:?}, got {:?}",
                    readback.output_enabled.get(connector)
                ),
            });
        }
    }
    if let Some(expected) = patch.idle_screen_blank_secs {
        check_readback_debug("idle.screen-blank", expected, readback.idle_screen_blank_secs)?;
    }
    if let Some(expected) = patch.idle_lock_secs {
        check_readback_debug("idle.lock", expected, readback.idle_lock_secs)?;
    }
    if let Some(expected) = patch.idle_suspend_secs {
        check_readback_debug("idle.suspend", expected, readback.idle_suspend_secs)?;
    }
    if let Some((old_combo, new_combo)) = &patch.rebind {
        let old = old_combo.trim();
        let new = new_combo.trim();
        if old != new && !readback.bindings.iter().any(|b| b.combo == new) {
            return Err(SettingsEditError::InvalidValue {
                field: "binds".into(),
                message: format!("readback mismatch: expected binding `{new}`"),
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
