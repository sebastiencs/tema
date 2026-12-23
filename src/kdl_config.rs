#![allow(dead_code)] // Removed in Milestone 2 when RuntimeConfig calls parse_config_file.

use std::collections::BTreeSet;

use {
    anyhow::bail,
    kdl::{KdlDocument, KdlNode, KdlValue},
};

use crate::config::{
    BlurConfigFile, BorderDecorationConfigFile, ColorManagementConfigFile, ConfigFile,
    DecorationsConfigFile, EffectsConfigFile, GeneralConfigFile, NightLightConfigFile,
    OpacityConfigFile, SessionManagementConfigFile, ShadowDecorationConfigFile, TilingConfigFile,
    TilingDragConfigFile, XwaylandConfigFile,
};

pub(crate) fn parse_config_file(input: &str) -> anyhow::Result<ConfigFile> {
    let doc = parse_doc(input)?;
    let mut config = ConfigFile::default();
    let mut seen_sections = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        match name {
            "general" => {
                mark_seen(&mut seen_sections, name, "config")?;
                let children = require_block(node, "general")?;
                config.general = parse_general(children)?;
            }
            "xwayland" => {
                mark_seen(&mut seen_sections, name, "config")?;
                let children = require_block(node, "xwayland")?;
                config.xwayland = parse_xwayland(children)?;
            }
            "session-management" => {
                mark_seen(&mut seen_sections, name, "config")?;
                let children = require_block(node, "session-management")?;
                config.session_management = parse_session_management(children)?;
            }
            "color-management" => {
                mark_seen(&mut seen_sections, name, "config")?;
                let children = require_block(node, "color-management")?;
                config.color_management = parse_color_management(children)?;
            }
            "night-light" => {
                mark_seen(&mut seen_sections, name, "config")?;
                let children = require_block(node, "night-light")?;
                config.night_light = parse_night_light(children)?;
            }
            "tiling" => {
                mark_seen(&mut seen_sections, name, "config")?;
                let children = require_block(node, "tiling")?;
                config.tiling = parse_tiling(children)?;
            }
            "decorations" => {
                mark_seen(&mut seen_sections, name, "config")?;
                let children = require_block(node, "decorations")?;
                config.decorations = parse_decorations(children)?;
            }
            "effects" => {
                mark_seen(&mut seen_sections, name, "config")?;
                let children = require_block(node, "effects")?;
                config.effects = parse_effects(children)?;
            }
            other => bail!("unknown top-level config section `{other}`"),
        }
    }

    Ok(config)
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

fn single_u64(node: &KdlNode, ctx: &str) -> anyhow::Result<u64> {
    let value = single_value(node, ctx)?;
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

fn single_f32(node: &KdlNode, ctx: &str) -> anyhow::Result<f32> {
    let v = single_f64(node, ctx)?;
    let cast = v as f32;
    if v.is_finite() && !cast.is_finite() {
        bail!("number {v} overflows f32 in `{ctx}`");
    }
    Ok(cast)
}

fn mark_seen(seen: &mut BTreeSet<String>, key: &str, ctx: &str) -> anyhow::Result<()> {
    if !seen.insert(key.to_string()) {
        bail!("duplicate `{key}` in `{ctx}`");
    }
    Ok(())
}

fn parse_general(doc: &KdlDocument) -> anyhow::Result<GeneralConfigFile> {
    let mut out = GeneralConfigFile::default();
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

    Ok(out)
}

fn parse_xwayland(doc: &KdlDocument) -> anyhow::Result<XwaylandConfigFile> {
    let mut out = XwaylandConfigFile::default();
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

    Ok(out)
}

fn parse_session_management(doc: &KdlDocument) -> anyhow::Result<SessionManagementConfigFile> {
    let mut out = SessionManagementConfigFile::default();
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

    Ok(out)
}

fn parse_color_management(doc: &KdlDocument) -> anyhow::Result<ColorManagementConfigFile> {
    let mut out = ColorManagementConfigFile::default();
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

    Ok(out)
}

fn parse_night_light(doc: &KdlDocument) -> anyhow::Result<NightLightConfigFile> {
    let mut out = NightLightConfigFile::default();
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

    Ok(out)
}

fn parse_tiling(doc: &KdlDocument) -> anyhow::Result<TilingConfigFile> {
    let mut out = TilingConfigFile::default();
    let mut seen = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        mark_seen(&mut seen, name, "tiling")?;
        match name {
            "drag" => {
                let children = require_block(node, "tiling.drag")?;
                out.drag = parse_tiling_drag(children)?;
            }
            other => bail!("unknown node `{other}` in `tiling`"),
        }
    }

    Ok(out)
}

fn parse_tiling_drag(doc: &KdlDocument) -> anyhow::Result<TilingDragConfigFile> {
    let mut out = TilingDragConfigFile::default();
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

    Ok(out)
}

fn parse_decorations(doc: &KdlDocument) -> anyhow::Result<DecorationsConfigFile> {
    let mut out = DecorationsConfigFile::default();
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
                out.border = parse_border(children)?;
            }
            "shadow" => {
                let children = require_block(node, "decorations.shadow")?;
                out.shadow = parse_shadow(children)?;
            }
            other => bail!("unknown node `{other}` in `decorations`"),
        }
    }

    Ok(out)
}

fn parse_border(doc: &KdlDocument) -> anyhow::Result<BorderDecorationConfigFile> {
    let mut out = BorderDecorationConfigFile::default();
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

    Ok(out)
}

fn parse_shadow(doc: &KdlDocument) -> anyhow::Result<ShadowDecorationConfigFile> {
    let mut out = ShadowDecorationConfigFile::default();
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

    Ok(out)
}

fn parse_effects(doc: &KdlDocument) -> anyhow::Result<EffectsConfigFile> {
    let mut out = EffectsConfigFile::default();
    let mut seen = BTreeSet::new();

    for node in doc.nodes() {
        let name = node.name().value();
        mark_seen(&mut seen, name, "effects")?;
        match name {
            "blur" => {
                let children = require_block(node, "effects.blur")?;
                out.blur = parse_blur(children)?;
            }
            "opacity" => {
                let children = require_block(node, "effects.opacity")?;
                out.opacity = parse_opacity(children)?;
            }
            other => bail!("unknown node `{other}` in `effects`"),
        }
    }

    Ok(out)
}

fn parse_blur(doc: &KdlDocument) -> anyhow::Result<BlurConfigFile> {
    let mut out = BlurConfigFile::default();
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

    Ok(out)
}

fn parse_opacity(doc: &KdlDocument) -> anyhow::Result<OpacityConfigFile> {
    let mut out = OpacityConfigFile::default();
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

    Ok(out)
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
}
