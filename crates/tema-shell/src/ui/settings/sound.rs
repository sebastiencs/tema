use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, FlexWrap,
    JustifyContent, LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    audio::{AudioDevice, AudioState},
    config::ThemeConfig,
    ui::layout::{fade_rgba, HitId, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        pill_button, rounded_style, row_with_control, setting_card, setting_header, slider_block,
        text_node, toggle_switch, uniform_padding,
    },
    HoverTarget, SettingsAction, SettingsSlider,
};

const MAX_VOLUME_PCT: u8 = 150;

#[allow(clippy::too_many_arguments)]
pub(super) fn build_sound_page(
    theme: &ThemeConfig,
    audio: &AudioState,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    if !audio.available {
        return vec![setting_card(
            theme,
            vec![setting_header(
                theme,
                "Audio Unavailable",
                Some("Could not connect to PipeWire."),
                s,
            )],
            s,
            border_w,
        )];
    }

    let output_card = build_device_card(
        theme,
        "Output",
        "Speakers, headphones, and master volume",
        &audio.sinks,
        audio.default_sink(),
        "No output devices found",
        SettingsAction::SetDefaultAudioSink,
        SettingsSlider::OutputVolume,
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );

    let input_card = build_device_card(
        theme,
        "Input",
        "Microphone and input gain",
        &audio.sources,
        audio.default_source(),
        "No input devices found",
        SettingsAction::SetDefaultAudioSource,
        SettingsSlider::InputVolume,
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );

    let mut app_children =
        vec![setting_header(theme, "Applications", Some("Per-application playback streams"), s)];

    if audio.streams.is_empty() {
        app_children.push(text_node(
            "No applications are currently playing audio.",
            theme,
            12.0 * s,
            false,
            theme.muted,
        ));
    } else {
        for stream in &audio.streams {
            app_children.push(build_stream_row(
                theme,
                stream,
                hovered,
                s,
                border_w,
                next_hit_id,
                hits,
            ));
        }
    }

    let apps_card = setting_card(theme, app_children, s, border_w);
    vec![output_card, input_card, apps_card]
}

#[allow(clippy::too_many_arguments)]
fn build_device_card(
    theme: &ThemeConfig,
    title: &str,
    subtitle: &str,
    devices: &[AudioDevice],
    active_device: Option<&AudioDevice>,
    empty_label: &str,
    select_action: fn(String) -> SettingsAction,
    slider: SettingsSlider,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let mut children = vec![setting_header(theme, title, Some(subtitle), s)];

    if devices.is_empty() {
        children.push(text_node(empty_label, theme, 12.0 * s, false, theme.muted));
    } else {
        let pills: Vec<UiNode> = devices
            .iter()
            .map(|dev| {
                let is_active = active_device.is_some_and(|d| d.id == dev.id);
                pill_button(
                    theme,
                    &dev.description,
                    is_active,
                    Some(select_action(dev.name.clone())),
                    hovered,
                    s,
                    border_w,
                    next_hit_id,
                    hits,
                )
            })
            .collect();
        children.push(UiNode {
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
        });
    }

    if let Some(dev) = active_device {
        let ratio =
            (dev.volume_pct.min(MAX_VOLUME_PCT) as f32 / MAX_VOLUME_PCT as f32).clamp(0.0, 1.0);
        children.push(slider_block(
            theme,
            "Volume",
            Some("0%–150%"),
            format!("{}%", dev.volume_pct),
            slider,
            ratio,
            hovered,
            s,
            border_w,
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
        children.push(row_with_control(theme, "Mute", None, mute_toggle, s));
    }

    setting_card(theme, children, s, border_w)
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
    let label_node = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            min_size: Size {
                width: LengthPercentageAuto::length(0.0),
                height: LengthPercentageAuto::auto(),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![text_node(
            &stream.description,
            theme,
            13.0 * s,
            !stream.muted,
            theme.text,
        )]),
    };

    let vol_color = if stream.muted { theme.muted } else { theme.highlight };
    let vol_label = text_node(format!("{}%", stream.volume_pct), theme, 12.0 * s, true, vol_color);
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

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            padding: uniform_padding(12.0 * s),
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::length(12.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.background, 0.55),
            8.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: None,
        content: UiContent::Container(vec![label_node, controls]),
    }
}
