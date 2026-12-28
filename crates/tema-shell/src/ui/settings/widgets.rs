use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    bluetooth::{
        format_bluetooth_service_uuid, format_passkey, BluetoothPairingKind, BluetoothPairingPrompt,
    },
    config::{Rgba, ThemeConfig, ThemePreset},
    network::VpnImportKind,
    render::RoundedRectStyle,
    ui::{
        layout::{fade_rgba, HitId, TextSpec, UiBackground, UiContent, UiNode},
        text_input::TextInput,
    },
};

use super::{
    DropdownId, DropdownOption, DropdownRegistry, HoverTarget, SettingsAction, SettingsSlider,
    FIRST_DROPDOWN_HIT_ID, FIRST_DROPDOWN_ICON_HIT_ID, FIRST_MODAL_HIT_ID, HIT_DROPDOWN_BACKDROP,
    HIT_DROPDOWN_CARD, HIT_DROPDOWN_LIST_SLOT, HIT_MODAL_BACKDROP, HIT_MODAL_CARD,
    HIT_MODAL_TEXT_INPUT,
};

pub(super) fn alloc_hit(
    next_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
    action: SettingsAction,
) -> HitId {
    let id = HitId(*next_id);
    *next_id += 1;
    hits.insert(id, action);
    id
}

pub(super) fn is_action_hovered(hovered: Option<&HoverTarget>, action: &SettingsAction) -> bool {
    matches!(hovered, Some(HoverTarget::Action(h)) if h == action)
}

fn is_slider_hovered(hovered: Option<&HoverTarget>, slider: SettingsSlider) -> bool {
    matches!(hovered, Some(HoverTarget::Slider(s)) if *s == slider)
}

pub(super) fn uniform_padding(v: f32) -> taffy::Rect<LengthPercentage> {
    taffy::Rect {
        left: LengthPercentage::length(v),
        right: LengthPercentage::length(v),
        top: LengthPercentage::length(v),
        bottom: LengthPercentage::length(v),
    }
}

pub(super) fn zero_rgba() -> Rgba {
    Rgba::new(0, 0, 0, 0)
}

pub(super) fn recessed_input_fill(bg: Rgba) -> Rgba {
    Rgba::new(
        (f32::from(bg.r) * 0.72).round().clamp(0.0, 255.0) as u8,
        (f32::from(bg.g) * 0.72).round().clamp(0.0, 255.0) as u8,
        (f32::from(bg.b) * 0.72).round().clamp(0.0, 255.0) as u8,
        245,
    )
}

/// Build the inner text + static accent caret bar container for a modal [`TextInput`].
pub(super) fn modal_input_content(
    theme: &ThemeConfig,
    input: &TextInput,
    placeholder: &str,
    focused: bool,
    masked: bool,
    s: f32,
) -> UiNode {
    let caret_w = (1.5 * s).max(1.5);
    let mut caret_bar = UiNode {
        style: Style {
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(caret_w),
                height: Dimension::length(15.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.highlight,
            0.75 * s,
            0.0,
            zero_rgba(),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };

    let children = if focused && input.is_empty() {
        caret_bar.style.margin.right = LengthPercentageAuto::length(2.0 * s);
        let mut nodes = vec![caret_bar];
        if !placeholder.is_empty() {
            nodes.push(text_node(placeholder, theme, 12.5 * s, false, theme.muted));
        }
        nodes
    } else if focused {
        let (before, after): (String, String) = if masked {
            let total = input.text().chars().count();
            let cur = input.cursor().min(total);
            ("•".repeat(cur), "•".repeat(total - cur))
        } else {
            let (b, a) = input.split_at_cursor();
            (b.to_string(), a.to_string())
        };
        let mut nodes = Vec::with_capacity(3);
        if !before.is_empty() {
            nodes.push(text_node(before, theme, 12.5 * s, false, theme.text));
        }
        nodes.push(caret_bar);
        if !after.is_empty() {
            nodes.push(text_node(after, theme, 12.5 * s, false, theme.text));
        }
        nodes
    } else if input.is_empty() {
        if placeholder.is_empty() {
            Vec::new()
        } else {
            vec![text_node(placeholder, theme, 12.5 * s, false, theme.muted)]
        }
    } else {
        let display = if masked {
            "•".repeat(input.text().chars().count())
        } else {
            input.text().to_string()
        };
        vec![text_node(display, theme, 12.5 * s, false, theme.text)]
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_grow: 1.0,
            flex_shrink: 1.0,
            min_size: Size {
                width: LengthPercentageAuto::length(0.0),
                height: LengthPercentageAuto::auto(),
            },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(children),
    }
}

/// Build a single-field focused modal text input box with recessed fill and `HIT_MODAL_TEXT_INPUT`.
pub(super) fn modal_single_input_box(
    theme: &ThemeConfig,
    input: &TextInput,
    placeholder: &str,
    masked: bool,
    flex_row_fill: bool,
    s: f32,
) -> UiNode {
    let input_border_w = (1.5 * s).max(1.5);
    let style = if flex_row_fill {
        Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            min_size: Size {
                width: LengthPercentageAuto::length(0.0),
                height: LengthPercentageAuto::auto(),
            },
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(38.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(12.0 * s),
                right: LengthPercentage::length(12.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(input_border_w),
            ..Default::default()
        }
    } else {
        Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(38.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(12.0 * s),
                right: LengthPercentage::length(12.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(input_border_w),
            ..Default::default()
        }
    };
    UiNode {
        style,
        background: UiBackground::RoundedRect(rounded_style(
            recessed_input_fill(theme.background),
            8.0 * s,
            input_border_w,
            theme.highlight,
        )),
        hit_id: Some(HIT_MODAL_TEXT_INPUT),
        content: UiContent::Container(vec![modal_input_content(
            theme,
            input,
            placeholder,
            true,
            masked,
            s,
        )]),
    }
}

pub(super) fn rounded_style(
    fill: Rgba,
    radius: f32,
    border_width: f32,
    border_color: Rgba,
) -> RoundedRectStyle {
    RoundedRectStyle {
        fill,
        radius,
        border_width,
        border_color,
        shadow_radius: 0.0,
        shadow_offset_y: 0.0,
        shadow_color: zero_rgba(),
    }
}

pub(super) const UI_FONT_FAMILY: &str = "sans-serif";

fn text_node_with_family(
    label: impl Into<String>,
    font_family: String,
    size_px: f32,
    bold: bool,
    color: Rgba,
) -> UiNode {
    UiNode {
        style: Style::default(),
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Text(TextSpec {
            text: label.into(),
            font_family,
            font_size_px: size_px,
            bold,
            color,
        }),
    }
}

pub(super) fn text_node(
    label: impl Into<String>,
    _theme: &ThemeConfig,
    size_px: f32,
    bold: bool,
    color: Rgba,
) -> UiNode {
    text_node_with_family(label, UI_FONT_FAMILY.to_string(), size_px, bold, color)
}

pub(super) fn mono_text_node(
    label: impl Into<String>,
    theme: &ThemeConfig,
    size_px: f32,
    bold: bool,
    color: Rgba,
) -> UiNode {
    text_node_with_family(label, theme.font.clone(), size_px, bold, color)
}

pub(super) fn icon_node(glyph: &str, theme: &ThemeConfig, size_px: f32, color: Rgba) -> UiNode {
    UiNode {
        style: Style::default(),
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Icon(TextSpec {
            text: glyph.to_string(),
            font_family: theme.font.clone(),
            font_size_px: size_px,
            bold: false,
            color,
        }),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn theme_swatch_card(
    preset: ThemePreset,
    label: &str,
    active_theme: &ThemeConfig,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let preview = ThemeConfig::from_preset(preset);
    let active = active_theme.preset == preset;
    let action = SettingsAction::SetThemePreset(preset);
    let is_hovered = is_action_hovered(hovered, &action);
    let hit_id = alloc_hit(next_hit_id, hits, action);

    let (border_width, border_color, fill) = if active {
        (2.0 * s, active_theme.highlight, fade_rgba(active_theme.highlight, 0.12))
    } else if is_hovered {
        (border_w, active_theme.highlight, fade_rgba(active_theme.accent, 0.35))
    } else {
        (border_w, active_theme.accent, fade_rgba(active_theme.background, 0.7))
    };

    let mini_window_accent = UiNode {
        style: Style {
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(3.0 * s),
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            preview.highlight,
            2.0 * s,
            0.0,
            zero_rgba(),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };

    let mini_window = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(0.72),
                height: Dimension::length(28.0 * s),
            },
            padding: uniform_padding(4.0 * s),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            preview.surface,
            4.0 * s,
            0.0,
            zero_rgba(),
        )),
        hit_id: None,
        content: UiContent::Container(vec![mini_window_accent]),
    };

    let mini_bar_dot = UiNode {
        style: Style {
            size: Size {
                width: Dimension::length(4.0 * s),
                height: Dimension::length(4.0 * s),
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            preview.highlight,
            999.0 * s,
            0.0,
            zero_rgba(),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };

    let mini_bar = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(9.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(4.0 * s),
                right: LengthPercentage::length(4.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            preview.surface,
            3.0 * s,
            0.0,
            zero_rgba(),
        )),
        hit_id: None,
        content: UiContent::Container(vec![mini_bar_dot]),
    };

    let preview_banner = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            align_items: AlignItems::FLEX_START,
            justify_content: JustifyContent::SPACE_BETWEEN,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(58.0 * s),
            },
            padding: uniform_padding(6.0 * s),
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            preview.background,
            7.0 * s,
            border_w,
            preview.accent,
        )),
        hit_id: None,
        content: UiContent::Container(vec![mini_window, mini_bar]),
    };

    let label_color = if active { active_theme.text } else { active_theme.secondary_text };
    let mut footer_children = vec![text_node(label, active_theme, 12.0 * s, active, label_color)];
    if active {
        footer_children.push(text_node(
            "Active",
            active_theme,
            10.5 * s,
            true,
            fade_rgba(active_theme.highlight, 0.8),
        ));
    }
    let footer_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(footer_children),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            min_size: Size {
                width: LengthPercentageAuto::length(0.0),
                height: LengthPercentageAuto::auto(),
            },
            box_sizing: BoxSizing::BorderBox,
            padding: uniform_padding(10.0 * s),
            border: uniform_padding(border_width),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(8.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fill,
            10.0 * s,
            border_width,
            border_color,
        )),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![preview_banner, footer_row]),
    }
}

pub(super) fn setting_header(
    theme: &ThemeConfig,
    title: &str,
    subtitle: Option<&str>,
    s: f32,
) -> UiNode {
    let mut children = vec![text_node(title, theme, 13.0 * s, true, theme.text)];
    if let Some(sub) = subtitle {
        children.push(text_node(sub, theme, 11.0 * s, false, theme.muted));
    }
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(3.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(children),
    }
}

pub(super) fn row_with_control(
    theme: &ThemeConfig,
    title: &str,
    subtitle: Option<&str>,
    control: UiNode,
    s: f32,
) -> UiNode {
    let header = setting_header(theme, title, subtitle, s);
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(16.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            UiNode {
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
                content: UiContent::Container(vec![header]),
            },
            control,
        ]),
    }
}

pub(super) fn hairline_divider(theme: &ThemeConfig, s: f32) -> UiNode {
    UiNode {
        style: Style {
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length((1.0 * s).max(1.0)),
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.text, 0.07),
            0.0,
            0.0,
            zero_rgba(),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    }
}

pub(super) fn grouped_card(
    theme: &ThemeConfig,
    rows: Vec<UiNode>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let mut children = Vec::with_capacity(rows.len().saturating_mul(2));
    for (idx, row) in rows.into_iter().enumerate() {
        if idx > 0 {
            children.push(hairline_divider(theme, s));
        }
        children.push(row);
    }
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            12.0 * s,
            border_w,
            fade_rgba(theme.text, 0.08),
        )),
        hit_id: None,
        content: UiContent::Container(children),
    }
}

pub(super) fn card_row(children: Vec<UiNode>, s: f32) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            padding: taffy::Rect {
                left: LengthPercentage::length(16.0 * s),
                right: LengthPercentage::length(16.0 * s),
                top: LengthPercentage::length(11.0 * s),
                bottom: LengthPercentage::length(11.0 * s),
            },
            gap: Size {
                width: LengthPercentage::length(12.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(children),
    }
}

pub(super) fn icon_badge(
    glyph: &str,
    theme: &ThemeConfig,
    accent_tinted: bool,
    s: f32,
    border_w: f32,
) -> UiNode {
    let (fill, border_color, icon_color) = if accent_tinted {
        (fade_rgba(theme.highlight, 0.14), fade_rgba(theme.highlight, 0.35), theme.highlight)
    } else {
        (fade_rgba(theme.text, 0.05), fade_rgba(theme.text, 0.08), theme.secondary_text)
    };
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(30.0 * s),
                height: Dimension::length(30.0 * s),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 8.0 * s, border_w, border_color)),
        hit_id: None,
        content: UiContent::Container(vec![icon_node(glyph, theme, 15.0 * s, icon_color)]),
    }
}

pub(super) fn growing_column(children: Vec<UiNode>, gap_px: f32) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            min_size: Size {
                width: LengthPercentageAuto::length(0.0),
                height: LengthPercentageAuto::auto(),
            },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(gap_px),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(children),
    }
}

pub(super) fn icon_leading(badge: UiNode, body: UiNode, s: f32) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            min_size: Size {
                width: LengthPercentageAuto::length(0.0),
                height: LengthPercentageAuto::auto(),
            },
            gap: Size {
                width: LengthPercentage::length(12.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![badge, body]),
    }
}

pub(super) fn section_header_row(
    theme: &ThemeConfig,
    title: &str,
    trailing: Option<UiNode>,
    s: f32,
) -> UiNode {
    let mut children = vec![text_node(title, theme, 12.0 * s, true, theme.secondary_text)];
    if let Some(node) = trailing {
        children.push(node);
    }
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            padding: taffy::Rect {
                left: LengthPercentage::length(4.0 * s),
                right: LengthPercentage::length(4.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::length(2.0 * s),
            },
            gap: Size {
                width: LengthPercentage::length(12.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(children),
    }
}

pub(super) fn section_group(header: UiNode, card: UiNode, s: f32) -> UiNode {
    UiNode {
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
        content: UiContent::Container(vec![header, card]),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn copyable_text_button(
    theme: &ThemeConfig,
    display_value: &str,
    copy_value: String,
    mono_value: bool,
    bold: bool,
    size_px: f32,
    hovered: Option<&HoverTarget>,
    s: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let action = SettingsAction::CopyToClipboard(copy_value);
    let is_hovered = is_action_hovered(hovered, &action);
    let hit_id = alloc_hit(next_hit_id, hits, action);

    let text_color = if is_hovered { theme.highlight } else { theme.text };
    let icon_color = if is_hovered { theme.highlight } else { theme.muted };
    let fill = if is_hovered { fade_rgba(theme.text, 0.06) } else { zero_rgba() };

    let mut val_node = if mono_value {
        mono_text_node(display_value, theme, size_px, bold, text_color)
    } else {
        text_node(display_value, theme, size_px, bold, text_color)
    };
    val_node.style.flex_shrink = 1.0;
    val_node.style.min_size = Size {
        width: LengthPercentageAuto::length(0.0),
        height: LengthPercentageAuto::auto(),
    };

    let mut copy_icon = icon_node("\u{f018f}", theme, 12.0 * s, icon_color);
    copy_icon.style.flex_shrink = 0.0;

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 1.0,
            min_size: Size {
                width: LengthPercentageAuto::length(0.0),
                height: LengthPercentageAuto::auto(),
            },
            box_sizing: BoxSizing::BorderBox,
            padding: taffy::Rect {
                left: LengthPercentage::length(6.0 * s),
                right: LengthPercentage::length(6.0 * s),
                top: LengthPercentage::length(3.0 * s),
                bottom: LengthPercentage::length(3.0 * s),
            },
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 6.0 * s, 0.0, zero_rgba())),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![val_node, copy_icon]),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn kv_row(
    theme: &ThemeConfig,
    label: &str,
    value: &str,
    copy_value: Option<&str>,
    mono_value: bool,
    hovered: Option<&HoverTarget>,
    s: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let mut key_node = text_node(label, theme, 12.5 * s, false, theme.secondary_text);
    key_node.style.flex_shrink = 0.0;

    let copy_str = copy_value.unwrap_or(value).trim();
    let val_node = if !copy_str.is_empty() {
        copyable_text_button(
            theme,
            value,
            copy_str.to_string(),
            mono_value,
            false,
            12.5 * s,
            hovered,
            s,
            next_hit_id,
            hits,
        )
    } else {
        let mut node = if mono_value {
            mono_text_node(value, theme, 12.5 * s, false, theme.text)
        } else {
            text_node(value, theme, 12.5 * s, false, theme.text)
        };
        node.style.flex_shrink = 1.0;
        node.style.min_size = Size {
            width: LengthPercentageAuto::length(0.0),
            height: LengthPercentageAuto::auto(),
        };
        node
    };

    card_row(vec![key_node, val_node], s)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn ghost_button(
    theme: &ThemeConfig,
    label: &str,
    danger: bool,
    action: Option<SettingsAction>,
    hovered: Option<&HoverTarget>,
    s: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let is_hovered = action
        .as_ref()
        .is_some_and(|act| is_action_hovered(hovered, act));
    let hit_id = action.map(|act| alloc_hit(next_hit_id, hits, act));

    let text_color = if danger {
        theme.danger
    } else if is_hovered {
        theme.text
    } else {
        theme.secondary_text
    };
    let fill = if is_hovered {
        if danger {
            fade_rgba(theme.danger, 0.14)
        } else {
            fade_rgba(theme.text, 0.07)
        }
    } else {
        zero_rgba()
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(26.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(10.0 * s),
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 6.0 * s, 0.0, zero_rgba())),
        hit_id,
        content: UiContent::Container(vec![text_node(label, theme, 11.5 * s, false, text_color)]),
    }
}

pub(super) fn status_pill(
    _theme: &ThemeConfig,
    label: &str,
    text_color: Rgba,
    fill: Rgba,
    border_color: Rgba,
    s: f32,
    border_w: f32,
) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            padding: taffy::Rect {
                left: LengthPercentage::length(9.0 * s),
                right: LengthPercentage::length(9.0 * s),
                top: LengthPercentage::length(3.0 * s),
                bottom: LengthPercentage::length(3.0 * s),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fill,
            999.0 * s,
            border_w,
            border_color,
        )),
        hit_id: None,
        content: UiContent::Container(vec![text_node(label, _theme, 11.0 * s, true, text_color)]),
    }
}

pub(super) fn keycaps_badge(theme: &ThemeConfig, combo: &str, s: f32, border_w: f32) -> UiNode {
    let mut tokens: Vec<&str> = combo
        .split('+')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.is_empty() {
        tokens.push(combo);
    }

    let mut children = Vec::with_capacity(tokens.len().saturating_mul(2));
    for (idx, token) in tokens.into_iter().enumerate() {
        if idx > 0 {
            children.push(text_node("+", theme, 10.0 * s, false, theme.muted));
        }
        children.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                flex_shrink: 0.0,
                box_sizing: BoxSizing::BorderBox,
                padding: taffy::Rect {
                    left: LengthPercentage::length(7.0 * s),
                    right: LengthPercentage::length(7.0 * s),
                    top: LengthPercentage::length(3.0 * s),
                    bottom: LengthPercentage::length(3.0 * s),
                },
                border: uniform_padding(border_w),
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                theme.background,
                6.0 * s,
                border_w,
                fade_rgba(theme.text, 0.14),
            )),
            hit_id: None,
            content: UiContent::Container(vec![mono_text_node(
                token,
                theme,
                11.0 * s,
                true,
                theme.text,
            )]),
        });
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            gap: Size {
                width: LengthPercentage::length(4.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(children),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn segmented_pills_opt(
    theme: &ThemeConfig,
    options: &[(&str, bool, Option<SettingsAction>)],
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let pills: Vec<UiNode> = options
        .iter()
        .map(|(label, active, action)| {
            let (is_hovered, hit_id) = match action {
                Some(act) => (
                    is_action_hovered(hovered, act),
                    Some(alloc_hit(next_hit_id, hits, act.clone())),
                ),
                None => (false, None),
            };
            let (fill, text_color) = if action.is_none() {
                if *active {
                    (fade_rgba(theme.highlight, 0.16), theme.muted)
                } else {
                    (zero_rgba(), theme.muted)
                }
            } else if *active {
                (fade_rgba(theme.highlight, 0.28), theme.text)
            } else if is_hovered {
                (fade_rgba(theme.text, 0.06), theme.text)
            } else {
                (zero_rgba(), theme.secondary_text)
            };

            UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    justify_content: JustifyContent::CENTER,
                    flex_shrink: 0.0,
                    box_sizing: BoxSizing::BorderBox,
                    size: Size {
                        width: Dimension::auto(),
                        height: Dimension::length(26.0 * s),
                    },
                    padding: taffy::Rect {
                        left: LengthPercentage::length(11.0 * s),
                        right: LengthPercentage::length(11.0 * s),
                        top: LengthPercentage::ZERO,
                        bottom: LengthPercentage::ZERO,
                    },
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    fill,
                    6.0 * s,
                    0.0,
                    zero_rgba(),
                )),
                hit_id,
                content: UiContent::Container(vec![text_node(
                    *label,
                    theme,
                    11.5 * s,
                    *active,
                    text_color,
                )]),
            }
        })
        .collect();

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            padding: uniform_padding(3.0 * s),
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::length(2.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.background,
            8.0 * s,
            border_w,
            fade_rgba(theme.text, 0.08),
        )),
        hit_id: None,
        content: UiContent::Container(pills),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn segmented_pills(
    theme: &ThemeConfig,
    options: &[(&str, bool, SettingsAction)],
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let opt_options: Vec<(&str, bool, Option<SettingsAction>)> = options
        .iter()
        .map(|(label, active, action)| (*label, *active, Some(action.clone())))
        .collect();
    segmented_pills_opt(theme, &opt_options, hovered, s, border_w, next_hit_id, hits)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn pill_button(
    theme: &ThemeConfig,
    label: &str,
    active: bool,
    action: Option<SettingsAction>,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let is_hovered = action
        .as_ref()
        .is_some_and(|act| is_action_hovered(hovered, act));
    let hit_id = action.map(|act| alloc_hit(next_hit_id, hits, act));

    let (fill, border_color, text_color) = if active {
        (fade_rgba(theme.highlight, 0.22), theme.highlight, theme.text)
    } else if is_hovered {
        (fade_rgba(theme.accent, 0.65), theme.highlight, theme.text)
    } else {
        (theme.background, theme.accent, theme.secondary_text)
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(30.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(12.0 * s),
                right: LengthPercentage::length(12.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 8.0 * s, border_w, border_color)),
        hit_id,
        content: UiContent::Container(vec![text_node(label, theme, 11.5 * s, active, text_color)]),
    }
}

/// Single-line settings row with a rounded dropdown select button (`current_value ▾`) on the right.
/// Registers `options` under `id` in `dropdowns` so `SettingsView::layout` can render the floating
/// popover when `open_dropdown == Some(id)`.
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)] // Used by page builders in Phases 3 & 4.
pub(super) fn select_row(
    title: &str,
    subtitle: Option<&str>,
    current_value: &str,
    dropdown_id: DropdownId,
    options: Vec<DropdownOption>,
    open_dropdown: Option<DropdownId>,
    hovered: Option<&HoverTarget>,
    theme: &ThemeConfig,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
    dropdowns: &mut DropdownRegistry,
) -> UiNode {
    dropdowns.insert(dropdown_id, options);
    let action = SettingsAction::ToggleDropdown(dropdown_id);
    let is_open = open_dropdown == Some(dropdown_id);
    let is_hovered = is_action_hovered(hovered, &action);
    let hit_id = alloc_hit(next_hit_id, hits, action);

    let border_color =
        if is_open || is_hovered { theme.highlight } else { fade_rgba(theme.text, 0.12) };
    let chevron = if is_open { "\u{f0143}" } else { "\u{f0140}" };
    let chevron_color = if is_open || is_hovered { theme.highlight } else { theme.secondary_text };

    let mut label_node = text_node(current_value, theme, 12.0 * s, false, theme.text);
    label_node.style.flex_shrink = 1.0;
    label_node.style.min_size = Size {
        width: LengthPercentageAuto::length(0.0),
        height: LengthPercentageAuto::auto(),
    };
    label_node.style.max_size = Size {
        width: LengthPercentageAuto::length((210.0 * s - 2.0 * border_w).max(60.0 * s)),
        height: LengthPercentageAuto::auto(),
    };

    let mut chevron_node = icon_node(chevron, theme, 14.0 * s, chevron_color);
    chevron_node.style.flex_shrink = 0.0;

    let trigger = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(32.0 * s),
            },
            min_size: Size {
                width: LengthPercentageAuto::length(140.0 * s),
                height: LengthPercentageAuto::auto(),
            },
            max_size: Size {
                width: LengthPercentageAuto::length(260.0 * s),
                height: LengthPercentageAuto::auto(),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(12.0 * s),
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.background,
            8.0 * s,
            border_w,
            border_color,
        )),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![label_node, chevron_node]),
    };

    card_row(vec![row_with_control(theme, title, subtitle, trigger, s)], s)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_dropdown_popover_shell(
    theme: &ThemeConfig,
    menu_x: f32,
    menu_y: f32,
    menu_w: f32,
    menu_h: f32,
    w: f32,
    h: f32,
    s: f32,
    border_w: f32,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    hits.insert(HIT_DROPDOWN_BACKDROP, SettingsAction::CloseDropdown);
    let list_slot = UiNode {
        style: Style {
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            min_size: Size {
                width: LengthPercentageAuto::length(0.0),
                height: LengthPercentageAuto::length(0.0),
            },
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: Some(HIT_DROPDOWN_LIST_SLOT),
        content: UiContent::Container(Vec::new()),
    };

    let card = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            position: taffy::Position::Absolute,
            inset: taffy::Rect {
                left: LengthPercentageAuto::length(menu_x),
                top: LengthPercentageAuto::length(menu_y),
                right: LengthPercentageAuto::auto(),
                bottom: LengthPercentageAuto::auto(),
            },
            size: Size {
                width: Dimension::length(menu_w),
                height: Dimension::length(menu_h),
            },
            padding: uniform_padding(6.0 * s),
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(RoundedRectStyle {
            fill: theme.surface,
            radius: 10.0 * s,
            border_width: border_w,
            border_color: fade_rgba(theme.text, 0.14),
            shadow_radius: 14.0 * s,
            shadow_offset_y: 4.0 * s,
            shadow_color: Rgba::new(0, 0, 0, 110),
        }),
        hit_id: Some(HIT_DROPDOWN_CARD),
        content: UiContent::Container(vec![list_slot]),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            size: Size { width: Dimension::length(w), height: Dimension::length(h) },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: Some(HIT_DROPDOWN_BACKDROP),
        content: UiContent::Container(vec![card]),
    }
}

pub(super) fn build_dropdown_option_rows(
    theme: &ThemeConfig,
    options: &[DropdownOption],
    list_width: f32,
    hovered: Option<&HoverTarget>,
    s: f32,
    _border_w: f32,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let mut next_hit_id = FIRST_DROPDOWN_HIT_ID;
    let row_pad_x = 10.0 * s;
    let gap_x = 8.0 * s;
    let check_slot_w = 16.0 * s;
    let has_app_icons = options
        .iter()
        .any(|opt| matches!(opt.action, SettingsAction::AddAutostartFromApp { .. }));
    let icon_slot_w = if has_app_icons { 22.0 * s } else { 0.0 };
    let icon_extra_w = if has_app_icons { icon_slot_w + gap_x } else { 0.0 };
    let text_max_w =
        (list_width - 2.0 * row_pad_x - gap_x - check_slot_w - icon_extra_w).max(40.0 * s);

    let rows: Vec<UiNode> = options
        .iter()
        .enumerate()
        .map(|(idx, opt)| {
            let is_hovered = is_action_hovered(hovered, &opt.action);
            let hit_id = alloc_hit(&mut next_hit_id, hits, opt.action.clone());
            let bg_fill = if opt.selected {
                fade_rgba(theme.highlight, 0.20)
            } else if is_hovered {
                fade_rgba(theme.text, 0.08)
            } else {
                zero_rgba()
            };
            let label_color =
                if opt.selected || is_hovered { theme.text } else { theme.secondary_text };

            let mut label_node = text_node(&opt.label, theme, 12.0 * s, opt.selected, label_color);
            label_node.style.max_size = Size {
                width: LengthPercentageAuto::length(text_max_w),
                height: LengthPercentageAuto::auto(),
            };

            let text_col_children = if let Some(sub) = opt.subtitle.as_deref() {
                let mut sub_node = text_node(sub, theme, 10.5 * s, false, theme.muted);
                sub_node.style.max_size = Size {
                    width: LengthPercentageAuto::length(text_max_w),
                    height: LengthPercentageAuto::auto(),
                };
                vec![label_node, sub_node]
            } else {
                vec![label_node]
            };

            let text_col = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Column,
                    flex_grow: 1.0,
                    flex_basis: Dimension::length(0.0),
                    min_size: Size {
                        width: LengthPercentageAuto::length(0.0),
                        height: LengthPercentageAuto::auto(),
                    },
                    gap: Size {
                        width: LengthPercentage::ZERO,
                        height: LengthPercentage::length(2.0 * s),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(text_col_children),
            };

            let check_slot = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    justify_content: JustifyContent::CENTER,
                    flex_shrink: 0.0,
                    size: Size {
                        width: Dimension::length(check_slot_w),
                        height: Dimension::length(16.0 * s),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(if opt.selected {
                    vec![icon_node("\u{f012c}", theme, 13.0 * s, theme.highlight)]
                } else {
                    Vec::new()
                }),
            };

            let mut row_children = Vec::with_capacity(if has_app_icons { 3 } else { 2 });
            if has_app_icons {
                row_children.push(UiNode {
                    style: Style {
                        flex_shrink: 0.0,
                        size: Size {
                            width: Dimension::length(icon_slot_w),
                            height: Dimension::length(icon_slot_w),
                        },
                        ..Default::default()
                    },
                    background: UiBackground::None,
                    hit_id: Some(HitId(FIRST_DROPDOWN_ICON_HIT_ID + idx as u64)),
                    content: UiContent::Container(Vec::new()),
                });
            }
            row_children.push(text_col);
            row_children.push(check_slot);

            let row_h = if opt.subtitle.is_some() { 44.0 * s } else { 34.0 * s };
            UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    justify_content: JustifyContent::SPACE_BETWEEN,
                    box_sizing: BoxSizing::BorderBox,
                    flex_shrink: 0.0,
                    size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                    min_size: Size {
                        width: LengthPercentageAuto::auto(),
                        height: LengthPercentageAuto::length(row_h),
                    },
                    padding: taffy::Rect {
                        left: LengthPercentage::length(row_pad_x),
                        right: LengthPercentage::length(row_pad_x),
                        top: LengthPercentage::length(5.0 * s),
                        bottom: LengthPercentage::length(5.0 * s),
                    },
                    gap: Size {
                        width: LengthPercentage::length(gap_x),
                        height: LengthPercentage::ZERO,
                    },
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    bg_fill,
                    6.0 * s,
                    0.0,
                    zero_rgba(),
                )),
                hit_id: Some(hit_id),
                content: UiContent::Container(row_children),
            }
        })
        .collect();

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            size: Size {
                width: Dimension::length(list_width),
                height: Dimension::auto(),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(rows),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn toggle_switch_opt(
    theme: &ThemeConfig,
    enabled: bool,
    action: Option<SettingsAction>,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let (hit_id, track_fill, border_color, knob_color) = if let Some(act) = action {
        let is_hovered = is_action_hovered(hovered, &act);
        let hit_id = alloc_hit(next_hit_id, hits, act);
        let track_fill = if enabled { theme.highlight } else { theme.background };
        let border_color = if is_hovered || enabled { theme.highlight } else { theme.accent };
        let knob_color = if enabled { theme.background } else { theme.text };
        (Some(hit_id), track_fill, border_color, knob_color)
    } else {
        (
            None,
            if enabled {
                fade_rgba(theme.highlight, 0.45)
            } else {
                fade_rgba(theme.background, 0.6)
            },
            fade_rgba(theme.accent, 0.45),
            fade_rgba(if enabled { theme.background } else { theme.text }, 0.55),
        )
    };

    let knob = UiNode {
        style: Style {
            size: Size {
                width: Dimension::length(16.0 * s),
                height: Dimension::length(16.0 * s),
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            knob_color,
            999.0 * s,
            0.0,
            zero_rgba(),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: if enabled {
                JustifyContent::FLEX_END
            } else {
                JustifyContent::FLEX_START
            },
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(40.0 * s),
                height: Dimension::length(22.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(3.0 * s),
                right: LengthPercentage::length(3.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            track_fill,
            999.0 * s,
            border_w,
            border_color,
        )),
        hit_id,
        content: UiContent::Container(vec![knob]),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn toggle_switch(
    theme: &ThemeConfig,
    enabled: bool,
    action: SettingsAction,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    toggle_switch_opt(theme, enabled, Some(action), hovered, s, border_w, next_hit_id, hits)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn slider_block(
    theme: &ThemeConfig,
    title: &str,
    subtitle: Option<&str>,
    value_label: String,
    slider: SettingsSlider,
    ratio: f32,
    hovered: Option<&HoverTarget>,
    s: f32,
    border_w: f32,
) -> UiNode {
    let clamped = if ratio.is_finite() { ratio.clamp(0.0, 1.0) } else { 0.0 };
    let is_hovered = is_slider_hovered(hovered, slider);

    let top_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(12.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            setting_header(theme, title, subtitle, s),
            UiNode {
                style: Style {
                    box_sizing: BoxSizing::BorderBox,
                    flex_shrink: 0.0,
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
                    theme.background,
                    6.0 * s,
                    border_w,
                    theme.accent,
                )),
                hit_id: None,
                content: UiContent::Container(vec![mono_text_node(
                    value_label,
                    theme,
                    11.5 * s,
                    true,
                    theme.highlight,
                )]),
            },
        ]),
    };

    let thumb_d = 14.0 * s;
    let thumb = UiNode {
        style: Style {
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(thumb_d),
                height: Dimension::length(thumb_d),
            },
            border: uniform_padding(2.0 * s),
            margin: taffy::Rect {
                left: LengthPercentageAuto::length(-thumb_d * clamped),
                right: LengthPercentageAuto::ZERO,
                top: LengthPercentageAuto::ZERO,
                bottom: LengthPercentageAuto::ZERO,
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.text,
            999.0 * s,
            2.0 * s,
            theme.highlight,
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };

    let fill_node = UiNode {
        style: Style {
            size: Size {
                width: Dimension::percent(clamped),
                height: Dimension::percent(1.0),
            },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.highlight,
            999.0 * s,
            0.0,
            zero_rgba(),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };

    let track_fill =
        if is_hovered { fade_rgba(theme.text, 0.18) } else { fade_rgba(theme.text, 0.12) };
    let visual_track = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::FLEX_START,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(5.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            track_fill,
            999.0 * s,
            0.0,
            zero_rgba(),
        )),
        hit_id: None,
        content: UiContent::Container(vec![fill_node, thumb]),
    };

    let track = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(22.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: Some(slider.hit_id()),
        content: UiContent::Container(vec![visual_track]),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(10.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![top_row, track]),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_wifi_password_modal(
    theme: &ThemeConfig,
    ssid: &str,
    input: &TextInput,
    show_password: bool,
    error: Option<&str>,
    hovered: Option<&HoverTarget>,
    w: f32,
    h: f32,
    s: f32,
    border_w: f32,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    hits.insert(HIT_MODAL_BACKDROP, SettingsAction::CancelModal);
    let mut next_hit_id = FIRST_MODAL_HIT_ID;

    let input_box = modal_single_input_box(theme, input, "", !show_password, true, s);

    let toggle_btn = pill_button(
        theme,
        if show_password { "Hide" } else { "Show" },
        show_password,
        Some(SettingsAction::ToggleShowPassword),
        hovered,
        s,
        border_w,
        &mut next_hit_id,
        hits,
    );

    let input_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![input_box, toggle_btn]),
    };

    let cancel_btn = pill_button(
        theme,
        "Cancel",
        false,
        Some(SettingsAction::CancelModal),
        hovered,
        s,
        border_w,
        &mut next_hit_id,
        hits,
    );
    let connect_btn = pill_button(
        theme,
        "Connect",
        true,
        Some(SettingsAction::SubmitWifiPassword),
        hovered,
        s,
        border_w,
        &mut next_hit_id,
        hits,
    );
    let footer_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::FLEX_END,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![cancel_btn, connect_btn]),
    };

    let mut card_children = vec![
        setting_header(
            theme,
            &format!("Connect to \"{ssid}\""),
            Some("Enter the Wi-Fi passphrase"),
            s,
        ),
        input_row,
    ];
    if let Some(err) = error {
        card_children.push(text_node(err, theme, 11.5 * s, false, theme.danger));
    }
    card_children.push(footer_row);

    let card = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(420.0 * s),
                height: Dimension::auto(),
            },
            padding: uniform_padding(20.0 * s),
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(12.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            14.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: Some(HIT_MODAL_CARD),
        content: UiContent::Container(card_children),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            size: Size { width: Dimension::length(w), height: Dimension::length(h) },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(Rgba::rgb(0x07, 0x0A, 0x10), 0.62),
            0.0,
            0.0,
            zero_rgba(),
        )),
        hit_id: Some(HIT_MODAL_BACKDROP),
        content: UiContent::Container(vec![card]),
    }
}

fn passkey_badge(theme: &ThemeConfig, text: impl Into<String>, s: f32, border_w: f32) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            padding: taffy::Rect {
                left: LengthPercentage::length(16.0 * s),
                right: LengthPercentage::length(16.0 * s),
                top: LengthPercentage::length(12.0 * s),
                bottom: LengthPercentage::length(12.0 * s),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.background,
            10.0 * s,
            border_w,
            theme.highlight,
        )),
        hit_id: None,
        content: UiContent::Container(vec![mono_text_node(
            text.into(),
            theme,
            26.0 * s,
            true,
            theme.highlight,
        )]),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_bluetooth_pairing_modal(
    theme: &ThemeConfig,
    prompt: &BluetoothPairingPrompt,
    input: &TextInput,
    error: Option<&str>,
    hovered: Option<&HoverTarget>,
    w: f32,
    h: f32,
    s: f32,
    border_w: f32,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    let request_id = prompt.request_id;
    hits.insert(HIT_MODAL_BACKDROP, SettingsAction::CancelBluetoothPairing(request_id));
    let mut next_hit_id = FIRST_MODAL_HIT_ID;

    let mut card_children =
        vec![setting_header(theme, "Bluetooth Pairing", Some(prompt.device_name.as_str()), s)];

    let footer_buttons = match prompt.kind {
        BluetoothPairingKind::ConfirmPasskey(code) => {
            card_children.push(passkey_badge(theme, format_passkey(code), s, border_w));
            card_children.push(text_node(
                "Does this code match the device?",
                theme,
                12.0 * s,
                false,
                theme.secondary_text,
            ));

            let cancel_btn = pill_button(
                theme,
                "Cancel",
                false,
                Some(SettingsAction::CancelBluetoothPairing(request_id)),
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );
            let confirm_btn = pill_button(
                theme,
                "Confirm",
                true,
                Some(SettingsAction::ConfirmBluetoothPairing { request_id, pin: None }),
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );
            vec![cancel_btn, confirm_btn]
        }
        BluetoothPairingKind::DisplayPasskey { .. } | BluetoothPairingKind::DisplayPinCode(_) => {
            let (code_text, hint_text, entered_digits) = match &prompt.kind {
                BluetoothPairingKind::DisplayPasskey { passkey, entered } => (
                    format_passkey(*passkey),
                    "Enter this code on the device",
                    (*entered > 0).then(|| (*entered).min(6)),
                ),
                BluetoothPairingKind::DisplayPinCode(pin) => {
                    (pin.clone(), "Enter this PIN on the device", None)
                }
                _ => unreachable!(),
            };
            card_children.push(passkey_badge(theme, code_text, s, border_w));
            card_children.push(text_node(hint_text, theme, 12.0 * s, false, theme.secondary_text));
            if let Some(count) = entered_digits {
                card_children.push(text_node(
                    format!("{count} of 6 digits entered"),
                    theme,
                    11.5 * s,
                    false,
                    theme.secondary_text,
                ));
            }

            let dismiss_btn = pill_button(
                theme,
                "Dismiss",
                true,
                Some(SettingsAction::CancelBluetoothPairing(request_id)),
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );
            vec![dismiss_btn]
        }
        BluetoothPairingKind::RequestPinCode | BluetoothPairingKind::RequestPasskey => {
            let hint = if matches!(prompt.kind, BluetoothPairingKind::RequestPasskey) {
                "Enter the 6-digit numeric passkey"
            } else {
                "Enter the PIN code for this device"
            };
            card_children.push(text_node(hint, theme, 12.0 * s, false, theme.secondary_text));

            let input_box = modal_single_input_box(theme, input, "", false, false, s);
            card_children.push(input_box);

            let trimmed = input.text().trim();
            let valid = if matches!(prompt.kind, BluetoothPairingKind::RequestPasskey) {
                trimmed
                    .parse::<u32>()
                    .ok()
                    .filter(|&n| n <= 999_999)
                    .is_some()
            } else {
                !trimmed.is_empty()
            };
            let pair_action = valid.then(|| SettingsAction::ConfirmBluetoothPairing {
                request_id,
                pin: Some(trimmed.to_string()),
            });

            let cancel_btn = pill_button(
                theme,
                "Cancel",
                false,
                Some(SettingsAction::CancelBluetoothPairing(request_id)),
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );
            let pair_btn = pill_button(
                theme,
                "Pair",
                pair_action.is_some(),
                pair_action,
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );
            vec![cancel_btn, pair_btn]
        }
        BluetoothPairingKind::Authorize | BluetoothPairingKind::AuthorizeService { .. } => {
            let prompt_text = match &prompt.kind {
                BluetoothPairingKind::AuthorizeService { uuid } => {
                    format!("Allow this device to use {}?", format_bluetooth_service_uuid(uuid))
                }
                _ => "Allow this device to pair and connect?".to_string(),
            };
            card_children.push(text_node(
                prompt_text,
                theme,
                12.0 * s,
                false,
                theme.secondary_text,
            ));

            let reject_btn = pill_button(
                theme,
                "Reject",
                false,
                Some(SettingsAction::CancelBluetoothPairing(request_id)),
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );
            let allow_btn = pill_button(
                theme,
                "Allow",
                true,
                Some(SettingsAction::ConfirmBluetoothPairing { request_id, pin: None }),
                hovered,
                s,
                border_w,
                &mut next_hit_id,
                hits,
            );
            vec![reject_btn, allow_btn]
        }
    };

    if let Some(err) = error {
        card_children.push(text_node(err, theme, 11.5 * s, false, theme.danger));
    }

    let footer_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::FLEX_END,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(footer_buttons),
    };
    card_children.push(footer_row);

    let card = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(420.0 * s),
                height: Dimension::auto(),
            },
            padding: uniform_padding(20.0 * s),
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(12.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            14.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: Some(HIT_MODAL_CARD),
        content: UiContent::Container(card_children),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            size: Size { width: Dimension::length(w), height: Dimension::length(h) },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(Rgba::rgb(0x07, 0x0A, 0x10), 0.62),
            0.0,
            0.0,
            zero_rgba(),
        )),
        hit_id: Some(HIT_MODAL_BACKDROP),
        content: UiContent::Container(vec![card]),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_shortcut_capture_modal(
    theme: &ThemeConfig,
    old_combo: &str,
    action_label: &str,
    captured: Option<&str>,
    error: Option<&str>,
    hovered: Option<&HoverTarget>,
    w: f32,
    h: f32,
    s: f32,
    border_w: f32,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    hits.insert(HIT_MODAL_BACKDROP, SettingsAction::CancelModal);
    let mut next_hit_id = FIRST_MODAL_HIT_ID;

    let (capture_text, capture_bold, capture_color) = match captured {
        Some(combo) => (combo, true, theme.highlight),
        None => ("Press new key combination...", false, theme.muted),
    };
    let capture_box = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(46.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(14.0 * s),
                right: LengthPercentage::length(14.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.background,
            8.0 * s,
            border_w,
            theme.highlight,
        )),
        hit_id: None,
        content: UiContent::Container(vec![if captured.is_some() {
            mono_text_node(capture_text, theme, 13.0 * s, capture_bold, capture_color)
        } else {
            text_node(capture_text, theme, 13.0 * s, capture_bold, capture_color)
        }]),
    };

    let save_action = captured.map(|new_combo| SettingsAction::RebindShortcut {
        old_combo: old_combo.to_string(),
        new_combo: new_combo.to_string(),
    });
    let cancel_btn = pill_button(
        theme,
        "Cancel",
        false,
        Some(SettingsAction::CancelModal),
        hovered,
        s,
        border_w,
        &mut next_hit_id,
        hits,
    );
    let save_btn = pill_button(
        theme,
        "Save",
        captured.is_some(),
        save_action,
        hovered,
        s,
        border_w,
        &mut next_hit_id,
        hits,
    );
    let footer_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::FLEX_END,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![cancel_btn, save_btn]),
    };

    let mut card_children = vec![
        setting_header(
            theme,
            "Change Shortcut",
            Some(&format!("{action_label} (current: {old_combo})")),
            s,
        ),
        capture_box,
    ];
    if let Some(err) = error {
        card_children.push(text_node(err, theme, 11.5 * s, false, theme.danger));
    }
    card_children.push(footer_row);

    let card = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(420.0 * s),
                height: Dimension::auto(),
            },
            padding: uniform_padding(20.0 * s),
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(12.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            14.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: Some(HIT_MODAL_CARD),
        content: UiContent::Container(card_children),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            size: Size { width: Dimension::length(w), height: Dimension::length(h) },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(Rgba::rgb(0x07, 0x0A, 0x10), 0.62),
            0.0,
            0.0,
            zero_rgba(),
        )),
        hit_id: Some(HIT_MODAL_BACKDROP),
        content: UiContent::Container(vec![card]),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_add_notification_app_modal(
    theme: &ThemeConfig,
    input: &TextInput,
    error: Option<&str>,
    hovered: Option<&HoverTarget>,
    w: f32,
    h: f32,
    s: f32,
    border_w: f32,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    hits.insert(HIT_MODAL_BACKDROP, SettingsAction::CancelModal);
    let mut next_hit_id = FIRST_MODAL_HIT_ID;

    let input_box =
        modal_single_input_box(theme, input, "Application name (e.g. Firefox)", false, false, s);

    let cancel_btn = pill_button(
        theme,
        "Cancel",
        false,
        Some(SettingsAction::CancelModal),
        hovered,
        s,
        border_w,
        &mut next_hit_id,
        hits,
    );
    let add_btn = pill_button(
        theme,
        "Add",
        true,
        Some(SettingsAction::SubmitAddNotificationApp),
        hovered,
        s,
        border_w,
        &mut next_hit_id,
        hits,
    );
    let footer_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::FLEX_END,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![cancel_btn, add_btn]),
    };

    let mut card_children = vec![
        setting_header(
            theme,
            "Add Application Rule",
            Some("Enter the notification application name"),
            s,
        ),
        input_box,
    ];
    if let Some(err) = error {
        card_children.push(text_node(err, theme, 11.5 * s, false, theme.danger));
    }
    card_children.push(footer_row);

    let card = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(420.0 * s),
                height: Dimension::auto(),
            },
            padding: uniform_padding(20.0 * s),
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(12.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            14.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: Some(HIT_MODAL_CARD),
        content: UiContent::Container(card_children),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            size: Size { width: Dimension::length(w), height: Dimension::length(h) },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(Rgba::rgb(0x07, 0x0A, 0x10), 0.62),
            0.0,
            0.0,
            zero_rgba(),
        )),
        hit_id: Some(HIT_MODAL_BACKDROP),
        content: UiContent::Container(vec![card]),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_notification_sound_file_modal(
    theme: &ThemeConfig,
    input: &TextInput,
    error: Option<&str>,
    hovered: Option<&HoverTarget>,
    w: f32,
    h: f32,
    s: f32,
    border_w: f32,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    hits.insert(HIT_MODAL_BACKDROP, SettingsAction::CancelModal);
    let mut next_hit_id = FIRST_MODAL_HIT_ID;

    let input_box = modal_single_input_box(theme, input, "/path/to/sound.ogg", false, false, s);

    let cancel_btn = pill_button(
        theme,
        "Cancel",
        false,
        Some(SettingsAction::CancelModal),
        hovered,
        s,
        border_w,
        &mut next_hit_id,
        hits,
    );
    let save_btn = pill_button(
        theme,
        "Save",
        true,
        Some(SettingsAction::SubmitNotificationSoundFile),
        hovered,
        s,
        border_w,
        &mut next_hit_id,
        hits,
    );
    let footer_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::FLEX_END,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![cancel_btn, save_btn]),
    };

    let mut card_children = vec![
        setting_header(
            theme,
            "Custom Notification Sound",
            Some("Enter the path to an audio file"),
            s,
        ),
        input_box,
    ];
    if let Some(err) = error {
        card_children.push(text_node(err, theme, 11.5 * s, false, theme.danger));
    }
    card_children.push(footer_row);

    let card = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(420.0 * s),
                height: Dimension::auto(),
            },
            padding: uniform_padding(20.0 * s),
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(12.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            14.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: Some(HIT_MODAL_CARD),
        content: UiContent::Container(card_children),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            size: Size { width: Dimension::length(w), height: Dimension::length(h) },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(Rgba::rgb(0x07, 0x0A, 0x10), 0.62),
            0.0,
            0.0,
            zero_rgba(),
        )),
        hit_id: Some(HIT_MODAL_BACKDROP),
        content: UiContent::Container(vec![card]),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_import_vpn_modal(
    theme: &ThemeConfig,
    input: &TextInput,
    kind: VpnImportKind,
    error: Option<&str>,
    hovered: Option<&HoverTarget>,
    w: f32,
    h: f32,
    s: f32,
    border_w: f32,
    hits: &mut HashMap<HitId, SettingsAction>,
) -> UiNode {
    hits.insert(HIT_MODAL_BACKDROP, SettingsAction::CancelModal);
    let mut next_hit_id = FIRST_MODAL_HIT_ID;

    let input_box =
        modal_single_input_box(theme, input, "/path/to/profile.conf or .ovpn", false, false, s);

    let kind_pills = segmented_pills(
        theme,
        &[
            (
                "WireGuard (.conf)",
                kind == VpnImportKind::WireGuard,
                SettingsAction::SetImportVpnKind(VpnImportKind::WireGuard),
            ),
            (
                "OpenVPN (.ovpn)",
                kind == VpnImportKind::OpenVpn,
                SettingsAction::SetImportVpnKind(VpnImportKind::OpenVpn),
            ),
        ],
        hovered,
        s,
        border_w,
        &mut next_hit_id,
        hits,
    );

    let cancel_btn = pill_button(
        theme,
        "Cancel",
        false,
        Some(SettingsAction::CancelModal),
        hovered,
        s,
        border_w,
        &mut next_hit_id,
        hits,
    );
    let import_btn = pill_button(
        theme,
        "Import",
        true,
        Some(SettingsAction::SubmitImportVpn),
        hovered,
        s,
        border_w,
        &mut next_hit_id,
        hits,
    );
    let footer_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::FLEX_END,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![cancel_btn, import_btn]),
    };

    let mut card_children = vec![
        setting_header(
            theme,
            "Import VPN Profile",
            Some("Enter the path to a WireGuard (.conf) or OpenVPN (.ovpn) file"),
            s,
        ),
        input_box,
        kind_pills,
    ];
    if let Some(err) = error {
        card_children.push(text_node(err, theme, 11.5 * s, false, theme.danger));
    }
    card_children.push(footer_row);

    let card = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(420.0 * s),
                height: Dimension::auto(),
            },
            padding: uniform_padding(20.0 * s),
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(12.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            14.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: Some(HIT_MODAL_CARD),
        content: UiContent::Container(card_children),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            size: Size { width: Dimension::length(w), height: Dimension::length(h) },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(Rgba::rgb(0x07, 0x0A, 0x10), 0.62),
            0.0,
            0.0,
            zero_rgba(),
        )),
        hit_id: Some(HIT_MODAL_BACKDROP),
        content: UiContent::Container(vec![card]),
    }
}
