use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, Size, Style,
};

use crate::{
    calendar::{
        build_month_grid, month_name, next_month, prev_month, weekday_headers, CalendarDate,
    },
    config::{AnimationStyle, BarPosition, CalendarConfig, Rgba, ThemeConfig},
    render::{GlesRenderer, RoundedRectStyle, TextEngine},
    ui::{
        anim::MotionFloat,
        layout::{
            compute_layout, fade_rgba, HitId, LayoutOutput, TextSpec, UiBackground, UiContent,
            UiNode,
        },
    },
};

pub const CALENDAR_POPUP_LOGICAL_W: u32 = 316;
pub const CALENDAR_POPUP_WITH_WEEKS_LOGICAL_W: u32 = 348;
pub const CALENDAR_POPUP_LOGICAL_H: u32 = 312;

const OPEN_DURATION: Duration = Duration::from_millis(180);
const CLOSE_DURATION: Duration = Duration::from_millis(130);

pub fn calendar_popup_logical_width(show_week_numbers: bool) -> u32 {
    if show_week_numbers {
        CALENDAR_POPUP_WITH_WEEKS_LOGICAL_W
    } else {
        CALENDAR_POPUP_LOGICAL_W
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalendarPopupAction {
    PrevMonth,
    NextMonth,
    JumpToday,
    SelectDate(CalendarDate),
}

/// Themed, animated month calendar popover laid out with `taffy` and painted via [`GlesRenderer`].
pub struct CalendarPopupView {
    today: CalendarDate,
    displayed_year: i32,
    displayed_month: u8,
    selected_date: CalendarDate,
    config: CalendarConfig,
    opened: bool,
    open_anim: MotionFloat,
    hovered: Option<CalendarPopupAction>,
    last_layout: LayoutOutput,
    hit_actions: HashMap<HitId, CalendarPopupAction>,
}

impl CalendarPopupView {
    /// Create a [`CalendarPopupView`] initialized to `today`'s month and selection.
    pub fn new(today: CalendarDate, config: CalendarConfig) -> Self {
        Self {
            today,
            displayed_year: today.year,
            displayed_month: today.month.clamp(1, 12),
            selected_date: today,
            config,
            opened: false,
            open_anim: MotionFloat::new(1.0, AnimationStyle::Smooth, OPEN_DURATION, CLOSE_DURATION),
            hovered: None,
            last_layout: LayoutOutput::default(),
            hit_actions: HashMap::new(),
        }
    }

    /// Begin or reverse the open transition using `style` at `now`.
    pub fn start_open(&mut self, style: AnimationStyle, now: Instant) {
        self.open_anim.set_style(style);
        if !self.opened {
            self.opened = true;
            self.open_anim.snap(0.0);
        }
        self.open_anim.set_target(1.0, now);
    }

    /// Begin or reverse the close transition using `style` at `now`.
    pub fn start_close(&mut self, style: AnimationStyle, now: Instant) {
        self.open_anim.set_style(style);
        self.opened = true;
        self.open_anim.set_target(0.0, now);
    }

    /// Advance active open/close animations to `now`, returning `true` if progress changed.
    pub fn tick(&mut self, now: Instant) -> bool {
        self.open_anim.step(now)
    }

    /// Whether an open/close animation is currently in flight.
    pub fn is_animating(&self) -> bool {
        self.open_anim.is_active()
    }

    /// Whether a close transition has settled completely at `0.0`.
    pub fn is_close_finished(&self) -> bool {
        self.opened
            && !self.open_anim.is_active()
            && self.open_anim.target() <= 0.0
            && self.open_anim.value() <= 0.001
    }

    /// Update calendar display configuration (`week_start`, `show_week_numbers`).
    pub fn set_config(&mut self, config: CalendarConfig) {
        self.config = config;
    }

    /// Update the current local date on midnight rollover, returning `true` if `today` changed.
    pub fn sync_today(&mut self, today: CalendarDate) -> bool {
        if self.today == today {
            return false;
        }
        let old_today = self.today;
        self.today = today;
        if self.displayed_year == old_today.year && self.displayed_month == old_today.month {
            self.displayed_year = today.year;
            self.displayed_month = today.month.clamp(1, 12);
        }
        if self.selected_date == old_today {
            self.selected_date = today;
        }
        true
    }

    /// Currently displayed `(year, month)` (`month` in `1..=12`).
    pub fn displayed_year_month(&self) -> (i32, u8) {
        (self.displayed_year, self.displayed_month)
    }

    /// Currently selected date.
    pub fn selected_date(&self) -> CalendarDate {
        self.selected_date
    }

    /// Apply a user interaction action, returning `true` if visible state changed.
    pub fn apply_action(&mut self, action: CalendarPopupAction) -> bool {
        match action {
            CalendarPopupAction::PrevMonth => {
                let (year, month) = prev_month(self.displayed_year, self.displayed_month);
                self.displayed_year = year;
                self.displayed_month = month;
                true
            }
            CalendarPopupAction::NextMonth => {
                let (year, month) = next_month(self.displayed_year, self.displayed_month);
                self.displayed_year = year;
                self.displayed_month = month;
                true
            }
            CalendarPopupAction::JumpToday => {
                let today_month = self.today.month.clamp(1, 12);
                let changed = self.displayed_year != self.today.year
                    || self.displayed_month != today_month
                    || self.selected_date != self.today;
                self.displayed_year = self.today.year;
                self.displayed_month = today_month;
                self.selected_date = self.today;
                changed
            }
            CalendarPopupAction::SelectDate(date) => {
                let month = date.month.clamp(1, 12);
                let changed = self.selected_date != date
                    || self.displayed_year != date.year
                    || self.displayed_month != month;
                self.selected_date = date;
                self.displayed_year = date.year;
                self.displayed_month = month;
                changed
            }
        }
    }

    /// Update pointer hover state at physical `(phys_x, phys_y)`, returning `true` if changed.
    /// Coordinates `(phys_x, phys_y)` are in **physical** pixels (matching `AudioPopupView` and `LayoutOutput::hit_test`).
    pub fn set_hover(&mut self, phys_x: f32, phys_y: f32) -> bool {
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
    pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<CalendarPopupAction> {
        let id = self.last_layout.hit_test(phys_x, phys_y)?;
        self.hit_actions.get(&id).copied()
    }

    /// Whether physical coordinates `(phys_x, phys_y)` are over an interactive control.
    pub fn is_interactive_at(&self, phys_x: f32, phys_y: f32) -> bool {
        self.hit_test(phys_x, phys_y).is_some()
    }

    /// Builds the laid-out `LayoutOutput` (usable in headless unit tests without an EGL/GLES context).
    pub fn layout(
        &mut self,
        theme: &ThemeConfig,
        bar_pos: BarPosition,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        text: &mut TextEngine,
    ) -> &LayoutOutput {
        self.hit_actions.clear();

        let s = scale.max(0.5);
        let w = phys_w.max(1.0);
        let h = phys_h.max(1.0);
        let pad = 12.0 * s;
        let gap = 8.0 * s;
        let border_w = (1.0 * s).max(1.0);
        let mut next_hit_id = 1_u64;

        let header = self.build_header(theme, &mut next_hit_id, s, border_w);
        let weekday_row = build_weekday_row(theme, self.config, s);
        let day_grid = self.build_day_grid(theme, &mut next_hit_id, s, border_w);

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
            content: UiContent::Container(vec![header, weekday_row, day_grid]),
        };

        self.last_layout = compute_layout(&root, w, h, text);

        let p = self.open_anim.value();
        if (p - 1.0).abs() > 1e-4 {
            let dir = match bar_pos {
                BarPosition::Top => -1.0_f32,
                BarPosition::Bottom => 1.0_f32,
            };
            let offset_y = dir * 12.0 * s * (1.0 - p);
            let scale_factor = 0.95 + 0.05 * p;
            self.last_layout.apply_motion_transform(
                w,
                h,
                0.0,
                offset_y,
                scale_factor,
                p.clamp(0.0, 1.0),
            );
        }

        &self.last_layout
    }

    /// Recompute layout and paint [`CalendarPopupView`] via `renderer`.
    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
        theme: &ThemeConfig,
        bar_pos: BarPosition,
        phys_w: u32,
        phys_h: u32,
        scale: f32,
    ) {
        if phys_w == 0 || phys_h == 0 {
            return;
        }
        self.layout(theme, bar_pos, phys_w as f32, phys_h as f32, scale, text);
        self.last_layout.paint(renderer, text);
    }

    fn alloc_hit(&mut self, next_hit_id: &mut u64, action: CalendarPopupAction) -> HitId {
        let id = HitId(*next_hit_id);
        *next_hit_id += 1;
        self.hit_actions.insert(id, action);
        id
    }

    fn build_header(
        &mut self,
        theme: &ThemeConfig,
        next_hit_id: &mut u64,
        s: f32,
        border_w: f32,
    ) -> UiNode {
        let title = format!("{} {}", month_name(self.displayed_month), self.displayed_year);
        let away_from_today = self.displayed_year != self.today.year
            || self.displayed_month != self.today.month.clamp(1, 12)
            || self.selected_date != self.today;

        let prev_hit = self.alloc_hit(next_hit_id, CalendarPopupAction::PrevMonth);
        let today_hit = self.alloc_hit(next_hit_id, CalendarPopupAction::JumpToday);
        let next_hit = self.alloc_hit(next_hit_id, CalendarPopupAction::NextMonth);

        let prev_btn = build_nav_button(
            theme,
            "<",
            prev_hit,
            self.hovered == Some(CalendarPopupAction::PrevMonth),
            s,
            border_w,
        );
        let today_btn = build_today_button(
            theme,
            today_hit,
            away_from_today,
            self.hovered == Some(CalendarPopupAction::JumpToday),
            s,
            border_w,
        );
        let next_btn = build_nav_button(
            theme,
            ">",
            next_hit,
            self.hovered == Some(CalendarPopupAction::NextMonth),
            s,
            border_w,
        );

        let controls = UiNode {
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
            content: UiContent::Container(vec![prev_btn, today_btn, next_btn]),
        };

        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                justify_content: JustifyContent::SPACE_BETWEEN,
                align_items: AlignItems::CENTER,
                flex_shrink: 0.0,
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(28.0 * s),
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
            content: UiContent::Container(vec![
                text_node(title, theme, 13.5 * s, true, theme.text),
                controls,
            ]),
        }
    }

    fn build_day_grid(
        &mut self,
        theme: &ThemeConfig,
        next_hit_id: &mut u64,
        s: f32,
        border_w: f32,
    ) -> UiNode {
        let grid = build_month_grid(
            self.displayed_year,
            self.displayed_month,
            self.today,
            self.config.week_start,
        );

        let mut rows = Vec::with_capacity(6);
        for row in 0..6 {
            let mut row_children =
                Vec::with_capacity(if self.config.show_week_numbers { 8 } else { 7 });
            if self.config.show_week_numbers {
                row_children.push(build_week_num_cell(theme, grid.iso_weeks[row], s));
            }
            for col in 0..7 {
                let cell = grid.cells[row * 7 + col];
                let action = CalendarPopupAction::SelectDate(cell.date);
                let hit_id = self.alloc_hit(next_hit_id, action);
                let is_selected = self.selected_date == cell.date;
                let is_hovered = self.hovered == Some(action);
                row_children.push(build_day_cell(
                    theme,
                    cell.date.day,
                    cell.in_current_month,
                    cell.is_today,
                    is_selected,
                    is_hovered,
                    hit_id,
                    s,
                    border_w,
                ));
            }

            rows.push(UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::STRETCH,
                    flex_grow: 1.0,
                    flex_basis: Dimension::length(0.0),
                    size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                    gap: Size {
                        width: LengthPercentage::length(4.0 * s),
                        height: LengthPercentage::ZERO,
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(row_children),
            });
        }

        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                flex_grow: 1.0,
                flex_basis: Dimension::length(0.0),
                size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(4.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(rows),
        }
    }
}

fn build_nav_button(
    theme: &ThemeConfig,
    label: &str,
    hit_id: HitId,
    hovered: bool,
    s: f32,
    border_w: f32,
) -> UiNode {
    let (fill, border, text_color) = if hovered {
        (fade_rgba(theme.accent, 0.85), theme.highlight, theme.text)
    } else {
        (theme.surface, theme.accent, theme.secondary_text)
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
                width: Dimension::length(24.0 * s),
                height: Dimension::length(24.0 * s),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 7.0 * s, border_w, border)),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![text_node(label, theme, 11.0 * s, true, text_color)]),
    }
}

fn build_today_button(
    theme: &ThemeConfig,
    hit_id: HitId,
    away_from_today: bool,
    hovered: bool,
    s: f32,
    border_w: f32,
) -> UiNode {
    let (fill, border, text_color, bold) = if away_from_today {
        (
            fade_rgba(theme.highlight, if hovered { 0.30 } else { 0.18 }),
            fade_rgba(theme.highlight, if hovered { 0.95 } else { 0.70 }),
            theme.highlight,
            true,
        )
    } else if hovered {
        (fade_rgba(theme.accent, 0.85), theme.highlight, theme.text, false)
    } else {
        (theme.surface, theme.accent, theme.secondary_text, false)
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
                height: Dimension::length(24.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(8.0 * s),
                right: LengthPercentage::length(8.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 7.0 * s, border_w, border)),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![text_node("Today", theme, 9.5 * s, bold, text_color)]),
    }
}

fn build_weekday_row(theme: &ThemeConfig, config: CalendarConfig, s: f32) -> UiNode {
    let headers = weekday_headers(config.week_start);
    let mut children = Vec::with_capacity(if config.show_week_numbers { 8 } else { 7 });
    if config.show_week_numbers {
        children.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                flex_shrink: 0.0,
                size: Size {
                    width: Dimension::length(28.0 * s),
                    height: Dimension::percent(1.0),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![text_node("Wk", theme, 9.5 * s, true, theme.muted)]),
        });
    }

    for label in headers {
        children.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                flex_grow: 1.0,
                flex_basis: Dimension::length(0.0),
                size: Size { width: Dimension::auto(), height: Dimension::percent(1.0) },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![text_node(
                label,
                theme,
                10.0 * s,
                true,
                theme.secondary_text,
            )]),
        });
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(20.0 * s),
            },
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

fn build_week_num_cell(theme: &ThemeConfig, iso_week: u8, s: f32) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(28.0 * s),
                height: Dimension::percent(1.0),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![text_node(
            iso_week.to_string(),
            theme,
            9.5 * s,
            false,
            theme.muted,
        )]),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_day_cell(
    theme: &ThemeConfig,
    day: u8,
    in_current_month: bool,
    is_today: bool,
    is_selected: bool,
    is_hovered: bool,
    hit_id: HitId,
    s: f32,
    border_w: f32,
) -> UiNode {
    let radius = 8.0 * s;
    let (bg, text_color, bold) = if is_today {
        let border_color = if is_hovered { theme.text } else { theme.highlight };
        (
            UiBackground::RoundedRect(rounded_style(
                theme.highlight,
                radius,
                border_w,
                border_color,
            )),
            theme.background,
            true,
        )
    } else if is_selected {
        (
            UiBackground::RoundedRect(rounded_style(
                fade_rgba(theme.highlight, if is_hovered { 0.28 } else { 0.18 }),
                radius,
                border_w,
                theme.highlight,
            )),
            if in_current_month { theme.text } else { fade_rgba(theme.text, 0.78) },
            true,
        )
    } else if is_hovered {
        (
            UiBackground::RoundedRect(rounded_style(
                fade_rgba(theme.accent, 0.75),
                radius,
                border_w,
                fade_rgba(theme.highlight, 0.45),
            )),
            if in_current_month { theme.text } else { fade_rgba(theme.secondary_text, 0.78) },
            false,
        )
    } else {
        (
            UiBackground::None,
            if in_current_month { theme.text } else { fade_rgba(theme.muted, 0.55) },
            false,
        )
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::auto(), height: Dimension::percent(1.0) },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: bg,
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![text_node(
            day.to_string(),
            theme,
            11.0 * s,
            bold,
            text_color,
        )]),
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

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{config::WeekStart, render::RectF, ui::layout::DrawOp},
    };

    fn d(year: i32, month: u8, day: u8) -> CalendarDate {
        CalendarDate { year, month, day }
    }

    fn center_of(rect: RectF) -> (f32, f32) {
        (rect.x + rect.width * 0.5, rect.y + rect.height * 0.5)
    }

    fn hit_center_for(view: &CalendarPopupView, target: CalendarPopupAction) -> (f32, f32) {
        for hr in &view.last_layout.hit_rects {
            if view.hit_actions.get(&hr.id) == Some(&target) {
                return center_of(hr.rect);
            }
        }
        panic!("missing hit rect for {target:?}");
    }

    fn assert_all_ops_in_bounds(layout: &LayoutOutput, phys_w: f32, phys_h: f32) {
        for op in &layout.draw_ops {
            match op {
                DrawOp::RoundedRect { rect, .. } | DrawOp::Gradient { rect, .. } => {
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
    fn month_navigation_and_jump_today_update_state() {
        let today = d(2026, 4, 20);
        let mut view = CalendarPopupView::new(today, CalendarConfig::default());
        assert_eq!(view.displayed_year_month(), (2026, 4));
        assert_eq!(view.selected_date(), today);
        assert!(!view.apply_action(CalendarPopupAction::JumpToday));

        assert!(view.apply_action(CalendarPopupAction::PrevMonth));
        assert_eq!(view.displayed_year_month(), (2026, 3));
        assert!(view.apply_action(CalendarPopupAction::PrevMonth));
        assert!(view.apply_action(CalendarPopupAction::PrevMonth));
        assert!(view.apply_action(CalendarPopupAction::PrevMonth));
        assert_eq!(view.displayed_year_month(), (2025, 12));

        assert!(view.apply_action(CalendarPopupAction::NextMonth));
        assert_eq!(view.displayed_year_month(), (2026, 1));

        // Selecting an adjacent-month date navigates displayed month and updates selection.
        let feb_14 = d(2026, 2, 14);
        assert!(view.apply_action(CalendarPopupAction::SelectDate(feb_14)));
        assert_eq!(view.selected_date(), feb_14);
        assert_eq!(view.displayed_year_month(), (2026, 2));
        assert!(!view.apply_action(CalendarPopupAction::SelectDate(feb_14)));

        // JumpToday returns to today's month and resets selection.
        assert!(view.apply_action(CalendarPopupAction::JumpToday));
        assert_eq!(view.displayed_year_month(), (2026, 4));
        assert_eq!(view.selected_date(), today);

        // Midnight rollover updates today, and carries default month/selection forward.
        assert!(!view.sync_today(today));
        let may_1 = d(2026, 5, 1);
        assert!(view.sync_today(may_1));
        assert_eq!(view.displayed_year_month(), (2026, 5));
        assert_eq!(view.selected_date(), may_1);

        // If user navigated elsewhere, midnight rollover keeps their viewed month and selection.
        assert!(view.apply_action(CalendarPopupAction::SelectDate(d(2026, 3, 15))));
        let may_2 = d(2026, 5, 2);
        assert!(view.sync_today(may_2));
        assert_eq!(view.displayed_year_month(), (2026, 3));
        assert_eq!(view.selected_date(), d(2026, 3, 15));
    }

    #[test]
    fn layout_hit_tests_header_and_day_cells_with_and_without_week_numbers() {
        assert_eq!(calendar_popup_logical_width(false), CALENDAR_POPUP_LOGICAL_W);
        assert_eq!(calendar_popup_logical_width(true), CALENDAR_POPUP_WITH_WEEKS_LOGICAL_W);

        let theme = ThemeConfig::default();
        let mut text = TextEngine::new();
        let today = d(2026, 4, 20);
        let mut view = CalendarPopupView::new(today, CalendarConfig::default());

        // Without week numbers at 1.0x scale.
        let w = calendar_popup_logical_width(false) as f32;
        let h = CALENDAR_POPUP_LOGICAL_H as f32;
        {
            let layout = view.layout(&theme, BarPosition::Bottom, w, h, 1.0, &mut text);
            assert_all_ops_in_bounds(layout, w, h);
        }

        assert!(!view.is_interactive_at(2.0, 2.0));
        assert_eq!(view.hit_test(2.0, 2.0), None);

        let (px, py) = hit_center_for(&view, CalendarPopupAction::PrevMonth);
        assert!(view.is_interactive_at(px, py));
        assert_eq!(view.hit_test(px, py), Some(CalendarPopupAction::PrevMonth));

        let (tx, ty) = hit_center_for(&view, CalendarPopupAction::JumpToday);
        assert_eq!(view.hit_test(tx, ty), Some(CalendarPopupAction::JumpToday));

        let (nx, ny) = hit_center_for(&view, CalendarPopupAction::NextMonth);
        assert_eq!(view.hit_test(nx, ny), Some(CalendarPopupAction::NextMonth));

        let (dx, dy) = hit_center_for(&view, CalendarPopupAction::SelectDate(d(2026, 4, 15)));
        assert_eq!(view.hit_test(dx, dy), Some(CalendarPopupAction::SelectDate(d(2026, 4, 15))));

        // Adjacent-month cell in April 2026 grid (March 30 for Monday start).
        let (ax, ay) = hit_center_for(&view, CalendarPopupAction::SelectDate(d(2026, 3, 30)));
        assert_eq!(view.hit_test(ax, ay), Some(CalendarPopupAction::SelectDate(d(2026, 3, 30))));

        // Hover tracking.
        assert!(view.set_hover(dx, dy));
        assert!(!view.set_hover(dx, dy));
        assert!(view.clear_hover());
        assert!(!view.clear_hover());

        // With week numbers + Sunday start at 2.0x scale.
        view.set_config(CalendarConfig { week_start: WeekStart::Sunday, show_week_numbers: true });
        let w2 = calendar_popup_logical_width(true) as f32 * 2.0;
        let h2 = CALENDAR_POPUP_LOGICAL_H as f32 * 2.0;
        {
            let layout = view.layout(&theme, BarPosition::Top, w2, h2, 2.0, &mut text);
            assert_all_ops_in_bounds(layout, w2, h2);
        }

        // April 2026 with Sunday start starts on 2026-03-29.
        let (sx, sy) = hit_center_for(&view, CalendarPopupAction::SelectDate(d(2026, 3, 29)));
        assert_eq!(view.hit_test(sx, sy), Some(CalendarPopupAction::SelectDate(d(2026, 3, 29))));
        let (nx2, ny2) = hit_center_for(&view, CalendarPopupAction::NextMonth);
        assert_eq!(view.hit_test(nx2, ny2), Some(CalendarPopupAction::NextMonth));
    }

    #[test]
    fn open_and_close_animations_settle_cleanly() {
        let theme = ThemeConfig::default();
        let mut text = TextEngine::new();
        let today = d(2026, 4, 20);
        let mut view = CalendarPopupView::new(today, CalendarConfig::default());

        let w = CALENDAR_POPUP_LOGICAL_W as f32;
        let h = CALENDAR_POPUP_LOGICAL_H as f32;
        view.layout(&theme, BarPosition::Bottom, w, h, 1.0, &mut text);
        let settled_today_y = hit_center_for(&view, CalendarPopupAction::SelectDate(today)).1;

        // Smooth open animation (180ms) with directional slide offset.
        let t0 = Instant::now();
        view.start_open(AnimationStyle::Smooth, t0);
        assert!(view.is_animating());
        assert!(!view.is_close_finished());
        assert_eq!(view.open_anim.value(), 0.0);

        view.layout(&theme, BarPosition::Bottom, w, h, 1.0, &mut text);
        let bottom_open_y = hit_center_for(&view, CalendarPopupAction::SelectDate(today)).1;
        assert!(bottom_open_y > settled_today_y);

        view.layout(&theme, BarPosition::Top, w, h, 1.0, &mut text);
        let top_open_y = hit_center_for(&view, CalendarPopupAction::SelectDate(today)).1;
        assert!(top_open_y < bottom_open_y);

        assert!(view.tick(t0 + Duration::from_millis(90)));
        assert!(view.is_animating());
        assert!(view.tick(t0 + OPEN_DURATION));
        assert!(!view.is_animating());
        assert!(!view.is_close_finished());
        assert_eq!(view.open_anim.value(), 1.0);

        // Interrupt close mid-flight by reopening.
        let t1 = t0 + Duration::from_millis(250);
        view.start_close(AnimationStyle::Smooth, t1);
        assert!(view.is_animating());
        assert!(view.tick(t1 + Duration::from_millis(50)));
        assert!(!view.is_close_finished());

        view.start_open(AnimationStyle::Smooth, t1 + Duration::from_millis(50));
        assert!(view.is_animating());
        assert!(view.tick(t1 + Duration::from_millis(50) + OPEN_DURATION));
        assert!(!view.is_animating());
        assert_eq!(view.open_anim.value(), 1.0);

        // Full close animation (130ms) settles cleanly.
        let t2 = t1 + Duration::from_millis(300);
        view.start_close(AnimationStyle::Smooth, t2);
        assert!(view.is_animating());
        assert!(!view.is_close_finished());
        assert!(view.tick(t2 + CLOSE_DURATION));
        assert!(!view.is_animating());
        assert!(view.is_close_finished());
        assert_eq!(view.open_anim.value(), 0.0);

        // Spring open/close also settles cleanly.
        let t3 = t2 + Duration::from_millis(200);
        view.start_open(AnimationStyle::Spring, t3);
        assert!(view.is_animating());
        let mut cursor = t3;
        for _ in 0..120 {
            cursor += Duration::from_millis(16);
            view.tick(cursor);
            if !view.is_animating() {
                break;
            }
        }
        assert!(!view.is_animating());
        assert!((view.open_anim.value() - 1.0).abs() <= 0.002);

        view.start_close(AnimationStyle::Spring, cursor);
        assert!(view.is_animating());
        for _ in 0..120 {
            cursor += Duration::from_millis(16);
            view.tick(cursor);
            if !view.is_animating() {
                break;
            }
        }
        assert!(!view.is_animating());
        assert!(view.is_close_finished());
    }
}
