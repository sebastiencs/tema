use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, AlignItems, Display, FlexDirection, LengthPercentage, Size, Style,
};

use crate::{
    audio::{AudioDevice, AudioState},
    config::ThemeConfig,
    ui::layout::{HitId, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        card_row, grouped_card, growing_column, icon_badge, icon_leading, mono_text_node,
        pill_button, row_with_control, section_group, section_header_row, select_row,
        setting_header, slider_block, text_node, toggle_switch,
    },
    DropdownId, DropdownOption, DropdownRegistry, HoverTarget, SettingsAction, SettingsSlider,
};

const MAX_VOLUME_PCT: u8 = 150;

#[allow(clippy::too_many_arguments)]
pub(super) fn build_sound_page(
    theme: &ThemeConfig,
    audio: &AudioState,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    open_dropdown: Option<DropdownId>,
    dropdowns: &mut DropdownRegistry,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    if !audio.available {
        let row = card_row(
            vec![icon_leading(
                icon_badge("\u{f057e}", theme, false, s, border_w),
                growing_column(
                    vec![setting_header(
                        theme,
                        "Audio Unavailable",
                        Some("Could not connect to PipeWire."),
                        s,
                    )],
                    0.0,
                ),
                s,
            )],
            s,
        );
        return vec![grouped_card(theme, vec![row], s, border_w)];
    }

    let output_section = build_device_section(
        theme,
        "Output",
        "Output Device",
        "\u{f057e}",
        &audio.sinks,
        audio.default_sink(),
        "No output devices found",
        DropdownId::SoundOutput,
        SettingsAction::SetDefaultAudioSink,
        SettingsSlider::OutputVolume,
        hovered,
        s,
        border_w,
        open_dropdown,
        dropdowns,
        next_hit_id,
        hits,
    );

    let input_section = build_device_section(
        theme,
        "Input",
        "Input Device",
        "\u{f036c}",
        &audio.sources,
        audio.default_source(),
        "No input devices found",
        DropdownId::SoundInput,
        SettingsAction::SetDefaultAudioSource,
        SettingsSlider::InputVolume,
        hovered,
        s,
        border_w,
        open_dropdown,
        dropdowns,
        next_hit_id,
        hits,
    );

    let mut app_rows = Vec::new();
    if audio.streams.is_empty() {
        app_rows.push(card_row(
            vec![text_node(
                "No applications are currently playing audio.",
                theme,
                12.0 * s,
                false,
                theme.muted,
            )],
            s,
        ));
    } else {
        for stream in &audio.streams {
            app_rows.push(build_stream_row(theme, stream, hovered, s, border_w, next_hit_id, hits));
        }
    }

    let apps_section = section_group(
        section_header_row(theme, "Applications", None, s),
        grouped_card(theme, app_rows, s, border_w),
        s,
    );
    vec![output_section, input_section, apps_section]
}

#[allow(clippy::too_many_arguments)]
fn build_device_section(
    theme: &ThemeConfig,
    title: &str,
    row_title: &str,
    icon_glyph: &str,
    devices: &[AudioDevice],
    active_device: Option<&AudioDevice>,
    empty_label: &str,
    dropdown_id: DropdownId,
    select_action: fn(String) -> SettingsAction,
    slider: SettingsSlider,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    open_dropdown: Option<DropdownId>,
    dropdowns: &mut DropdownRegistry,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let mut rows = Vec::new();

    if devices.is_empty() {
        rows.push(card_row(
            vec![icon_leading(
                icon_badge(icon_glyph, theme, false, s, border_w),
                text_node(empty_label, theme, 12.0 * s, false, theme.muted),
                s,
            )],
            s,
        ));
    } else {
        let current_device_label = active_device
            .map(|d| d.description.as_str())
            .or_else(|| devices.first().map(|d| d.description.as_str()))
            .unwrap_or(empty_label);
        let options: Vec<DropdownOption> = devices
            .iter()
            .map(|dev| DropdownOption {
                label: dev.description.clone(),
                subtitle: None,
                selected: active_device.is_some_and(|d| d.id == dev.id),
                action: select_action(dev.name.clone()),
            })
            .collect();
        rows.push(select_row(
            row_title,
            None,
            current_device_label,
            dropdown_id,
            options,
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

    if let Some(dev) = active_device {
        let ratio =
            (dev.volume_pct.min(MAX_VOLUME_PCT) as f32 / MAX_VOLUME_PCT as f32).clamp(0.0, 1.0);
        rows.push(card_row(
            vec![slider_block(
                theme,
                "Volume",
                Some("0%–150%"),
                format!("{}%", dev.volume_pct),
                slider,
                ratio,
                hovered,
                s,
                border_w,
            )],
            s,
        ));
        let mute_toggle = toggle_switch(
            theme,
            dev.muted,
            SettingsAction::SetAudioNodeMute { node_id: dev.id, muted: !dev.muted },
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        );
        rows.push(card_row(vec![row_with_control(theme, "Mute", None, mute_toggle, s)], s));
    }

    section_group(
        section_header_row(theme, title, None, s),
        grouped_card(theme, rows, s, border_w),
        s,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_stream_row(
    theme: &ThemeConfig,
    stream: &AudioDevice,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let label_node = icon_leading(
        icon_badge("\u{f057e}", theme, !stream.muted, s, border_w),
        growing_column(
            vec![text_node(&stream.description, theme, 13.0 * s, !stream.muted, theme.text)],
            0.0,
        ),
        s,
    );

    let vol_color = if stream.muted { theme.muted } else { theme.highlight };
    let vol_label =
        mono_text_node(format!("{}%", stream.volume_pct), theme, 12.0 * s, true, vol_color);
    let dec_btn = pill_button(
        theme,
        "-",
        false,
        Some(SettingsAction::SetAudioNodeVolume {
            node_id: stream.id,
            volume_pct: stream.volume_pct.saturating_sub(10),
        }),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let inc_btn = pill_button(
        theme,
        "+",
        false,
        Some(SettingsAction::SetAudioNodeVolume {
            node_id: stream.id,
            volume_pct: stream.volume_pct.saturating_add(10).min(MAX_VOLUME_PCT),
        }),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let mute_btn = pill_button(
        theme,
        if stream.muted { "Unmute" } else { "Mute" },
        stream.muted,
        Some(SettingsAction::SetAudioNodeMute { node_id: stream.id, muted: !stream.muted }),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );

    let controls = UiNode {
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
        content: UiContent::Container(vec![vol_label, dec_btn, inc_btn, mute_btn]),
    };

    card_row(vec![label_node, controls], s)
}
