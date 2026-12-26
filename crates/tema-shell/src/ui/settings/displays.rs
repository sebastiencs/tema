use std::collections::{HashMap, HashSet};

use {
    taffy::{
        prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection,
        JustifyContent, LengthPercentage, LengthPercentageAuto, Position, Size, Style,
    },
    tema_ipc::{Output, OutputModeInfo},
};

use crate::{
    config::ThemeConfig,
    ddc::{is_internal_connector, DdcSnapshot, DDC_PERMISSION_HINT},
    settings::kdl_edit::{
        OutputScaleSetting, VrrMode, MAX_NIGHT_BRIGHTNESS, MAX_OUTPUT_COORD, MIN_NIGHT_BRIGHTNESS,
    },
    system::BrightnessState,
    ui::layout::{fade_rgba, HitId, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        card_row, grouped_card, growing_column, icon_badge, icon_leading, is_action_hovered,
        mono_text_node, pill_button, rounded_style, row_with_control, section_group,
        section_header_row, segmented_pills, select_row, setting_header, slider_block, text_node,
        toggle_switch, uniform_padding,
    },
    CompositorUiData, DropdownId, DropdownOption, DropdownRegistry, HoverTarget, SettingsAction,
    SettingsSlider, MAX_DDC_SLIDERS, NIGHT_TEMP_MAX, NIGHT_TEMP_MIN,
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
    brightness: &BrightnessState,
    ddc: &DdcSnapshot,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    open_dropdown: Option<DropdownId>,
    dropdowns: &mut DropdownRegistry,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    let mut cards = Vec::new();

    if let Some(secs) = compositor.display_revert_secs_left {
        cards.push(build_revert_banner(theme, secs, hovered, s, border_w, next_hit_id, hits));
    }

    if compositor.outputs.is_empty() {
        let empty_row = card_row(
            vec![growing_column(
                vec![setting_header(
                    theme,
                    "Displays",
                    Some("No outputs reported by compositor"),
                    s,
                )],
                0.0,
            )],
            s,
        );
        cards.push(grouped_card(theme, vec![empty_row], s, border_w));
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
            brightness,
            ddc,
            hovered,
            s,
            border_w,
            open_dropdown,
            dropdowns,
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

        let mut dim_node = mono_text_node(dim_label, theme, 10.0 * s, false, theme.muted);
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

    let nudge_pills = segmented_pills(
        theme,
        &[
            (
                "Left -100",
                false,
                SettingsAction::SetOutputPosition(selected.name.clone(), left_x, sel_y),
            ),
            (
                "Right +100",
                false,
                SettingsAction::SetOutputPosition(selected.name.clone(), right_x, sel_y),
            ),
            (
                "Up -100",
                false,
                SettingsAction::SetOutputPosition(selected.name.clone(), sel_x, up_y),
            ),
            (
                "Down +100",
                false,
                SettingsAction::SetOutputPosition(selected.name.clone(), sel_x, down_y),
            ),
        ],
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let align_btn = pill_button(
        theme,
        "Align Side-by-Side",
        false,
        Some(SettingsAction::AlignOutputsSideBySide),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );

    let preview_row = card_row(vec![preview_box], s);
    let controls_row = card_row(vec![nudge_pills, align_btn], s);
    let header_trailing = mono_text_node(
        format!("{} · ({}, {})", selected.name, sel_x, sel_y),
        theme,
        11.5 * s,
        false,
        theme.muted,
    );

    section_group(
        section_header_row(theme, "Display Arrangement", Some(header_trailing), s),
        grouped_card(theme, vec![preview_row, controls_row], s, border_w),
        s,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_selected_output_card(
    theme: &ThemeConfig,
    compositor: &CompositorUiData,
    selected: &Output,
    brightness: &BrightnessState,
    ddc: &DdcSnapshot,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    open_dropdown: Option<DropdownId>,
    dropdowns: &mut DropdownRegistry,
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
    let mut rows = vec![card_row(
        vec![row_with_control(
            theme,
            "Enabled",
            Some("Enable or disable this display output"),
            enabled_toggle,
            s,
        )],
        s,
    )];

    let grouped = group_output_modes(&selected.modes);
    let live_mode = (selected.width > 0 && selected.height > 0)
        .then(|| format_mode(selected.width, selected.height, selected.refresh_mhz));
    let active_mode = compositor
        .settings
        .output_modes
        .get(&selected.name)
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .or_else(|| live_mode.clone());
    let active_res = active_mode
        .as_deref()
        .and_then(parse_mode_resolution)
        .or_else(|| {
            (selected.width > 0 && selected.height > 0).then_some((selected.width, selected.height))
        })
        .or_else(|| grouped.first().map(|(res, _)| *res));

    if grouped.is_empty() {
        rows.push(card_row(
            vec![growing_column(
                vec![setting_header(
                    theme,
                    "Resolution & Refresh Rate",
                    Some("No modes advertised for this output"),
                    s,
                )],
                0.0,
            )],
            s,
        ));
    } else {
        let current_res_label = active_res
            .map(|(w, h)| format!("{w}x{h}"))
            .unwrap_or_else(|| "Default".to_string());
        let res_options: Vec<DropdownOption> = grouped
            .iter()
            .filter_map(|((w, h), modes)| {
                let best_mode = modes.first()?;
                Some(DropdownOption {
                    label: format!("{w}x{h}"),
                    subtitle: None,
                    selected: active_res == Some((*w, *h)),
                    action: SettingsAction::SetOutputMode(selected.name.clone(), best_mode.clone()),
                })
            })
            .collect();
        rows.push(select_row(
            "Resolution",
            None,
            &current_res_label,
            DropdownId::DisplayResolution,
            res_options,
            open_dropdown,
            hovered,
            theme,
            s,
            border_w,
            next_hit_id,
            hits,
            dropdowns,
        ));

        let (_, rate_modes) = active_res
            .and_then(|ar| grouped.iter().find(|(res, _)| *res == ar))
            .or_else(|| grouped.first())
            .expect("grouped verified non-empty");
        let rate_options: Vec<DropdownOption> = rate_modes
            .iter()
            .map(|mode_str| {
                let label = mode_refresh_label(mode_str);
                let active = active_mode.as_deref() == Some(mode_str.as_str());
                DropdownOption {
                    label,
                    subtitle: None,
                    selected: active,
                    action: SettingsAction::SetOutputMode(selected.name.clone(), mode_str.clone()),
                }
            })
            .collect();
        let current_hz_label = rate_options
            .iter()
            .find(|opt| opt.selected)
            .or_else(|| rate_options.first())
            .map(|opt| opt.label.clone())
            .unwrap_or_else(|| "Default".to_string());
        rows.push(select_row(
            "Refresh Rate",
            None,
            &current_hz_label,
            DropdownId::DisplayRefreshRate,
            rate_options,
            open_dropdown,
            hovered,
            theme,
            s,
            border_w,
            next_hit_id,
            hits,
            dropdowns,
        ));
    }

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
    let scale_entries: Vec<(&str, bool, SettingsAction)> = scale_options
        .iter()
        .map(|(label, target)| {
            (
                *label,
                output_scale_matches(configured_scale, *target),
                SettingsAction::SetOutputScale(selected.name.clone(), *target),
            )
        })
        .collect();
    let scale_pills =
        segmented_pills(theme, &scale_entries, hovered, s, border_w, next_hit_id, hits);
    rows.push(card_row(vec![row_with_control(theme, "Scale", None, scale_pills, s)], s));

    if is_internal_connector(&selected.name) {
        if let Some(device) = brightness.device.as_deref() {
            let pct = brightness.percent();
            let ratio = ((pct.clamp(5, 100) as f32 - 5.0) / 95.0).clamp(0.0, 1.0);
            rows.push(card_row(
                vec![slider_block(
                    theme,
                    "Brightness",
                    Some(&format!("Backlight: {device} (5%–100%)")),
                    format!("{pct}%"),
                    SettingsSlider::Brightness,
                    ratio,
                    hovered,
                    s,
                    border_w,
                )],
                s,
            ));
        }
    } else if let Some((idx, display)) = ddc
        .displays
        .iter()
        .take(MAX_DDC_SLIDERS)
        .enumerate()
        .find(|(_, d)| d.connector == selected.name)
    {
        let pct = display.percent.min(100);
        let ratio = (pct as f32 / 100.0).clamp(0.0, 1.0);
        let subtitle = if display.label != display.connector {
            format!("DDC/CI · {} (0%–100%)", display.label)
        } else {
            "DDC/CI hardware brightness (0%–100%)".to_string()
        };
        rows.push(card_row(
            vec![slider_block(
                theme,
                "Brightness",
                Some(&subtitle),
                format!("{pct}%"),
                SettingsSlider::DdcBrightness(idx),
                ratio,
                hovered,
                s,
                border_w,
            )],
            s,
        ));
    } else if ddc.permission_denied {
        let hint = ddc
            .permission_hint
            .as_deref()
            .unwrap_or(DDC_PERMISSION_HINT);
        rows.push(card_row(vec![text_node(hint, theme, 11.5 * s, false, theme.muted)], s));
    }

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

    section_group(
        section_header_row(
            theme,
            &selected.name,
            Some(mono_text_node(status_text, theme, 11.5 * s, false, theme.muted)),
            s,
        ),
        grouped_card(theme, rows, s, border_w),
        s,
    )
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
    grouped_card(
        theme,
        vec![card_row(
            vec![row_with_control(
                theme,
                "Variable Refresh Rate (VRR)",
                Some("Adaptive sync mode for supported displays"),
                vrr_pills,
                s,
            )],
            s,
        )],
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
    let nl_header_row = card_row(
        vec![
            icon_leading(
                icon_badge(
                    "\u{f0594}",
                    theme,
                    compositor.settings.night_light_enabled,
                    s,
                    border_w,
                ),
                growing_column(
                    vec![setting_header(theme, "Night Light", Some(nl_subtitle), s)],
                    0.0,
                ),
                s,
            ),
            nl_toggle,
        ],
        s,
    );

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

    section_group(
        section_header_row(theme, "Night Light", None, s),
        grouped_card(
            theme,
            vec![nl_header_row, card_row(vec![temp_block], s), card_row(vec![brightness_block], s)],
            s,
            border_w,
        ),
        s,
    )
}

fn group_output_modes(modes: &[OutputModeInfo]) -> Vec<((i32, i32), Vec<String>)> {
    let mut by_res: HashMap<(i32, i32), Vec<i32>> = HashMap::new();
    for m in modes {
        if m.width <= 0 || m.height <= 0 {
            continue;
        }
        by_res
            .entry((m.width, m.height))
            .or_default()
            .push(m.refresh_mhz);
    }

    let mut grouped: Vec<((i32, i32), Vec<String>)> = by_res
        .into_iter()
        .map(|((w, h), mut refreshes)| {
            refreshes.sort_by(|a, b| b.cmp(a));
            let mut seen = HashSet::new();
            let mut formatted = Vec::new();
            for refresh_mhz in refreshes {
                let s = format_mode(w, h, refresh_mhz);
                if seen.insert(s.clone()) {
                    formatted.push(s);
                }
            }
            ((w, h), formatted)
        })
        .collect();

    grouped.sort_by(|((wa, ha), _), ((wb, hb), _)| {
        let key_a = (*wa as i64 * *ha as i64, *wa, *ha);
        let key_b = (*wb as i64 * *hb as i64, *wb, *hb);
        key_b.cmp(&key_a)
    });
    grouped
}

fn parse_mode_resolution(mode: &str) -> Option<(i32, i32)> {
    let res_part = mode.trim().split('@').next()?.trim();
    let (w_str, h_str) = res_part
        .split_once('x')
        .or_else(|| res_part.split_once('X'))?;
    let w = w_str.trim().parse::<i32>().ok().filter(|&v| v > 0)?;
    let h = h_str.trim().parse::<i32>().ok().filter(|&v| v > 0)?;
    Some((w, h))
}

fn mode_refresh_label(mode: &str) -> String {
    match mode.split_once('@') {
        Some((_, hz)) if !hz.trim().is_empty() => format!("{} Hz", hz.trim()),
        _ => "Default".to_string(),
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
