use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    config::{Rgba, ShellConfig, ThemeConfig},
    render::{GlesRenderer, RoundedRectStyle, TextEngine},
    systemd_health::{
        FailedSystemdUnit, SystemdHealthState, SystemdManagerState, SystemdScope, SystemdSeverity,
    },
    ui::layout::{
        compute_layout, fade_rgba, HitId, LayoutOutput, TextSpec, UiBackground, UiContent, UiNode,
    },
};

pub const SYSTEMD_POPUP_LOGICAL_W: u32 = 468;
pub const SYSTEMD_POPUP_MAX_VISIBLE_UNITS: usize = 8;

const AMBER: Rgba = Rgba::rgb(245, 169, 58);

const PAD_LOGICAL: f32 = 12.0;
const SECTION_GAP_LOGICAL: f32 = 8.0;
const HEADER_H_LOGICAL: f32 = 26.0;
const SCOPE_ROW_H_LOGICAL: f32 = 26.0;
const EMPTY_CARD_H_LOGICAL: f32 = 40.0;
const UNIT_ROW_H_LOGICAL: f32 = 46.0;
const UNIT_ROW_GAP_LOGICAL: f32 = 6.0;
const OVERFLOW_H_LOGICAL: f32 = 20.0;
const FOOTER_H_LOGICAL: f32 = 28.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SystemdPopupAction {
    RestartUnit { scope: SystemdScope, unit: String },
    ResetFailedUnit { scope: SystemdScope, unit: String },
    ResetAllFailed,
    ViewLogs { scope: SystemdScope, unit: String },
    OpenSystemMonitor,
}

/// Frosted ClearNavy quick-fix popover displaying systemd health across system and user scopes.
pub struct SystemdPopupView {
    hovered: Option<SystemdPopupAction>,
    last_layout: LayoutOutput,
    hit_actions: HashMap<HitId, SystemdPopupAction>,
}

impl Default for SystemdPopupView {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemdPopupView {
    /// Create a new unhovered [`SystemdPopupView`].
    pub fn new() -> Self {
        Self {
            hovered: None,
            last_layout: LayoutOutput::default(),
            hit_actions: HashMap::new(),
        }
    }

    /// Compute the preferred logical height for `state`, capping visible unit rows at
    /// [`SYSTEMD_POPUP_MAX_VISIBLE_UNITS`].
    pub fn preferred_height(&self, state: &SystemdHealthState) -> u32 {
        let overhead = (PAD_LOGICAL * 2.0 + 2.0)
            + HEADER_H_LOGICAL
            + SCOPE_ROW_H_LOGICAL
            + FOOTER_H_LOGICAL
            + SECTION_GAP_LOGICAL * 3.0;

        let body_h = if state.failed_units.is_empty() {
            EMPTY_CARD_H_LOGICAL
        } else {
            let visible = state
                .failed_units
                .len()
                .min(SYSTEMD_POPUP_MAX_VISIBLE_UNITS);
            let rows_h = visible as f32 * UNIT_ROW_H_LOGICAL
                + visible.saturating_sub(1) as f32 * UNIT_ROW_GAP_LOGICAL;
            let overflow_h = if state.failed_units.len() > SYSTEMD_POPUP_MAX_VISIBLE_UNITS {
                UNIT_ROW_GAP_LOGICAL + OVERFLOW_H_LOGICAL
            } else {
                0.0
            };
            rows_h + overflow_h
        };

        (overhead + body_h).round() as u32
    }

    /// Build the `taffy` layout for `(phys_w, phys_h)` at `scale`.
    pub fn layout(
        &mut self,
        state: &SystemdHealthState,
        config: &ShellConfig,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        text: &mut TextEngine,
    ) -> &LayoutOutput {
        self.hit_actions.clear();

        let theme = &config.theme;
        let s = scale.max(0.5);
        let w = phys_w.max(1.0);
        let h = phys_h.max(1.0);
        let pad = PAD_LOGICAL * s;
        let gap = SECTION_GAP_LOGICAL * s;
        let border_w = (1.0 * s).max(1.0);
        let mut next_hit_id = 1_u64;

        let header = self.build_header(theme, state, &mut next_hit_id, s, border_w);
        let scopes = build_scope_summary_row(theme, state, s, border_w);
        let body = self.build_units_body(theme, state, &mut next_hit_id, s, border_w);
        let footer = self.build_footer(theme, state, &mut next_hit_id, s);

        let root = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                box_sizing: BoxSizing::BorderBox,
                size: Size { width: Dimension::length(w), height: Dimension::length(h) },
                padding: uniform_padding(pad),
                border: uniform_padding(border_w),
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(gap),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                theme.background,
                16.0 * s,
                border_w,
                theme.accent,
            )),
            hit_id: None,
            content: UiContent::Container(vec![header, scopes, body, footer]),
        };

        self.last_layout = compute_layout(&root, w, h, text);
        &self.last_layout
    }

    /// Recompute layout and paint [`SystemdPopupView`] via `renderer`.
    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        state: &SystemdHealthState,
        config: &ShellConfig,
        phys_w: u32,
        phys_h: u32,
        scale: f32,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
    ) {
        if phys_w == 0 || phys_h == 0 {
            return;
        }
        self.layout(state, config, phys_w as f32, phys_h as f32, scale, text);
        self.last_layout.paint(renderer, text);
    }

    /// Update pointer hover state at physical `(phys_x, phys_y)`, returning `true` if changed.
    pub fn on_motion(&mut self, phys_x: f32, phys_y: f32) -> bool {
        let next = self.hit_test(phys_x, phys_y);
        if self.hovered == next {
            return false;
        }
        self.hovered = next;
        true
    }

    /// Clear pointer hover state, returning `true` if a control was previously hovered.
    pub fn clear_hover(&mut self) -> bool {
        self.hovered.take().is_some()
    }

    /// Hit-test interactive controls at physical coordinates `(phys_x, phys_y)`.
    pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<SystemdPopupAction> {
        let id = self.last_layout.hit_test(phys_x, phys_y)?;
        self.hit_actions.get(&id).cloned()
    }

    fn alloc_hit(&mut self, next_hit_id: &mut u64, action: SystemdPopupAction) -> HitId {
        let id = HitId(*next_hit_id);
        *next_hit_id += 1;
        self.hit_actions.insert(id, action);
        id
    }

    fn build_header(
        &mut self,
        theme: &ThemeConfig,
        state: &SystemdHealthState,
        next_hit_id: &mut u64,
        s: f32,
        border_w: f32,
    ) -> UiNode {
        let title_icon = match state.severity() {
            SystemdSeverity::Critical => "\u{f0026} ",
            SystemdSeverity::Degraded => "\u{f0026} ",
            SystemdSeverity::Starting => "\u{f04e6} ",
            SystemdSeverity::Healthy => "",
        };
        let mut children = vec![text_node(
            format!("{title_icon}Systemd Health"),
            theme,
            13.0 * s,
            true,
            theme.text,
        )];

        if state.failed_count() > 0 {
            let hit_id = self.alloc_hit(next_hit_id, SystemdPopupAction::ResetAllFailed);
            let hovered = self.hovered == Some(SystemdPopupAction::ResetAllFailed);
            let (fill, border, fg) = if hovered {
                (fade_rgba(theme.danger, 0.22), fade_rgba(theme.danger, 0.70), theme.text)
            } else {
                (fade_rgba(theme.surface, 0.85), fade_rgba(theme.accent, 0.75), theme.text)
            };
            children.push(UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    justify_content: JustifyContent::CENTER,
                    flex_shrink: 0.0,
                    box_sizing: BoxSizing::BorderBox,
                    size: Size {
                        width: Dimension::auto(),
                        height: Dimension::length(24.0 * s),
                    },
                    padding: taffy::Rect {
                        left: LengthPercentage::length(9.0 * s),
                        right: LengthPercentage::length(9.0 * s),
                        top: LengthPercentage::ZERO,
                        bottom: LengthPercentage::ZERO,
                    },
                    border: uniform_padding(border_w),
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    fill,
                    7.0 * s,
                    border_w,
                    border,
                )),
                hit_id: Some(hit_id),
                content: UiContent::Container(vec![text_node(
                    "Reset all",
                    theme,
                    10.0 * s,
                    true,
                    fg,
                )]),
            });
        }

        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                justify_content: JustifyContent::SPACE_BETWEEN,
                align_items: AlignItems::CENTER,
                flex_shrink: 0.0,
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(HEADER_H_LOGICAL * s),
                },
                padding: taffy::Rect {
                    left: LengthPercentage::length(2.0 * s),
                    right: LengthPercentage::ZERO,
                    top: LengthPercentage::ZERO,
                    bottom: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(children),
        }
    }

    fn build_units_body(
        &mut self,
        theme: &ThemeConfig,
        state: &SystemdHealthState,
        next_hit_id: &mut u64,
        s: f32,
        border_w: f32,
    ) -> UiNode {
        if state.failed_units.is_empty() {
            let msg = if state.severity() == SystemdSeverity::Starting {
                "Boot jobs still in progress."
            } else {
                "All systemd units healthy."
            };
            let msg_color = if state.severity() == SystemdSeverity::Starting {
                theme.highlight
            } else {
                theme.secondary_text
            };
            return UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    justify_content: JustifyContent::CENTER,
                    flex_shrink: 0.0,
                    box_sizing: BoxSizing::BorderBox,
                    size: Size {
                        width: Dimension::percent(1.0),
                        height: Dimension::length(EMPTY_CARD_H_LOGICAL * s),
                    },
                    border: uniform_padding(border_w),
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    theme.surface,
                    10.0 * s,
                    border_w,
                    fade_rgba(theme.accent, 0.75),
                )),
                hit_id: None,
                content: UiContent::Container(vec![text_node(
                    msg,
                    theme,
                    11.0 * s,
                    false,
                    msg_color,
                )]),
            };
        }

        let visible_units = &state.failed_units[..state
            .failed_units
            .len()
            .min(SYSTEMD_POPUP_MAX_VISIBLE_UNITS)];
        let overflow = state
            .failed_units
            .len()
            .saturating_sub(SYSTEMD_POPUP_MAX_VISIBLE_UNITS);
        let mut children = Vec::with_capacity(visible_units.len() + usize::from(overflow > 0));
        for unit in visible_units {
            children.push(self.build_unit_row(theme, unit, next_hit_id, s, border_w));
        }

        if overflow > 0 {
            children.push(UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    justify_content: JustifyContent::CENTER,
                    flex_shrink: 0.0,
                    size: Size {
                        width: Dimension::percent(1.0),
                        height: Dimension::length(OVERFLOW_H_LOGICAL * s),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(vec![text_node(
                    format!("+{overflow} more in System Monitor"),
                    theme,
                    10.0 * s,
                    false,
                    theme.muted,
                )]),
            });
        }

        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                flex_shrink: 0.0,
                size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(UNIT_ROW_GAP_LOGICAL * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(children),
        }
    }

    fn build_unit_row(
        &mut self,
        theme: &ThemeConfig,
        unit: &FailedSystemdUnit,
        next_hit_id: &mut u64,
        s: f32,
        border_w: f32,
    ) -> UiNode {
        let unit_name = truncate_with_ellipsis(&unit.name, 28);
        let subtitle = if !unit.description.trim().is_empty() {
            truncate_with_ellipsis(unit.description.trim(), 38)
        } else if !unit.sub_state.trim().is_empty() {
            format!("failed ({})", truncate_with_ellipsis(unit.sub_state.trim(), 22))
        } else {
            "failed".to_string()
        };
        let scope_badge = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                flex_shrink: 0.0,
                padding: taffy::Rect {
                    left: LengthPercentage::length(5.0 * s),
                    right: LengthPercentage::length(5.0 * s),
                    top: LengthPercentage::length(1.0 * s),
                    bottom: LengthPercentage::length(1.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                fade_rgba(theme.text, 0.08),
                4.0 * s,
                0.0,
                Rgba::new(0, 0, 0, 0),
            )),
            hit_id: None,
            content: UiContent::Container(vec![text_node(
                unit.scope.label().to_ascii_uppercase(),
                theme,
                8.5 * s,
                true,
                theme.secondary_text,
            )]),
        };
        let title_row = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                gap: Size {
                    width: LengthPercentage::length(6.0 * s),
                    height: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![
                text_node(unit_name, theme, 11.0 * s, true, theme.text),
                scope_badge,
            ]),
        };

        let info_col = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                justify_content: JustifyContent::CENTER,
                flex_grow: 1.0,
                flex_basis: Dimension::length(0.0),
                min_size: Size {
                    width: LengthPercentageAuto::length(0.0),
                    height: LengthPercentageAuto::auto(),
                },
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(3.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![
                title_row,
                text_node(subtitle, theme, 9.5 * s, false, theme.secondary_text),
            ]),
        };

        let restart_action =
            SystemdPopupAction::RestartUnit { scope: unit.scope, unit: unit.name.clone() };
        let restart_hovered = self.hovered.as_ref() == Some(&restart_action);
        let restart_hit = self.alloc_hit(next_hit_id, restart_action);
        let restart_btn = build_action_button(
            theme,
            "↻ Restart",
            restart_hit,
            restart_hovered,
            false,
            s,
            border_w,
        );

        let reset_action =
            SystemdPopupAction::ResetFailedUnit { scope: unit.scope, unit: unit.name.clone() };
        let reset_hovered = self.hovered.as_ref() == Some(&reset_action);
        let reset_hit = self.alloc_hit(next_hit_id, reset_action);
        let reset_btn =
            build_action_button(theme, "✕ Reset", reset_hit, reset_hovered, true, s, border_w);

        let logs_action =
            SystemdPopupAction::ViewLogs { scope: unit.scope, unit: unit.name.clone() };
        let logs_hovered = self.hovered.as_ref() == Some(&logs_action);
        let logs_hit = self.alloc_hit(next_hit_id, logs_action);
        let logs_btn =
            build_action_button(theme, "Logs", logs_hit, logs_hovered, false, s, border_w);

        let actions_row = UiNode {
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
            content: UiContent::Container(vec![restart_btn, reset_btn, logs_btn]),
        };

        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::SPACE_BETWEEN,
                flex_shrink: 0.0,
                box_sizing: BoxSizing::BorderBox,
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(UNIT_ROW_H_LOGICAL * s),
                },
                padding: taffy::Rect {
                    left: LengthPercentage::length(8.0 * s),
                    right: LengthPercentage::length(8.0 * s),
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
                theme.surface,
                9.0 * s,
                border_w,
                fade_rgba(theme.accent, 0.75),
            )),
            hit_id: None,
            content: UiContent::Container(vec![info_col, actions_row]),
        }
    }

    fn build_footer(
        &mut self,
        theme: &ThemeConfig,
        state: &SystemdHealthState,
        next_hit_id: &mut u64,
        s: f32,
    ) -> UiNode {
        let hit_id = self.alloc_hit(next_hit_id, SystemdPopupAction::OpenSystemMonitor);
        let hovered = self.hovered == Some(SystemdPopupAction::OpenSystemMonitor);
        let link_fill =
            if hovered { fade_rgba(theme.highlight, 0.14) } else { Rgba::new(0, 0, 0, 0) };
        let link_color = if hovered { theme.text } else { theme.highlight };
        let (hint_text, hint_color) = footer_hint(theme, state, self.hovered.as_ref());

        let link_btn = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                flex_shrink: 0.0,
                padding: taffy::Rect {
                    left: LengthPercentage::length(8.0 * s),
                    right: LengthPercentage::length(6.0 * s),
                    top: LengthPercentage::length(3.0 * s),
                    bottom: LengthPercentage::length(3.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                link_fill,
                6.0 * s,
                0.0,
                Rgba::new(0, 0, 0, 0),
            )),
            hit_id: Some(hit_id),
            content: UiContent::Container(vec![text_node(
                "Open System Monitor →",
                theme,
                10.5 * s,
                true,
                link_color,
            )]),
        };

        let divider = UiNode {
            style: Style {
                flex_shrink: 0.0,
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length((1.0 * s).max(1.0)),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                fade_rgba(theme.accent, 0.35),
                0.0,
                0.0,
                Rgba::new(0, 0, 0, 0),
            )),
            hit_id: None,
            content: UiContent::Container(Vec::new()),
        };

        let row = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::SPACE_BETWEEN,
                flex_grow: 1.0,
                size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                padding: taffy::Rect {
                    left: LengthPercentage::length(2.0 * s),
                    right: LengthPercentage::ZERO,
                    top: LengthPercentage::length(4.0 * s),
                    bottom: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![
                text_node(hint_text, theme, 9.5 * s, false, hint_color),
                link_btn,
            ]),
        };

        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                flex_shrink: 0.0,
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(FOOTER_H_LOGICAL * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![divider, row]),
        }
    }
}

fn build_scope_summary_row(
    theme: &ThemeConfig,
    state: &SystemdHealthState,
    s: f32,
    border_w: f32,
) -> UiNode {
    let sys_chip = build_scope_chip(
        theme,
        SystemdScope::System,
        state.system_state,
        state.failed_count_for(SystemdScope::System),
        s,
        border_w,
    );
    let user_chip = build_scope_chip(
        theme,
        SystemdScope::User,
        state.user_state,
        state.failed_count_for(SystemdScope::User),
        s,
        border_w,
    );

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(SCOPE_ROW_H_LOGICAL * s),
            },
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![sys_chip, user_chip]),
    }
}

fn scope_state_color(theme: &ThemeConfig, state: SystemdManagerState) -> Rgba {
    match state {
        SystemdManagerState::Running => theme.success,
        SystemdManagerState::Starting | SystemdManagerState::Initializing => theme.highlight,
        SystemdManagerState::Degraded => AMBER,
        SystemdManagerState::Maintenance | SystemdManagerState::Stopping => theme.danger,
        SystemdManagerState::Offline | SystemdManagerState::Unknown => theme.muted,
    }
}

fn build_scope_chip(
    theme: &ThemeConfig,
    scope: SystemdScope,
    state: SystemdManagerState,
    failed_count: usize,
    s: f32,
    border_w: f32,
) -> UiNode {
    let color = scope_state_color(theme, state);
    let status_text = if failed_count > 0 {
        format!("{} ({failed_count})", state.label())
    } else {
        state.label().to_string()
    };
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::auto(), height: Dimension::percent(1.0) },
            padding: taffy::Rect {
                left: LengthPercentage::length(9.0 * s),
                right: LengthPercentage::length(9.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.surface, 0.55),
            8.0 * s,
            border_w,
            fade_rgba(theme.accent, 0.45),
        )),
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(scope.label(), theme, 10.0 * s, false, theme.secondary_text),
            text_node(status_text, theme, 10.0 * s, true, color),
        ]),
    }
}

fn footer_hint(
    theme: &ThemeConfig,
    state: &SystemdHealthState,
    hovered: Option<&SystemdPopupAction>,
) -> (String, Rgba) {
    match hovered {
        Some(SystemdPopupAction::RestartUnit { .. }) => {
            ("Restart unit via systemd".to_string(), theme.text)
        }
        Some(SystemdPopupAction::ResetFailedUnit { .. }) => {
            ("Clear failed state without restarting".to_string(), AMBER)
        }
        Some(SystemdPopupAction::ResetAllFailed) => {
            ("Clear all failed unit flags".to_string(), theme.danger)
        }
        Some(SystemdPopupAction::ViewLogs { .. }) => {
            ("Open journalctl logs in terminal".to_string(), theme.text)
        }
        Some(SystemdPopupAction::OpenSystemMonitor) => {
            ("Inspect all services in System Monitor".to_string(), theme.secondary_text)
        }
        None => {
            let count = state.failed_count();
            if count == 1 {
                ("1 failed unit".to_string(), theme.muted)
            } else if count > 1 {
                (format!("{count} failed units"), theme.muted)
            } else if state.severity() == SystemdSeverity::Starting {
                ("Boot jobs starting…".to_string(), theme.highlight)
            } else {
                ("All units healthy".to_string(), theme.muted)
            }
        }
    }
}

fn build_action_button(
    theme: &ThemeConfig,
    label: &str,
    hit_id: HitId,
    hovered: bool,
    danger_hover: bool,
    s: f32,
    border_w: f32,
) -> UiNode {
    let (fill, border, text_color) = if hovered && danger_hover {
        (fade_rgba(theme.danger, 0.22), fade_rgba(theme.danger, 0.70), theme.text)
    } else if hovered {
        (fade_rgba(theme.accent, 0.85), theme.highlight, theme.text)
    } else {
        (fade_rgba(theme.background, 0.55), theme.accent, theme.secondary_text)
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
                left: LengthPercentage::length(7.0 * s),
                right: LengthPercentage::length(7.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 6.0 * s, border_w, border)),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![text_node(label, theme, 9.5 * s, false, text_color)]),
    }
}

fn uniform_padding(v: f32) -> taffy::Rect<LengthPercentage> {
    taffy::Rect {
        left: LengthPercentage::length(v),
        right: LengthPercentage::length(v),
        top: LengthPercentage::length(v),
        bottom: LengthPercentage::length(v),
    }
}

fn rounded_style(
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
        shadow_color: Rgba::new(0, 0, 0, 0),
    }
}

fn text_node(
    label: impl Into<String>,
    theme: &ThemeConfig,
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
            font_family: theme.font.clone(),
            font_size_px: size_px,
            bold,
            color,
        }),
    }
}

fn truncate_with_ellipsis(input: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut chars = input.chars();
    let mut out = String::new();
    for _ in 0..max_chars.saturating_sub(1) {
        let Some(c) = chars.next() else {
            return input.to_string();
        };
        out.push(c);
    }
    if chars.next().is_some() && chars.next().is_some() {
        out.push('…');
        out
    } else {
        input.to_string()
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{render::RectF, ui::layout::DrawOp},
    };

    fn failed_unit(scope: SystemdScope, name: &str) -> FailedSystemdUnit {
        FailedSystemdUnit {
            scope,
            name: name.to_string(),
            description: format!("{name} description"),
            sub_state: "failed".to_string(),
        }
    }

    fn center_of(rect: RectF) -> (f32, f32) {
        (rect.x + rect.width * 0.5, rect.y + rect.height * 0.5)
    }

    fn hit_center_for(view: &SystemdPopupView, target: &SystemdPopupAction) -> (f32, f32) {
        for hr in &view.last_layout.hit_rects {
            if view.hit_actions.get(&hr.id) == Some(target) {
                return center_of(hr.rect);
            }
        }
        panic!("missing hit rect for {target:?}");
    }

    fn assert_all_ops_in_bounds(layout: &LayoutOutput, phys_w: f32, phys_h: f32) {
        for op in &layout.draw_ops {
            match op {
                DrawOp::RoundedRect { rect, .. }
                | DrawOp::Gradient { rect, .. }
                | DrawOp::SvgIcon { rect, .. } => {
                    assert!(rect.x >= -0.5 && rect.y >= -0.5, "negative rect: {rect:?}");
                    assert!(
                        rect.x + rect.width <= phys_w + 0.5,
                        "rect width overflow ({phys_w}): {rect:?}"
                    );
                    assert!(
                        rect.y + rect.height <= phys_h + 0.5,
                        "rect height overflow ({phys_h}): {rect:?}"
                    );
                }
                DrawOp::Text { x, y, shaped, .. } => {
                    assert!(*x >= -0.5 && *y >= -0.5, "negative text pos: ({x}, {y})");
                    assert!(
                        *x + shaped.width <= phys_w + 0.5,
                        "text width overflow ({phys_w}): x={x} w={}",
                        shaped.width
                    );
                    assert!(
                        *y + shaped.height <= phys_h + 0.5,
                        "text height overflow ({phys_h}): y={y} h={}",
                        shaped.height
                    );
                }
            }
        }
    }

    #[test]
    fn systemd_popup_hit_tests_unit_actions_reset_all_and_open_monitor() {
        let config = ShellConfig::default();
        let mut text = TextEngine::new();
        let mut view = SystemdPopupView::default();

        // Healthy state: no ResetAllFailed hit target, OpenSystemMonitor is present.
        let healthy = SystemdHealthState {
            system_initialized: true,
            user_initialized: true,
            system_state: SystemdManagerState::Running,
            user_state: SystemdManagerState::Running,
            failed_units: Vec::new(),
        };
        let w = SYSTEMD_POPUP_LOGICAL_W as f32;
        let h_healthy = view.preferred_height(&healthy) as f32;
        {
            let layout = view.layout(&healthy, &config, w, h_healthy, 1.0, &mut text);
            assert_all_ops_in_bounds(layout, w, h_healthy);
        }
        assert!(
            view.hit_actions
                .values()
                .all(|a| *a != SystemdPopupAction::ResetAllFailed),
            "ResetAllFailed should be hidden when failed_count == 0"
        );
        let (mon_x, mon_y) = hit_center_for(&view, &SystemdPopupAction::OpenSystemMonitor);
        assert_eq!(view.hit_test(mon_x, mon_y), Some(SystemdPopupAction::OpenSystemMonitor));

        // Degraded state with failed system and user units.
        let degraded = SystemdHealthState {
            system_initialized: true,
            user_initialized: true,
            system_state: SystemdManagerState::Degraded,
            user_state: SystemdManagerState::Degraded,
            failed_units: vec![
                failed_unit(SystemdScope::System, "docker.service"),
                failed_unit(
                    SystemdScope::User,
                    "extremely-long-user-background-daemon-unit-name.service",
                ),
            ],
        };
        let h_deg = view.preferred_height(&degraded) as f32;
        {
            let layout = view.layout(&degraded, &config, w, h_deg, 1.0, &mut text);
            assert_all_ops_in_bounds(layout, w, h_deg);
        }

        let (reset_all_x, reset_all_y) = hit_center_for(&view, &SystemdPopupAction::ResetAllFailed);
        assert_eq!(
            view.hit_test(reset_all_x, reset_all_y),
            Some(SystemdPopupAction::ResetAllFailed)
        );

        let restart_docker = SystemdPopupAction::RestartUnit {
            scope: SystemdScope::System,
            unit: "docker.service".to_string(),
        };
        let (rx, ry) = hit_center_for(&view, &restart_docker);
        assert_eq!(view.hit_test(rx, ry), Some(restart_docker.clone()));

        let reset_docker = SystemdPopupAction::ResetFailedUnit {
            scope: SystemdScope::System,
            unit: "docker.service".to_string(),
        };
        let (xx, xy) = hit_center_for(&view, &reset_docker);
        assert_eq!(view.hit_test(xx, xy), Some(reset_docker));

        let logs_user = SystemdPopupAction::ViewLogs {
            scope: SystemdScope::User,
            unit: "extremely-long-user-background-daemon-unit-name.service".to_string(),
        };
        let (lx, ly) = hit_center_for(&view, &logs_user);
        assert_eq!(view.hit_test(lx, ly), Some(logs_user));

        let (mon_x2, mon_y2) = hit_center_for(&view, &SystemdPopupAction::OpenSystemMonitor);
        assert_eq!(view.hit_test(mon_x2, mon_y2), Some(SystemdPopupAction::OpenSystemMonitor));

        // Motion hover tracking and clear_hover.
        assert!(view.on_motion(rx, ry));
        assert!(!view.on_motion(rx, ry));
        assert!(view.clear_hover());
        assert!(!view.clear_hover());
        assert_eq!(view.hit_test(1.0, 1.0), None);
    }

    #[test]
    fn systemd_popup_preferred_height_caps_at_max_visible_units() {
        let config = ShellConfig::default();
        let mut text = TextEngine::new();
        let mut view = SystemdPopupView::new();

        let make_state = |count: usize| SystemdHealthState {
            system_initialized: true,
            user_initialized: true,
            system_state: SystemdManagerState::Degraded,
            user_state: SystemdManagerState::Running,
            failed_units: (0..count)
                .map(|i| failed_unit(SystemdScope::System, &format!("unit-{i}.service")))
                .collect(),
        };

        let h_empty = view.preferred_height(&make_state(0));
        let h_one = view.preferred_height(&make_state(1));
        let h_max = view.preferred_height(&make_state(SYSTEMD_POPUP_MAX_VISIBLE_UNITS));
        let h_nine = view.preferred_height(&make_state(SYSTEMD_POPUP_MAX_VISIBLE_UNITS + 1));
        let h_twenty = view.preferred_height(&make_state(20));

        assert!(h_one > h_empty);
        assert!(h_max > h_one);
        assert!(h_nine > h_max, "overflow summary row adds height beyond 8 rows");
        assert_eq!(
            h_nine, h_twenty,
            "preferred_height must cap visible rows at SYSTEMD_POPUP_MAX_VISIBLE_UNITS"
        );

        let w2 = SYSTEMD_POPUP_LOGICAL_W as f32 * 2.0;
        let h2 = h_twenty as f32 * 2.0;
        let layout = view.layout(&make_state(20), &config, w2, h2, 2.0, &mut text);
        assert_all_ops_in_bounds(layout, w2, h2);
        // Only SYSTEMD_POPUP_MAX_VISIBLE_UNITS rows get unit action buttons (3 buttons each) + ResetAll + OpenSystemMonitor.
        assert_eq!(view.hit_actions.len(), SYSTEMD_POPUP_MAX_VISIBLE_UNITS * 3 + 2);
    }
}
