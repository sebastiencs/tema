use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, AlignItems, Dimension, Display, FlexDirection, FlexWrap, LengthPercentage,
    Size, Style,
};

use crate::{
    config::ThemeConfig,
    ui::layout::{HitId, UiBackground, UiContent, UiNode},
};

use super::{
    widgets::{
        card_row, ghost_button, grouped_card, growing_column, keycaps_badge, mono_text_node,
        pill_button, row_with_control, section_group, section_header_row, segmented_pills,
        text_node,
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

fn friendly_shortcut_label(action: &str) -> String {
    let trimmed = action.trim();
    match trimmed {
        "quit" => "Quit Compositor".to_string(),
        "reload-config" => "Reload Config".to_string(),
        "close" => "Close Window".to_string(),
        "focus-previous" => "Focus Previous Window".to_string(),
        "focus-next" => "Focus Next Window".to_string(),
        "toggle-floating" => "Toggle Floating".to_string(),
        "toggle-fullscreen" => "Toggle Fullscreen".to_string(),
        "toggle-maximize" => "Toggle Maximize".to_string(),
        "toggle-shortcuts-inhibit" => "Toggle Shortcuts Inhibit".to_string(),
        "workspace-next" => "Next Workspace".to_string(),
        "workspace-previous" => "Previous Workspace".to_string(),
        "power-off-outputs" => "Turn Off Monitors".to_string(),
        "toggle-night-light" => "Toggle Night Light".to_string(),
        "window-switcher-next" => "Next Window (Switcher)".to_string(),
        "window-switcher-prev" => "Previous Window (Switcher)".to_string(),
        _ => {
            if let Some(rest) = trimmed.strip_prefix("spawn ") {
                let rest_trimmed = rest.trim();
                let first_token = if let Some(after_open) = rest_trimmed.strip_prefix('"') {
                    after_open.split('"').next().unwrap_or("")
                } else {
                    rest_trimmed
                };
                if let Some(first_word) = first_token.trim().split_whitespace().next() {
                    let first_word = first_word.trim_matches('"');
                    let basename = first_word.rsplit('/').next().unwrap_or(first_word);
                    if !basename.is_empty() {
                        return format!("Launch {basename}");
                    }
                }
            }
            action.to_string()
        }
    }
}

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

    let layout_row = card_row(
        vec![growing_column(
            vec![
                text_node("Layout", theme, 13.0 * s, true, theme.text),
                wrap_pill_group(layout_pills, s),
            ],
            8.0 * s,
        )],
        s,
    );
    let variant_row = card_row(
        vec![growing_column(
            vec![
                text_node("Variant", theme, 13.0 * s, true, theme.text),
                wrap_pill_group(variant_pills, s),
            ],
            8.0 * s,
        )],
        s,
    );
    let layout_section = section_group(
        section_header_row(
            theme,
            "Keyboard Layout",
            Some(text_node("Saved to config.kdl", theme, 11.0 * s, false, theme.muted)),
            s,
        ),
        grouped_card(theme, vec![layout_row, variant_row], s, border_w),
        s,
    );

    let custom_options = (!settings.keyboard_options.is_empty()
        && !OPTIONS_PRESETS
            .iter()
            .any(|&(_, opt)| opt == settings.keyboard_options))
    .then(|| format!("Custom: {}", settings.keyboard_options));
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
    let caps_section = section_group(
        section_header_row(
            theme,
            "Caps Lock Behavior",
            custom_options
                .as_deref()
                .map(|sub| text_node(sub, theme, 11.0 * s, false, theme.muted)),
            s,
        ),
        grouped_card(
            theme,
            vec![card_row(vec![growing_column(vec![wrap_pill_group(options_pills, s)], 0.0)], s)],
            s,
            border_w,
        ),
        s,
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
    let rate_row = card_row(
        vec![row_with_control(theme, "Repeat Rate", Some(&rate_subtitle), rate_pills, s)],
        s,
    );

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
    let delay_row = card_row(
        vec![row_with_control(theme, "Repeat Delay", Some(&delay_subtitle), delay_pills, s)],
        s,
    );

    let repeat_section = section_group(
        section_header_row(theme, "Key Repeat", None, s),
        grouped_card(theme, vec![rate_row, delay_row], s, border_w),
        s,
    );

    let shortcut_rows: Vec<UiNode> = if settings.bindings.is_empty() {
        vec![card_row(
            vec![text_node(
                "No shortcuts configured in config.kdl.",
                theme,
                12.0 * s,
                false,
                theme.muted,
            )],
            s,
        )]
    } else {
        settings
            .bindings
            .iter()
            .map(|binding| {
                let friendly = friendly_shortcut_label(&binding.action);
                let mut left_children =
                    vec![text_node(&friendly, theme, 13.0 * s, true, theme.text)];
                if friendly != binding.action {
                    left_children.push(mono_text_node(
                        &binding.action,
                        theme,
                        11.0 * s,
                        false,
                        theme.muted,
                    ));
                }
                let action_node = growing_column(left_children, 2.0 * s);

                let combo_badge = keycaps_badge(theme, &binding.combo, s, border_w);
                let change_btn = ghost_button(
                    theme,
                    "Change",
                    false,
                    Some(SettingsAction::OpenShortcutCapture {
                        old_combo: binding.combo.clone(),
                        action_label: binding.action.clone(),
                    }),
                    hovered,
                    s,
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

                card_row(vec![action_node, right_controls], s)
            })
            .collect()
    };

    let shortcuts_section = section_group(
        section_header_row(
            theme,
            "Keyboard Shortcuts",
            Some(text_node("Click Change to rebind", theme, 11.0 * s, false, theme.muted)),
            s,
        ),
        grouped_card(theme, shortcut_rows, s, border_w),
        s,
    );

    vec![layout_section, caps_section, repeat_section, shortcuts_section]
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

#[cfg(test)]
mod tests {
    use super::friendly_shortcut_label;

    #[test]
    fn friendly_shortcut_label_strips_spawn_quotes_across_multiple_args() {
        assert_eq!(
            friendly_shortcut_label(r#"spawn "tema-shell" "launcher""#),
            "Launch tema-shell"
        );
        assert_eq!(
            friendly_shortcut_label(r#"spawn "/usr/bin/alacritty" "-e" "htop""#),
            "Launch alacritty"
        );
        assert_eq!(friendly_shortcut_label(r#"spawn "foot""#), "Launch foot");
        assert_eq!(friendly_shortcut_label("spawn alacritty -e htop"), "Launch alacritty");
        assert_eq!(friendly_shortcut_label(r#"spawn """#), r#"spawn """#);
    }
}
