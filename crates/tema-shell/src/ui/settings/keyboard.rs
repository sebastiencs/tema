use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, FlexWrap,
    JustifyContent, LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    config::ThemeConfig,
    ui::layout::{fade_rgba, HitId, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        pill_button, rounded_style, row_with_control, segmented_pills, setting_card,
        setting_header, text_node, uniform_padding,
    },
    CompositorUiData, HoverTarget, SettingsAction,
};

const LAYOUT_PRESETS: [&str; 8] = ["us", "fr", "gb", "de", "es", "it", "ch", "ca"];
const VARIANT_PRESETS: [(&str, &str); 5] = [
    ("Default", ""),
    ("intl", "intl"),
    ("nodeadkeys", "nodeadkeys"),
    ("dvorak", "dvorak"),
    ("colemak", "colemak"),
];
const OPTIONS_PRESETS: [(&str, &str); 4] = [
    ("Default", ""),
    ("Ctrl", "ctrl:nocaps"),
    ("Escape", "caps:escape"),
    ("Swap Ctrl", "ctrl:swapcaps"),
];
const REPEAT_RATE_PRESETS: [(&str, i32); 4] =
    [("15/s", 15), ("25/s", 25), ("35/s", 35), ("50/s", 50)];
const REPEAT_DELAY_PRESETS: [(&str, i32); 4] =
    [("150 ms", 150), ("250 ms", 250), ("400 ms", 400), ("600 ms", 600)];

#[allow(clippy::too_many_arguments)]
pub(super) fn build_keyboard_page(
    theme: &ThemeConfig,
    compositor: &CompositorUiData,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    let settings = &compositor.settings;

    let mut layout_pills: Vec<UiNode> = LAYOUT_PRESETS
        .iter()
        .map(|&layout| {
            pill_button(
                theme,
                layout,
                settings.keyboard_layout == layout,
                Some(SettingsAction::SetKeyboardLayout(layout.to_string())),
                hovered,
                s,
                border_w,
                next_hit_id,
                hits,
            )
        })
        .collect();
    if !settings.keyboard_layout.is_empty()
        && !LAYOUT_PRESETS.contains(&settings.keyboard_layout.as_str())
    {
        layout_pills.push(pill_button(
            theme,
            &settings.keyboard_layout,
            true,
            Some(SettingsAction::SetKeyboardLayout(settings.keyboard_layout.clone())),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }

    let mut variant_pills: Vec<UiNode> = VARIANT_PRESETS
        .iter()
        .map(|&(label, variant)| {
            pill_button(
                theme,
                label,
                settings.keyboard_variant == variant,
                Some(SettingsAction::SetKeyboardVariant(variant.to_string())),
                hovered,
                s,
                border_w,
                next_hit_id,
                hits,
            )
        })
        .collect();
    if !settings.keyboard_variant.is_empty()
        && !VARIANT_PRESETS
            .iter()
            .any(|&(_, variant)| variant == settings.keyboard_variant)
    {
        variant_pills.push(pill_button(
            theme,
            &settings.keyboard_variant,
            true,
            Some(SettingsAction::SetKeyboardVariant(settings.keyboard_variant.clone())),
            hovered,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }

    let variant_section = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(6.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node("Variant", theme, 12.0 * s, true, theme.secondary_text),
            wrap_pill_group(variant_pills, s),
        ]),
    };

    let layout_card = setting_card(
        theme,
        vec![
            setting_header(
                theme,
                "Keyboard Layout",
                Some("XKB keymap layout and variant saved to config.kdl"),
                s,
            ),
            wrap_pill_group(layout_pills, s),
            variant_section,
        ],
        s,
        border_w,
    );

    let options_subtitle = if !settings.keyboard_options.is_empty()
        && !OPTIONS_PRESETS
            .iter()
            .any(|&(_, opt)| opt == settings.keyboard_options)
    {
        format!("Custom: {}", settings.keyboard_options)
    } else {
        "Configure Caps Lock and XKB keyboard options".to_string()
    };
    let options_pills: Vec<UiNode> = OPTIONS_PRESETS
        .iter()
        .map(|&(label, opt)| {
            pill_button(
                theme,
                label,
                settings.keyboard_options == opt,
                Some(SettingsAction::SetKeyboardOptions(opt.to_string())),
                hovered,
                s,
                border_w,
                next_hit_id,
                hits,
            )
        })
        .collect();
    let caps_card = setting_card(
        theme,
        vec![
            setting_header(theme, "Caps Lock Behavior", Some(&options_subtitle), s),
            wrap_pill_group(options_pills, s),
        ],
        s,
        border_w,
    );

    let rate_subtitle = if REPEAT_RATE_PRESETS
        .iter()
        .any(|&(_, rate)| rate == settings.keyboard_repeat_rate)
    {
        "Keys per second".to_string()
    } else {
        format!("Custom: {}/s", settings.keyboard_repeat_rate)
    };
    let rate_options: Vec<(&str, bool, SettingsAction)> = REPEAT_RATE_PRESETS
        .iter()
        .map(|&(label, rate)| {
            (
                label,
                settings.keyboard_repeat_rate == rate,
                SettingsAction::SetKeyboardRepeatRate(rate),
            )
        })
        .collect();
    let rate_pills = segmented_pills(theme, &rate_options, hovered, s, border_w, next_hit_id, hits);
    let rate_row = row_with_control(theme, "Repeat Rate", Some(&rate_subtitle), rate_pills, s);

    let delay_subtitle = if REPEAT_DELAY_PRESETS
        .iter()
        .any(|&(_, delay)| delay == settings.keyboard_repeat_delay)
    {
        "Delay before repeat starts".to_string()
    } else {
        format!("Custom: {} ms", settings.keyboard_repeat_delay)
    };
    let delay_options: Vec<(&str, bool, SettingsAction)> = REPEAT_DELAY_PRESETS
        .iter()
        .map(|&(label, delay)| {
            (
                label,
                settings.keyboard_repeat_delay == delay,
                SettingsAction::SetKeyboardRepeatDelay(delay),
            )
        })
        .collect();
    let delay_pills =
        segmented_pills(theme, &delay_options, hovered, s, border_w, next_hit_id, hits);
    let delay_row = row_with_control(theme, "Repeat Delay", Some(&delay_subtitle), delay_pills, s);

    let repeat_card = setting_card(
        theme,
        vec![
            setting_header(
                theme,
                "Key Repeat",
                Some("Repeat speed and initial hold delay for held keys"),
                s,
            ),
            rate_row,
            delay_row,
        ],
        s,
        border_w,
    );

    let mut shortcut_children = vec![setting_header(
        theme,
        "Keyboard Shortcuts",
        Some("Click Change to rebind a compositor shortcut"),
        s,
    )];
    if settings.bindings.is_empty() {
        shortcut_children.push(text_node(
            "No shortcuts configured in config.kdl.",
            theme,
            12.0 * s,
            false,
            theme.muted,
        ));
    } else {
        for binding in &settings.bindings {
            let action_node = UiNode {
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
                    &binding.action,
                    theme,
                    12.5 * s,
                    false,
                    theme.text,
                )]),
            };

            let combo_badge = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    flex_shrink: 0.0,
                    box_sizing: BoxSizing::BorderBox,
                    padding: taffy::Rect {
                        left: LengthPercentage::length(10.0 * s),
                        right: LengthPercentage::length(10.0 * s),
                        top: LengthPercentage::length(4.0 * s),
                        bottom: LengthPercentage::length(4.0 * s),
                    },
                    border: uniform_padding(border_w),
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    fade_rgba(theme.accent, 0.25),
                    999.0 * s,
                    border_w,
                    theme.accent,
                )),
                hit_id: None,
                content: UiContent::Container(vec![text_node(
                    &binding.combo,
                    theme,
                    11.5 * s,
                    true,
                    theme.secondary_text,
                )]),
            };

            let change_btn = pill_button(
                theme,
                "Change",
                false,
                Some(SettingsAction::OpenShortcutCapture {
                    old_combo: binding.combo.clone(),
                    action_label: binding.action.clone(),
                }),
                hovered,
                s,
                border_w,
                next_hit_id,
                hits,
            );

            let right_controls = UiNode {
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
                content: UiContent::Container(vec![combo_badge, change_btn]),
            };

            shortcut_children.push(UiNode {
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
                content: UiContent::Container(vec![action_node, right_controls]),
            });
        }
    }
    let shortcuts_card = setting_card(theme, shortcut_children, s, border_w);

    vec![layout_card, caps_card, repeat_card, shortcuts_card]
}

fn wrap_pill_group(pills: Vec<UiNode>, s: f32) -> UiNode {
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
