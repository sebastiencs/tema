use std::collections::HashMap;

use crate::{
    config::ThemeConfig,
    settings::kdl_edit::{AccelProfile, ScrollMethod},
    ui::layout::{HitId, UiNode},
};

use super::{
    widgets::{
        card_row, grouped_card, row_with_control, section_group, section_header_row,
        segmented_pills, slider_block, toggle_switch,
    },
    CompositorUiData, HoverTarget, SettingsAction, SettingsSlider,
};

#[allow(clippy::too_many_arguments)]
pub(super) fn build_input_page(
    theme: &ThemeConfig,
    compositor: &CompositorUiData,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> Vec<UiNode> {
    let settings = &compositor.settings;

    let tp_tap = toggle_row(
        theme,
        "Tap to Click",
        Some("Tap the touchpad to register a click"),
        settings.touchpad_tap,
        SettingsAction::SetTouchpadTap(!settings.touchpad_tap),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let tp_natural_scroll = toggle_row(
        theme,
        "Natural Scroll",
        Some("Invert vertical and horizontal touchpad scrolling direction"),
        settings.touchpad_natural_scroll,
        SettingsAction::SetTouchpadNaturalScroll(!settings.touchpad_natural_scroll),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let tp_dwt = toggle_row(
        theme,
        "Disable While Typing",
        Some("Ignore accidental palm touches while typing"),
        settings.touchpad_dwt,
        SettingsAction::SetTouchpadDwt(!settings.touchpad_dwt),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let tp_left_handed = toggle_row(
        theme,
        "Left-Handed",
        Some("Swap primary and secondary touchpad buttons"),
        settings.touchpad_left_handed,
        SettingsAction::SetTouchpadLeftHanded(!settings.touchpad_left_handed),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let tp_scroll_pills = segmented_pills(
        theme,
        &[
            (
                "Two-Finger",
                settings.touchpad_scroll_method == ScrollMethod::TwoFinger,
                SettingsAction::SetTouchpadScrollMethod(ScrollMethod::TwoFinger),
            ),
            (
                "Edge",
                settings.touchpad_scroll_method == ScrollMethod::Edge,
                SettingsAction::SetTouchpadScrollMethod(ScrollMethod::Edge),
            ),
            (
                "Off",
                settings.touchpad_scroll_method == ScrollMethod::NoScroll,
                SettingsAction::SetTouchpadScrollMethod(ScrollMethod::NoScroll),
            ),
        ],
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let tp_scroll_row = card_row(
        vec![row_with_control(
            theme,
            "Scroll Method",
            Some("Gesture used for scrolling on the touchpad"),
            tp_scroll_pills,
            s,
        )],
        s,
    );
    let tp_accel_row = accel_profile_row(
        theme,
        settings.touchpad_accel_profile,
        SettingsAction::SetTouchpadAccelProfile,
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let tp_speed_slider = pointer_speed_slider(
        theme,
        settings.touchpad_accel_speed,
        SettingsSlider::TouchpadAccelSpeed,
        hovered,
        s,
        border_w,
    );

    let touchpad_section = section_group(
        section_header_row(theme, "Touchpad", None, s),
        grouped_card(
            theme,
            vec![
                tp_tap,
                tp_natural_scroll,
                tp_dwt,
                tp_left_handed,
                tp_scroll_row,
                tp_accel_row,
                tp_speed_slider,
            ],
            s,
            border_w,
        ),
        s,
    );

    let mouse_natural_scroll = toggle_row(
        theme,
        "Natural Scroll",
        Some("Invert vertical and horizontal mouse wheel scrolling direction"),
        settings.mouse_natural_scroll,
        SettingsAction::SetMouseNaturalScroll(!settings.mouse_natural_scroll),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let mouse_left_handed = toggle_row(
        theme,
        "Left-Handed",
        Some("Swap primary and secondary mouse buttons"),
        settings.mouse_left_handed,
        SettingsAction::SetMouseLeftHanded(!settings.mouse_left_handed),
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let mouse_accel_row = accel_profile_row(
        theme,
        settings.mouse_accel_profile,
        SettingsAction::SetMouseAccelProfile,
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    let mouse_speed_slider = pointer_speed_slider(
        theme,
        settings.mouse_accel_speed,
        SettingsSlider::MouseAccelSpeed,
        hovered,
        s,
        border_w,
    );

    let mouse_section = section_group(
        section_header_row(theme, "Mouse", None, s),
        grouped_card(
            theme,
            vec![mouse_natural_scroll, mouse_left_handed, mouse_accel_row, mouse_speed_slider],
            s,
            border_w,
        ),
        s,
    );

    vec![touchpad_section, mouse_section]
}

#[allow(clippy::too_many_arguments)]
fn toggle_row(
    theme: &ThemeConfig,
    title: &str,
    subtitle: Option<&str>,
    enabled: bool,
    action: SettingsAction,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let toggle = toggle_switch(theme, enabled, action, hovered, s, border_w, next_hit_id, hits);
    card_row(vec![row_with_control(theme, title, subtitle, toggle, s)], s)
}

#[allow(clippy::too_many_arguments)]
fn accel_profile_row(
    theme: &ThemeConfig,
    current: AccelProfile,
    make_action: fn(AccelProfile) -> SettingsAction,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let pills = segmented_pills(
        theme,
        &[
            ("Adaptive", current == AccelProfile::Adaptive, make_action(AccelProfile::Adaptive)),
            ("Flat", current == AccelProfile::Flat, make_action(AccelProfile::Flat)),
        ],
        hovered,
        s,
        border_w,
        next_hit_id,
        hits,
    );
    card_row(
        vec![row_with_control(
            theme,
            "Acceleration Profile",
            Some("Dynamic pointer speed curve or constant 1:1 tracking"),
            pills,
            s,
        )],
        s,
    )
}

fn pointer_speed_slider(
    theme: &ThemeConfig,
    raw_speed: f32,
    slider: SettingsSlider,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let clamped = if raw_speed.is_finite() { raw_speed.clamp(-1.0, 1.0) } else { 0.0 };
    let display = if clamped.abs() < 1e-4 { 0.0 } else { clamped };
    let ratio = ((clamped + 1.0) * 0.5).clamp(0.0, 1.0);
    card_row(
        vec![slider_block(
            theme,
            "Pointer Speed",
            Some("libinput acceleration speed (-1.00 to +1.00)"),
            format!("{display:+.2}"),
            slider,
            ratio,
            hovered,
            s,
            border_w,
        )],
        s,
    )
}
