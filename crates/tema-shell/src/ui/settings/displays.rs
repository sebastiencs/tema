use std::collections::{HashMap, HashSet};

use {
    taffy::{
        prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, FlexWrap,
        JustifyContent, LengthPercentage, LengthPercentageAuto, Position, Size, Style,
    },
    tema_ipc::Output,
};

use crate::{
    config::ThemeConfig,
    settings::kdl_edit::{
        OutputScaleSetting, VrrMode, MAX_NIGHT_BRIGHTNESS, MAX_OUTPUT_COORD, MIN_NIGHT_BRIGHTNESS,
    },
    ui::layout::{fade_rgba, HitId, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        is_action_hovered, pill_button, rounded_style, row_with_control, segmented_pills,
        setting_card, setting_header, setting_row_card, slider_block, text_node, toggle_switch,
        uniform_padding,
    },
    CompositorUiData, HoverTarget, SettingsAction, SettingsSlider, NIGHT_TEMP_MAX, NIGHT_TEMP_MIN,
};

const PREVIEW_STAGE_MAX_W: f32 = 400.0;
const PREVIEW_STAGE_MAX_H: f32 = 136.0;
const PREVIEW_CONTAINER_H: f32 = 160.0;
const POSITION_NUDGE_PX: i32 = 100;

/// Compute the logical `(width, height)` of `output` from its physical dimensions and scale.
pub fn output_logical_size(o: &Output) -> (f32, f32) {
    let s = if o.scale.is_finite() && o.scale > 0.0 { o.scale as f32 } else { 1.0 };
    (o.width as f32 / s, o.height as f32 / s)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_displays_page(
    theme: &ThemeConfig,
    compositor: &CompositorUiData,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    let mut cards = Vec::new();

    if let Some(secs) = compositor.display_revert_secs_left {
        cards.push(build_revert_banner(theme, secs, hovered, s, border_w, next_hit_id, hits));
    }

    if compositor.outputs.is_empty() {
        cards.push(setting_card(
            theme,
            vec![
                setting_header(theme, "Displays", None, s),
                text_node("No outputs reported by compositor", theme, 12.0 * s, false, theme.muted),
            ],
            s,
            border_w,
        ));
    } else {
        let selected = compositor
            .selected_output
            .as_deref()
            .and_then(|name| compositor.outputs.iter().find(|o| o.name == name))
            .or_else(|| compositor.outputs.first())
            .expect("outputs verified non-empty");

        cards.push(build_arrangement_card(
            theme,
            compositor,
            selected,
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
        cards.push(build_selected_output_card(
            theme,
            compositor,
            selected,
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }

    cards.push(build_vrr_card(theme, compositor, hovered, s, border_w, next_hit_id, hits));
    cards.push(build_night_light_card(theme, compositor, hovered, s, border_w, next_hit_id, hits));
    cards
}

#[allow(clippy::too_many_arguments)]
fn build_revert_banner(
    theme: &ThemeConfig,
    secs: u8,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let keep_btn = pill_button(
        theme,
        "Keep Changes",
        true,
        Some(SettingsAction::KeepDisplayChanges),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let revert_btn = pill_button(
        theme,
        "Revert",
        false,
        Some(SettingsAction::RevertDisplayChanges),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );

    let buttons = UiNode {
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
        content: UiContent::Container(vec![keep_btn, revert_btn]),
    };

    let row = row_with_control(
        theme,
        &format!("Display settings changed — reverting in {secs}s"),
        Some("Confirm to keep these display settings"),
        buttons,
        s,
    );

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            padding: uniform_padding(14.0 * s),
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.highlight, 0.14),
            12.0 * s,
            border_w,
            theme.highlight,
        )),
        hit_id: None,
        content: UiContent::Container(vec![row]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_arrangement_card(
    theme: &ThemeConfig,
    compositor: &CompositorUiData,
    selected: &Output,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;

    struct TileBox<'a> {
        output: &'a Output,
        ox: f32,
        oy: f32,
        lw: f32,
        lh: f32,
    }

    let mut items = Vec::with_capacity(compositor.outputs.len());
    for o in &compositor.outputs {
        let (x, y) = effective_position(compositor, o);
        let (lw, lh) = output_logical_size(o);
        let vis_w = lw.max(1.0);
        let vis_h = lh.max(1.0);
        let ox = x as f32;
        let oy = y as f32;
        min_x = min_x.min(ox);
        min_y = min_y.min(oy);
        max_x = max_x.max(ox + vis_w);
        max_y = max_y.max(oy + vis_h);
        items.push(TileBox { output: o, ox, oy, lw: vis_w, lh: vis_h });
    }

    let box_w = (max_x - min_x).max(1.0);
    let box_h = (max_y - min_y).max(1.0);
    let avail_w = PREVIEW_STAGE_MAX_W * s;
    let avail_h = PREVIEW_STAGE_MAX_H * s;
    let fit_scale = (avail_w / box_w).min(avail_h / box_h);
    let stage_w = (box_w * fit_scale).max(40.0 * s);
    let stage_h = (box_h * fit_scale).max(28.0 * s);

    let mut tiles = Vec::with_capacity(items.len());
    for item in items {
        let o = item.output;
        let is_selected = o.name == selected.name;
        let action = SettingsAction::SelectDisplayOutput(o.name.clone());
        let is_hovered = is_action_hovered(hovered, &action);
        let hit_id = super::widgets::alloc_hit(next_hit_id, hits, action);

        let tile_w = (item.lw * fit_scale).max(40.0 * s).min(stage_w);
        let tile_h = (item.lh * fit_scale).max(28.0 * s).min(stage_h);
        let tile_x = ((item.ox - min_x) * fit_scale).clamp(0.0, (stage_w - tile_w).max(0.0));
        let tile_y = ((item.oy - min_y) * fit_scale).clamp(0.0, (stage_h - tile_h).max(0.0));

        let eff_enabled = effective_enabled(compositor, o);
        let (tile_fill, tile_border, tile_border_w) = if is_selected {
            (fade_rgba(theme.highlight, 0.22), theme.highlight, 2.0 * s)
        } else if is_hovered {
            (fade_rgba(theme.accent, 0.65), theme.highlight, border_w)
        } else if eff_enabled {
            (fade_rgba(theme.surface, 0.9), theme.accent, border_w)
        } else {
            (fade_rgba(theme.background, 0.6), fade_rgba(theme.accent, 0.5), border_w)
        };

        let dim_label = if o.width > 0 && o.height > 0 {
            format!("{}x{}", o.width, o.height)
        } else {
            "0x0".to_string()
        };
        let label_max_w = (tile_w - 8.0 * s).max(16.0 * s);
        let name_color = if eff_enabled { theme.text } else { theme.muted };

        let mut name_node = text_node(&o.name, theme, 11.5 * s, is_selected, name_color);
        name_node.style.max_size.width = LengthPercentageAuto::length(label_max_w);

        let mut dim_node = text_node(dim_label, theme, 10.0 * s, false, theme.muted);
        dim_node.style.max_size.width = LengthPercentageAuto::length(label_max_w);

        tiles.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                box_sizing: BoxSizing::BorderBox,
                position: Position::Absolute,
                inset: taffy::Rect {
                    left: LengthPercentageAuto::length(tile_x),
                    top: LengthPercentageAuto::length(tile_y),
                    right: LengthPercentageAuto::auto(),
                    bottom: LengthPercentageAuto::auto(),
                },
                size: Size {
                    width: Dimension::length(tile_w),
                    height: Dimension::length(tile_h),
                },
                padding: uniform_padding(4.0 * s),
                border: uniform_padding(tile_border_w),
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(2.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                tile_fill,
                8.0 * s,
                tile_border_w,
                tile_border,
            )),
            hit_id: Some(hit_id),
            content: UiContent::Container(vec![name_node, dim_node]),
        });
    }

    let stage = UiNode {
        style: Style {
            size: Size {
                width: Dimension::length(stage_w),
                height: Dimension::length(stage_h),
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(tiles),
    };

    let preview_box = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(PREVIEW_CONTAINER_H * s),
            },
            padding: uniform_padding(12.0 * s),
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.background, 0.75),
            10.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: None,
        content: UiContent::Container(vec![stage]),
    };

    let (sel_x, sel_y) = effective_position(compositor, selected);
    let left_x = sel_x
        .saturating_sub(POSITION_NUDGE_PX)
        .clamp(-MAX_OUTPUT_COORD, MAX_OUTPUT_COORD);
    let right_x = sel_x
        .saturating_add(POSITION_NUDGE_PX)
        .clamp(-MAX_OUTPUT_COORD, MAX_OUTPUT_COORD);
    let up_y = sel_y
        .saturating_sub(POSITION_NUDGE_PX)
        .clamp(-MAX_OUTPUT_COORD, MAX_OUTPUT_COORD);
    let down_y = sel_y
        .saturating_add(POSITION_NUDGE_PX)
        .clamp(-MAX_OUTPUT_COORD, MAX_OUTPUT_COORD);

    let controls = vec![
        pill_button(
            theme,
            "Left -100",
            false,
            Some(SettingsAction::SetOutputPosition(selected.name.clone(), left_x, sel_y)),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ),
        pill_button(
            theme,
            "Right +100",
            false,
            Some(SettingsAction::SetOutputPosition(selected.name.clone(), right_x, sel_y)),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ),
        pill_button(
            theme,
            "Up -100",
            false,
            Some(SettingsAction::SetOutputPosition(selected.name.clone(), sel_x, up_y)),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ),
        pill_button(
            theme,
            "Down +100",
            false,
            Some(SettingsAction::SetOutputPosition(selected.name.clone(), sel_x, down_y)),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ),
        pill_button(
            theme,
            "Align Side-by-Side",
            false,
            Some(SettingsAction::AlignOutputsSideBySide),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ),
    ];

    let controls_row = UiNode {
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
        content: UiContent::Container(controls),
    };

    let subtitle =
        format!("Selected: {} at ({sel_x}, {sel_y}) · Click a display to configure", selected.name);

    setting_card(
        theme,
        vec![
            setting_header(theme, "Display Arrangement", Some(&subtitle), s),
            preview_box,
            controls_row,
        ],
        s,
        border_w,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_selected_output_card(
    theme: &ThemeConfig,
    compositor: &CompositorUiData,
    selected: &Output,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let eff_enabled = effective_enabled(compositor, selected);
    let enabled_toggle = toggle_switch(
        theme,
        eff_enabled,
        SettingsAction::SetOutputEnabled(selected.name.clone(), !eff_enabled),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let enabled_row = row_with_control(
        theme,
        "Enabled",
        Some("Enable or disable this display output"),
        enabled_toggle,
        s,
    );

    let mut seen_modes = HashSet::new();
    let mut mode_strings = Vec::new();
    for m in &selected.modes {
        if m.width <= 0 || m.height <= 0 {
            continue;
        }
        let formatted = format_mode(m.width, m.height, m.refresh_mhz);
        if seen_modes.insert(formatted.clone()) {
            mode_strings.push(formatted);
        }
    }

    let live_mode = (selected.width > 0 && selected.height > 0)
        .then(|| format_mode(selected.width, selected.height, selected.refresh_mhz));
    let active_mode = compositor
        .settings
        .output_modes
        .get(&selected.name)
        .map(|m| m.trim().to_string())
        .or_else(|| live_mode.clone());

    let mode_section = if mode_strings.is_empty() {
        vec![setting_header(
            theme,
            "Resolution & Refresh Rate",
            Some("No modes advertised for this output"),
            s,
        )]
    } else {
        let mode_pills: Vec<UiNode> = mode_strings
            .into_iter()
            .map(|mode_str| {
                let active = active_mode.as_deref() == Some(mode_str.as_str());
                pill_button(
                    theme,
                    &mode_str,
                    active,
                    Some(SettingsAction::SetOutputMode(selected.name.clone(), mode_str.clone())),
                    hovered,
                    s,
                    border_w,
                    next_hit_id,
                    hits,
                )
            })
            .collect();
        vec![
            setting_header(theme, "Resolution & Refresh Rate", None, s),
            wrap_pill_row(mode_pills, s),
        ]
    };

    let scale_options = [
        ("Auto", OutputScaleSetting::Auto),
        ("1x", OutputScaleSetting::Factor(1.0)),
        ("1.25x", OutputScaleSetting::Factor(1.25)),
        ("1.5x", OutputScaleSetting::Factor(1.5)),
        ("1.75x", OutputScaleSetting::Factor(1.75)),
        ("2x", OutputScaleSetting::Factor(2.0)),
    ];
    let configured_scale = compositor
        .settings
        .output_scales
        .get(&selected.name)
        .copied()
        .unwrap_or(OutputScaleSetting::Auto);
    let scale_pills: Vec<UiNode> = scale_options
        .iter()
        .map(|(label, target)| {
            pill_button(
                theme,
                label,
                output_scale_matches(configured_scale, *target),
                Some(SettingsAction::SetOutputScale(selected.name.clone(), *target)),
                hovered,
                s,
                border_w,
                next_hit_id,
                hits,
            )
        })
        .collect();

    let live_scale = (selected.scale.is_finite() && selected.scale > 0.0).then_some(selected.scale);
    let scale_subtitle = match configured_scale {
        OutputScaleSetting::Auto => match live_scale {
            Some(live) => format!("Auto ({live:.2}x)"),
            None => "Auto".to_string(),
        },
        OutputScaleSetting::Factor(f) => format!("{f:.2}x"),
    };
    let status_text = if !eff_enabled {
        "Disabled".to_string()
    } else if let Some(mode) = &live_mode {
        format!("{mode} · Scale: {scale_subtitle}")
    } else {
        format!("Scale: {scale_subtitle}")
    };

    let mut children =
        vec![setting_header(theme, &selected.name, Some(&status_text), s), enabled_row];
    children.extend(mode_section);
    children.push(setting_header(theme, "Scale", None, s));
    children.push(wrap_pill_row(scale_pills, s));

    setting_card(theme, children, s, border_w)
}

#[allow(clippy::too_many_arguments)]
fn build_vrr_card(
    theme: &ThemeConfig,
    compositor: &CompositorUiData,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let vrr_pills = segmented_pills(
        theme,
        &[
            ("Off", compositor.settings.vrr == VrrMode::Off, SettingsAction::SetVrr(VrrMode::Off)),
            ("On", compositor.settings.vrr == VrrMode::On, SettingsAction::SetVrr(VrrMode::On)),
            (
                "Auto",
                compositor.settings.vrr == VrrMode::Auto,
                SettingsAction::SetVrr(VrrMode::Auto),
            ),
        ],
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    setting_row_card(
        theme,
        "Variable Refresh Rate (VRR)",
        Some("Adaptive sync mode for supported displays"),
        vrr_pills,
        s,
        border_w,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_night_light_card(
    theme: &ThemeConfig,
    compositor: &CompositorUiData,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let nl_subtitle = if compositor.ipc_connected {
        "Live via tema IPC"
    } else {
        "Saved to tema/config.kdl (compositor offline)"
    };
    let nl_toggle = toggle_switch(
        theme,
        compositor.settings.night_light_enabled,
        SettingsAction::SetNightLightEnabled(!compositor.settings.night_light_enabled),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let nl_header = row_with_control(theme, "Night Light", Some(nl_subtitle), nl_toggle, s);

    let temp_ratio = ((compositor.settings.night_light_temperature as f32 - NIGHT_TEMP_MIN as f32)
        / (NIGHT_TEMP_MAX - NIGHT_TEMP_MIN) as f32)
        .clamp(0.0, 1.0);
    let temp_block = slider_block(
        theme,
        "Color Temperature",
        Some("Warmth applied while Night Light is enabled (1000–6500 K)"),
        format!("{} K", compositor.settings.night_light_temperature),
        SettingsSlider::NightLightTemperature,
        temp_ratio,
        hovered,
        s,
        border_w,
    );

    let brightness_clamped = compositor
        .settings
        .night_light_brightness
        .clamp(MIN_NIGHT_BRIGHTNESS, MAX_NIGHT_BRIGHTNESS);
    let brightness_ratio = ((brightness_clamped - MIN_NIGHT_BRIGHTNESS)
        / (MAX_NIGHT_BRIGHTNESS - MIN_NIGHT_BRIGHTNESS))
        .clamp(0.0, 1.0);
    let brightness_pct = (brightness_clamped * 100.0).round() as u32;
    let brightness_block = slider_block(
        theme,
        "Night Brightness",
        Some("Screen dimming level during Night Light (10%–100%)"),
        format!("{brightness_pct}%"),
        SettingsSlider::NightLightBrightness,
        brightness_ratio,
        hovered,
        s,
        border_w,
    );

    setting_card(theme, vec![nl_header, temp_block, brightness_block], s, border_w)
}

fn wrap_pill_row(pills: Vec<UiNode>, s: f32) -> UiNode {
    UiNode {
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
    }
}

fn effective_position(compositor: &CompositorUiData, o: &Output) -> (i32, i32) {
    compositor
        .settings
        .output_positions
        .get(&o.name)
        .copied()
        .unwrap_or((o.x, o.y))
}

fn effective_enabled(compositor: &CompositorUiData, o: &Output) -> bool {
    compositor
        .settings
        .output_enabled
        .get(&o.name)
        .copied()
        .unwrap_or(o.enabled)
}

fn format_mode(width: i32, height: i32, refresh_mhz: i32) -> String {
    if refresh_mhz > 0 {
        format!("{width}x{height}@{}", (refresh_mhz + 500) / 1000)
    } else {
        format!("{width}x{height}")
    }
}

fn output_scale_matches(configured: OutputScaleSetting, target: OutputScaleSetting) -> bool {
    match (configured, target) {
        (OutputScaleSetting::Auto, OutputScaleSetting::Auto) => true,
        (OutputScaleSetting::Factor(a), OutputScaleSetting::Factor(b)) => (a - b).abs() < 0.01,
        _ => false,
    }
}
