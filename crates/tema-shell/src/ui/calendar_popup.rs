use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    agenda::AgendaSnapshot,
    calendar::{
        build_month_grid, month_name, next_month, prev_month, weekday_headers, weekday_mon0,
        CalendarDate,
    },
    config::{AnimationStyle, BarPosition, CalendarConfig, Rgba, ThemeConfig, WeatherConfig},
    render::{GlesRenderer, RoundedRectStyle, TextEngine},
    ui::{
        anim::MotionFloat,
        layout::{
            compute_layout, fade_rgba, HitId, LayoutOutput, TextSpec, UiBackground, UiContent,
            UiNode,
        },
    },
    weather::{format_temp, wmo_icon_and_label, DailyForecast, WeatherSnapshot},
};

pub const CALENDAR_POPUP_LOGICAL_W: u32 = 316;
pub const CALENDAR_POPUP_WITH_WEEKS_LOGICAL_W: u32 = 348;
pub const CALENDAR_POPUP_AGENDA_EXTRA_W: u32 = 256;
pub const CALENDAR_POPUP_LOGICAL_H: u32 = 312;
pub const CALENDAR_POPUP_WITH_WEATHER_LOGICAL_H: u32 = 448;

const WEATHER_CARD_LOGICAL_H: f32 = 128.0;
const REFRESH_ICON_GLYPH: &str = "\u{f0450}";

const OPEN_DURATION: Duration = Duration::from_millis(180);
const CLOSE_DURATION: Duration = Duration::from_millis(130);

pub fn calendar_popup_logical_width(show_week_numbers: bool) -> u32 {
    if show_week_numbers {
        CALENDAR_POPUP_WITH_WEEKS_LOGICAL_W
    } else {
        CALENDAR_POPUP_LOGICAL_W
    }
}

pub fn calendar_popup_logical_width_with_agenda(show_week_numbers: bool, show_agenda: bool) -> u32 {
    calendar_popup_logical_width(show_week_numbers)
        + if show_agenda { CALENDAR_POPUP_AGENDA_EXTRA_W } else { 0 }
}

pub fn calendar_popup_logical_height(weather_enabled: bool) -> u32 {
    if weather_enabled {
        CALENDAR_POPUP_WITH_WEATHER_LOGICAL_H
    } else {
        CALENDAR_POPUP_LOGICAL_H
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalendarPopupAction {
    PrevMonth,
    NextMonth,
    JumpToday,
    SelectDate(CalendarDate),
    RefreshWeather,
}

/// Themed, animated month calendar popover laid out with `taffy` and painted via [`GlesRenderer`].
pub struct CalendarPopupView {
    today: CalendarDate,
    displayed_year: i32,
    displayed_month: u8,
    selected_date: CalendarDate,
    config: CalendarConfig,
    weather_config: WeatherConfig,
    weather: Arc<WeatherSnapshot>,
    agenda: Arc<AgendaSnapshot>,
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
            weather_config: WeatherConfig::default(),
            weather: Arc::new(WeatherSnapshot::default()),
            agenda: Arc::new(AgendaSnapshot::default()),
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

    /// Update weather display configuration (`enabled`, units, location).
    pub fn set_weather_config(&mut self, cfg: WeatherConfig) {
        self.weather_config = cfg;
    }

    /// Update the live [`WeatherSnapshot`] rendered in the Weather Card.
    pub fn set_weather(&mut self, snap: Arc<WeatherSnapshot>) {
        self.weather = snap;
    }

    /// Update the live [`AgendaSnapshot`] rendered as day indicator dots and the Day Agenda panel.
    pub fn set_agenda(&mut self, agenda: Arc<AgendaSnapshot>) {
        self.agenda = agenda;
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
            CalendarPopupAction::RefreshWeather => false,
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
        let weekday_row = build_weekday_row(theme, &self.config, s);
        let day_grid = self.build_day_grid(theme, &mut next_hit_id, s, border_w);

        let mut left_children = vec![header, weekday_row, day_grid];
        if self.weather_config.enabled {
            left_children.push(self.build_weather_card(theme, &mut next_hit_id, s, border_w));
        }

        let show_agenda = self.agenda.enabled || self.config.has_agenda_sources();
        let (root_direction, root_gap, root_children) = if show_agenda {
            let left_w =
                (calendar_popup_logical_width(self.config.show_week_numbers) - 24) as f32 * s;
            let left_col = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Column,
                    flex_shrink: 0.0,
                    size: Size {
                        width: Dimension::length(left_w),
                        height: Dimension::percent(1.0),
                    },
                    gap: Size {
                        width: LengthPercentage::ZERO,
                        height: LengthPercentage::length(gap),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(left_children),
            };
            let divider = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_shrink: 0.0,
                    size: Size {
                        width: Dimension::length((1.0 * s).max(1.0)),
                        height: Dimension::percent(1.0),
                    },
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    fade_rgba(theme.accent, 0.75),
                    0.0,
                    0.0,
                    Rgba::new(0, 0, 0, 0),
                )),
                hit_id: None,
                content: UiContent::Container(Vec::new()),
            };
            let agenda_panel = self.build_agenda_panel(theme, s, border_w);
            (
                FlexDirection::Row,
                Size {
                    width: LengthPercentage::length(12.0 * s),
                    height: LengthPercentage::ZERO,
                },
                vec![left_col, divider, agenda_panel],
            )
        } else {
            (
                FlexDirection::Column,
                Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(gap),
                },
                left_children,
            )
        };

        let root = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: root_direction,
                box_sizing: BoxSizing::BorderBox,
                size: Size { width: Dimension::length(w), height: Dimension::length(h) },
                padding: uniform_padding(pad),
                border: uniform_padding(border_w),
                gap: root_gap,
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                theme.background,
                16.0 * s,
                border_w,
                theme.accent,
            )),
            hit_id: None,
            content: UiContent::Container(root_children),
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
                let event_count = self.agenda.event_count_on(cell.date);
                row_children.push(build_day_cell(
                    theme,
                    cell.date.day,
                    cell.in_current_month,
                    cell.is_today,
                    is_selected,
                    is_hovered,
                    event_count,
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

    fn build_weather_card(
        &mut self,
        theme: &ThemeConfig,
        next_hit_id: &mut u64,
        s: f32,
        border_w: f32,
    ) -> UiNode {
        let refresh_hit = self.alloc_hit(next_hit_id, CalendarPopupAction::RefreshWeather);
        let refresh_hovered = self.hovered == Some(CalendarPopupAction::RefreshWeather);

        let title = self
            .weather
            .data
            .as_ref()
            .map(|d| d.location_name.trim())
            .filter(|name| !name.is_empty())
            .or_else(|| {
                self.weather_config
                    .location_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
            })
            .unwrap_or("Weather");

        let header_row = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                justify_content: JustifyContent::SPACE_BETWEEN,
                align_items: AlignItems::CENTER,
                flex_shrink: 0.0,
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(22.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![
                text_node(truncate_with_ellipsis(title, 26), theme, 11.5 * s, true, theme.text),
                build_icon_button(
                    theme,
                    REFRESH_ICON_GLYPH,
                    refresh_hit,
                    refresh_hovered,
                    22.0 * s,
                    s,
                    border_w,
                ),
            ]),
        };

        let unit = self.weather_config.temperature_unit;
        let body = if let Some(data) = self.weather.data.as_ref() {
            let (glyph, cond_label) = wmo_icon_and_label(data.weather_code, data.is_day);
            let temp_str = format_temp(data.temp_c, unit);
            let details_str = format!(
                "Feels like {} · H:{} L:{}",
                format_temp(data.feels_like_c, unit),
                format_temp(data.temp_max_c, unit),
                format_temp(data.temp_min_c, unit),
            );

            let top_line = UiNode {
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
                    text_node(temp_str, theme, 14.5 * s, true, theme.text),
                    text_node(cond_label, theme, 10.5 * s, false, theme.secondary_text),
                ]),
            };

            let summary_col = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Column,
                    gap: Size {
                        width: LengthPercentage::ZERO,
                        height: LengthPercentage::length(1.0 * s),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(vec![
                    top_line,
                    text_node(details_str, theme, 9.5 * s, false, theme.secondary_text),
                ]),
            };

            let current_row = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    flex_shrink: 0.0,
                    size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                    gap: Size {
                        width: LengthPercentage::length(8.0 * s),
                        height: LengthPercentage::ZERO,
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(vec![
                    text_node(glyph, theme, 20.0 * s, false, theme.highlight),
                    summary_col,
                ]),
            };

            let forecast_slice: &[DailyForecast] =
                if data.daily.len() > 3 { &data.daily[1..4] } else { &data.daily[..] };
            let forecast_cells: Vec<UiNode> = forecast_slice
                .iter()
                .map(|day| build_forecast_cell(theme, day, unit, s))
                .collect();

            let forecast_row = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::STRETCH,
                    flex_grow: 1.0,
                    flex_basis: Dimension::length(0.0),
                    size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                    gap: Size {
                        width: LengthPercentage::length(6.0 * s),
                        height: LengthPercentage::ZERO,
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(forecast_cells),
            };

            vec![header_row, current_row, forecast_row]
        } else {
            let (msg, color) = if self.weather.loading {
                ("Loading weather...".to_string(), theme.secondary_text)
            } else if let Some(err) = self.weather.last_error.as_deref() {
                (truncate_with_ellipsis(err, 38), theme.muted)
            } else {
                ("Set a location in Settings → Date & Time".to_string(), theme.muted)
            };
            let status_box = UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    justify_content: JustifyContent::CENTER,
                    flex_grow: 1.0,
                    flex_basis: Dimension::length(0.0),
                    size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(vec![text_node(msg, theme, 10.0 * s, false, color)]),
            };
            vec![header_row, status_box]
        };

        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                flex_shrink: 0.0,
                box_sizing: BoxSizing::BorderBox,
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(WEATHER_CARD_LOGICAL_H * s),
                },
                padding: uniform_padding(8.0 * s),
                border: uniform_padding(border_w),
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(5.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                theme.surface,
                10.0 * s,
                border_w,
                fade_rgba(theme.accent, 0.75),
            )),
            hit_id: None,
            content: UiContent::Container(body),
        }
    }

    fn build_agenda_panel(&self, theme: &ThemeConfig, s: f32, border_w: f32) -> UiNode {
        let heading_text = format_agenda_heading(self.selected_date, self.today);
        let events = self.agenda.events_on(self.selected_date);

        let mut header_children = vec![text_node(
            truncate_with_ellipsis(&heading_text, 24),
            theme,
            13.0 * s,
            true,
            theme.text,
        )];
        if !events.is_empty() {
            let count_label = if events.len() == 1 {
                "1 event".to_string()
            } else {
                format!("{} events", events.len())
            };
            header_children.push(text_node(
                count_label,
                theme,
                9.5 * s,
                false,
                theme.secondary_text,
            ));
        }

        let header_row = UiNode {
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
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(header_children),
        };

        let mut panel_children = vec![header_row];

        if events.is_empty() {
            let mut empty_children =
                vec![text_node("No events", theme, 10.5 * s, false, theme.muted)];
            if let Some(err) = self.agenda.last_error.as_deref() {
                empty_children.push(text_node(
                    truncate_with_ellipsis(err, 32),
                    theme,
                    9.0 * s,
                    false,
                    theme.muted,
                ));
            }
            panel_children.push(UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Column,
                    align_items: AlignItems::CENTER,
                    justify_content: JustifyContent::CENTER,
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
                content: UiContent::Container(empty_children),
            });
        } else {
            let max_rows = if self.weather_config.enabled { 8 } else { 5 };
            let visible_count = events.len().min(max_rows);
            let rows: Vec<UiNode> = events[..visible_count]
                .iter()
                .map(|event| build_agenda_event_row(theme, event, s, border_w))
                .collect();

            panel_children.push(UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Column,
                    flex_shrink: 0.0,
                    size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                    gap: Size {
                        width: LengthPercentage::ZERO,
                        height: LengthPercentage::length(6.0 * s),
                    },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: None,
                content: UiContent::Container(rows),
            });

            let hidden_count = events.len().saturating_sub(visible_count);
            if hidden_count > 0 {
                panel_children.push(text_node(
                    format!("+{hidden_count} more"),
                    theme,
                    9.5 * s,
                    false,
                    theme.secondary_text,
                ));
            }
        }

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
                size: Size { width: Dimension::auto(), height: Dimension::percent(1.0) },
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(8.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(panel_children),
        }
    }
}

fn format_agenda_heading(date: CalendarDate, today: CalendarDate) -> String {
    const SHORT_WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    const SHORT_MONTHS: [&str; 12] =
        ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let wd = SHORT_WEEKDAYS
        .get(usize::from(weekday_mon0(date)))
        .copied()
        .unwrap_or("");
    let mon = SHORT_MONTHS
        .get(usize::from(date.month.saturating_sub(1)))
        .copied()
        .unwrap_or("");
    if date == today {
        format!("Today · {wd}, {mon} {}", date.day)
    } else if date.year == today.year {
        format!("{wd}, {mon} {}", date.day)
    } else {
        format!("{wd}, {mon} {}, {}", date.day, date.year)
    }
}

fn build_agenda_event_row(
    theme: &ThemeConfig,
    event: &crate::agenda::AgendaEvent,
    s: f32,
    border_w: f32,
) -> UiNode {
    let (time_label, badge_fill, badge_border, badge_text) = match event.start_minute {
        None => (
            "All day".to_string(),
            fade_rgba(theme.highlight, 0.16),
            fade_rgba(theme.highlight, 0.45),
            theme.highlight,
        ),
        Some(mins) => {
            let clamped = mins.min(23 * 60 + 59);
            (
                format!("{:02}:{:02}", clamped / 60, clamped % 60),
                fade_rgba(theme.accent, 0.40),
                fade_rgba(theme.accent, 0.75),
                theme.secondary_text,
            )
        }
    };

    let badge = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(46.0 * s),
                height: Dimension::length(20.0 * s),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            badge_fill,
            4.0 * s,
            border_w,
            badge_border,
        )),
        hit_id: None,
        content: UiContent::Container(vec![text_node(
            time_label,
            theme,
            9.0 * s,
            true,
            badge_text,
        )]),
    };

    let normalized_summary: String = event
        .summary
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let summary_text = if normalized_summary.is_empty() {
        "(No title)".to_string()
    } else {
        truncate_with_ellipsis(&normalized_summary, 22)
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(34.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(6.0 * s),
                right: LengthPercentage::length(6.0 * s),
                top: LengthPercentage::length(4.0 * s),
                bottom: LengthPercentage::length(4.0 * s),
            },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            8.0 * s,
            border_w,
            fade_rgba(theme.accent, 0.55),
        )),
        hit_id: None,
        content: UiContent::Container(vec![
            badge,
            text_node(summary_text, theme, 10.0 * s, false, theme.text),
        ]),
    }
}

fn build_icon_button(
    theme: &ThemeConfig,
    label: &str,
    hit_id: HitId,
    hovered: bool,
    size_px: f32,
    s: f32,
    border_w: f32,
) -> UiNode {
    let (fill, border, text_color) = if hovered {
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
                width: Dimension::length(size_px),
                height: Dimension::length(size_px),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 6.0 * s, border_w, border)),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![text_node(label, theme, 11.0 * s, false, text_color)]),
    }
}

fn build_forecast_cell(
    theme: &ThemeConfig,
    day: &DailyForecast,
    unit: crate::config::TemperatureUnit,
    s: f32,
) -> UiNode {
    let (glyph, _) = wmo_icon_and_label(day.weather_code, true);
    let weekday = short_weekday_from_iso(&day.date);
    let temps =
        format!("{}/{}", format_temp(day.temp_max_c, unit), format_temp(day.temp_min_c, unit),);

    let top_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            gap: Size {
                width: LengthPercentage::length(4.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(weekday, theme, 9.0 * s, true, theme.secondary_text),
            text_node(glyph, theme, 10.0 * s, false, theme.highlight),
        ]),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            padding: uniform_padding(3.0 * s),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(2.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.background, 0.55),
            6.0 * s,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: None,
        content: UiContent::Container(vec![
            top_row,
            text_node(temps, theme, 8.5 * s, false, theme.text),
        ]),
    }
}

fn short_weekday_from_iso(date_str: &str) -> String {
    let mut parts = date_str.split('-');
    if let (Some(y_s), Some(m_s), Some(d_s), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    {
        if let (Ok(year), Ok(month), Ok(day)) =
            (y_s.parse::<i32>(), m_s.parse::<u8>(), d_s.parse::<u8>())
        {
            if (1..=12).contains(&month) && (1..=31).contains(&day) {
                const NAMES: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
                let idx = usize::from(weekday_mon0(CalendarDate { year, month, day }));
                if let Some(name) = NAMES.get(idx) {
                    return (*name).to_string();
                }
            }
        }
    }
    truncate_with_ellipsis(date_str, 5)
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

fn build_weekday_row(theme: &ThemeConfig, config: &CalendarConfig, s: f32) -> UiNode {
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
    event_count: usize,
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

    let mut cell_children = vec![text_node(day.to_string(), theme, 11.0 * s, bold, text_color)];
    let dot_count = event_count.min(3);
    if dot_count > 0 {
        let dot_color = if is_today {
            theme.background
        } else if in_current_month {
            theme.highlight
        } else {
            theme.muted
        };
        let dots = (0..dot_count)
            .map(|_| UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_shrink: 0.0,
                    size: Size {
                        width: Dimension::length(4.0 * s),
                        height: Dimension::length(4.0 * s),
                    },
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    dot_color,
                    2.0 * s,
                    0.0,
                    Rgba::new(0, 0, 0, 0),
                )),
                hit_id: None,
                content: UiContent::Container(Vec::new()),
            })
            .collect();
        cell_children.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                flex_shrink: 0.0,
                gap: Size {
                    width: LengthPercentage::length(2.0 * s),
                    height: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(dots),
        });
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::auto(), height: Dimension::percent(1.0) },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(1.5 * s),
            },
            ..Default::default()
        },
        background: bg,
        hit_id: Some(hit_id),
        content: UiContent::Container(cell_children),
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
        view.set_config(CalendarConfig {
            week_start: WeekStart::Sunday,
            show_week_numbers: true,
            ..CalendarConfig::default()
        });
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

    #[test]
    fn calendar_popup_renders_weather_card_and_refresh_action() {
        use crate::{
            config::{TemperatureUnit, WeatherConfig},
            weather::{DailyForecast, WeatherData, WeatherSnapshot},
        };

        assert_eq!(calendar_popup_logical_height(false), CALENDAR_POPUP_LOGICAL_H);
        assert_eq!(calendar_popup_logical_height(true), 448);

        let theme = ThemeConfig::default();
        let mut text = TextEngine::new();
        let today = d(2026, 4, 20);
        let mut view = CalendarPopupView::new(today, CalendarConfig::default());

        // Disabled weather omits the Weather Card and RefreshWeather hit target.
        let w = calendar_popup_logical_width(false) as f32;
        let h_off = calendar_popup_logical_height(false) as f32;
        {
            let layout = view.layout(&theme, BarPosition::Bottom, w, h_off, 1.0, &mut text);
            assert_all_ops_in_bounds(layout, w, h_off);
        }
        assert!(view
            .hit_actions
            .values()
            .all(|a| *a != CalendarPopupAction::RefreshWeather));

        // Enabled weather with no location/data shows guidance and exposes RefreshWeather.
        view.set_weather_config(WeatherConfig {
            enabled: true,
            temperature_unit: TemperatureUnit::Celsius,
            ..Default::default()
        });
        let h_on = calendar_popup_logical_height(true) as f32;
        {
            let layout = view.layout(&theme, BarPosition::Bottom, w, h_on, 1.0, &mut text);
            assert_all_ops_in_bounds(layout, w, h_on);
        }
        let (rx, ry) = hit_center_for(&view, CalendarPopupAction::RefreshWeather);
        assert_eq!(view.hit_test(rx, ry), Some(CalendarPopupAction::RefreshWeather));
        assert!(view.set_hover(rx, ry));
        assert!(!view.apply_action(CalendarPopupAction::RefreshWeather));

        // Loading state fits within bounds.
        view.set_weather(Arc::new(WeatherSnapshot { data: None, loading: true, last_error: None }));
        {
            let layout = view.layout(&theme, BarPosition::Bottom, w, h_on, 1.0, &mut text);
            assert_all_ops_in_bounds(layout, w, h_on);
        }

        // Long error summary is truncated safely inside bounds.
        view.set_weather(Arc::new(WeatherSnapshot {
            data: None,
            loading: false,
            last_error: Some(
                "HTTP request failed: dns error: failed to lookup address information: Temporary failure in name resolution"
                    .to_string(),
            ),
        }));
        {
            let layout = view.layout(&theme, BarPosition::Bottom, w, h_on, 1.0, &mut text);
            assert_all_ops_in_bounds(layout, w, h_on);
        }

        // Populated forecast renders current conditions + 3-day mini forecast inside bounds at 1x and 2x.
        let sample = WeatherData {
            location_name: "Reykjavik".to_string(),
            latitude: 64.1466,
            longitude: -21.9426,
            temp_c: 8.4,
            feels_like_c: 5.2,
            temp_max_c: 10.1,
            temp_min_c: 3.7,
            wind_kmh: 22.0,
            humidity_pct: 76,
            weather_code: 2,
            is_day: true,
            daily: vec![
                DailyForecast {
                    date: "2026-04-20".to_string(),
                    weather_code: 2,
                    temp_max_c: 10.1,
                    temp_min_c: 3.7,
                },
                DailyForecast {
                    date: "2026-04-21".to_string(),
                    weather_code: 61,
                    temp_max_c: 9.0,
                    temp_min_c: 4.0,
                },
                DailyForecast {
                    date: "2026-04-22".to_string(),
                    weather_code: 0,
                    temp_max_c: 11.4,
                    temp_min_c: 5.1,
                },
                DailyForecast {
                    date: "2026-04-23".to_string(),
                    weather_code: 3,
                    temp_max_c: 8.2,
                    temp_min_c: 2.5,
                },
            ],
            fetched_at_unix: 1_776_643_200,
        };
        view.set_weather(Arc::new(WeatherSnapshot {
            data: Some(sample),
            loading: false,
            last_error: None,
        }));
        {
            let layout = view.layout(&theme, BarPosition::Bottom, w, h_on, 1.0, &mut text);
            assert_all_ops_in_bounds(layout, w, h_on);
        }

        // Fahrenheit + week numbers at 2.0x scale.
        view.set_config(CalendarConfig {
            week_start: WeekStart::Sunday,
            show_week_numbers: true,
            ..CalendarConfig::default()
        });
        view.set_weather_config(WeatherConfig {
            enabled: true,
            temperature_unit: TemperatureUnit::Fahrenheit,
            ..Default::default()
        });
        let w2 = calendar_popup_logical_width(true) as f32 * 2.0;
        let h2 = calendar_popup_logical_height(true) as f32 * 2.0;
        {
            let layout = view.layout(&theme, BarPosition::Top, w2, h2, 2.0, &mut text);
            assert_all_ops_in_bounds(layout, w2, h2);
        }
        let (rx2, ry2) = hit_center_for(&view, CalendarPopupAction::RefreshWeather);
        assert_eq!(view.hit_test(rx2, ry2), Some(CalendarPopupAction::RefreshWeather));
    }

    #[test]
    fn calendar_popup_renders_event_dots_and_day_agenda_panel() {
        use std::collections::BTreeMap;

        use crate::agenda::{AgendaEvent, AgendaSnapshot};

        assert_eq!(
            calendar_popup_logical_width_with_agenda(false, false),
            CALENDAR_POPUP_LOGICAL_W
        );
        assert_eq!(
            calendar_popup_logical_width_with_agenda(true, false),
            CALENDAR_POPUP_WITH_WEEKS_LOGICAL_W
        );
        assert_eq!(
            calendar_popup_logical_width_with_agenda(false, true),
            CALENDAR_POPUP_LOGICAL_W + CALENDAR_POPUP_AGENDA_EXTRA_W
        );
        assert_eq!(
            calendar_popup_logical_width_with_agenda(true, true),
            CALENDAR_POPUP_WITH_WEEKS_LOGICAL_W + CALENDAR_POPUP_AGENDA_EXTRA_W
        );

        let theme = ThemeConfig::default();
        let mut text = TextEngine::new();
        let today = d(2026, 4, 20);

        // Configured `ics_paths` opens the side-by-side Day Agenda panel even when empty.
        let mut view = CalendarPopupView::new(
            today,
            CalendarConfig {
                ics_paths: vec!["/tmp/test.ics".to_string()],
                ..CalendarConfig::default()
            },
        );
        let w = calendar_popup_logical_width_with_agenda(false, true) as f32;
        let h = CALENDAR_POPUP_LOGICAL_H as f32;
        {
            let layout = view.layout(&theme, BarPosition::Bottom, w, h, 1.0, &mut text);
            assert_all_ops_in_bounds(layout, w, h);
            let dot_count = layout
                .draw_ops
                .iter()
                .filter(|op| {
                    matches!(
                        op,
                        DrawOp::RoundedRect { rect, style }
                            if (rect.width - 4.0).abs() < 0.1
                                && (rect.height - 4.0).abs() < 0.1
                                && (style.radius - 2.0).abs() < 0.1
                    )
                })
                .count();
            assert_eq!(dot_count, 0);
        }

        // Populate events for today (10 events -> capped at 3 dots, 5 rows without weather),
        // another in-month date (2 events -> 2 dots), and an adjacent-month date (1 event -> 1 dot).
        let make_event =
            |uid: &str, date: CalendarDate, start_minute: Option<u16>, summary: &str| AgendaEvent {
                uid: uid.to_string(),
                summary: summary.to_string(),
                location: None,
                date,
                start_minute,
                end_minute: start_minute.map(|m| m + 30),
                source_label: "work".to_string(),
            };
        let mut events_by_date = BTreeMap::new();
        let mut today_events = vec![make_event(
            "all-day",
            today,
            None,
            "Company Offsite With An Extraordinarily Long Event Summary That Must Truncate",
        )];
        for i in 1..=9 {
            today_events.push(make_event(
                &format!("ev-{i}"),
                today,
                Some(9 * 60 + i * 30),
                &format!("Meeting {i} with long agenda notes"),
            ));
        }
        let apr_22 = d(2026, 4, 22);
        let mar_30 = d(2026, 3, 30);
        events_by_date.insert(today, today_events);
        events_by_date.insert(
            apr_22,
            vec![
                make_event("a1", apr_22, Some(10 * 60), "Design sync"),
                make_event("a2", apr_22, Some(15 * 60 + 15), "1:1"),
            ],
        );
        events_by_date.insert(mar_30, vec![make_event("m1", mar_30, None, "Adjacent month event")]);

        view.set_agenda(Arc::new(AgendaSnapshot {
            enabled: true,
            window_year: 2026,
            window_month: 4,
            events_by_date,
            last_error: None,
        }));

        {
            let layout = view.layout(&theme, BarPosition::Bottom, w, h, 1.0, &mut text);
            assert_all_ops_in_bounds(layout, w, h);

            let dots: Vec<Rgba> = layout
                .draw_ops
                .iter()
                .filter_map(|op| match op {
                    DrawOp::RoundedRect { rect, style }
                        if (rect.width - 4.0).abs() < 0.1
                            && (rect.height - 4.0).abs() < 0.1
                            && (style.radius - 2.0).abs() < 0.1 =>
                    {
                        Some(style.fill)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(dots.len(), 6);
            assert_eq!(dots.iter().filter(|c| **c == theme.background).count(), 3);
            assert_eq!(dots.iter().filter(|c| **c == theme.highlight).count(), 2);
            assert_eq!(dots.iter().filter(|c| **c == theme.muted).count(), 1);

            let row_count = layout
                .draw_ops
                .iter()
                .filter(|op| {
                    matches!(
                        op,
                        DrawOp::RoundedRect { rect, style }
                            if rect.width > 150.0
                                && (rect.height - 34.0).abs() < 0.5
                                && (style.radius - 8.0).abs() < 0.1
                    )
                })
                .count();
            assert_eq!(row_count, 5);
        }

        // Selecting Apr 22 updates the Day Agenda panel to show its 2 events.
        assert!(view.apply_action(CalendarPopupAction::SelectDate(apr_22)));
        {
            let layout = view.layout(&theme, BarPosition::Bottom, w, h, 1.0, &mut text);
            assert_all_ops_in_bounds(layout, w, h);
            let row_count = layout
                .draw_ops
                .iter()
                .filter(|op| {
                    matches!(
                        op,
                        DrawOp::RoundedRect { rect, style }
                            if rect.width > 150.0
                                && (rect.height - 34.0).abs() < 0.5
                                && (style.radius - 8.0).abs() < 0.1
                    )
                })
                .count();
            assert_eq!(row_count, 2);
        }

        // Selecting an empty date shows 0 event rows ("No events").
        assert!(view.apply_action(CalendarPopupAction::SelectDate(d(2026, 4, 25))));
        {
            let layout = view.layout(&theme, BarPosition::Bottom, w, h, 1.0, &mut text);
            assert_all_ops_in_bounds(layout, w, h);
            let row_count = layout
                .draw_ops
                .iter()
                .filter(|op| {
                    matches!(
                        op,
                        DrawOp::RoundedRect { rect, style }
                            if rect.width > 150.0
                                && (rect.height - 34.0).abs() < 0.5
                                && (style.radius - 8.0).abs() < 0.1
                    )
                })
                .count();
            assert_eq!(row_count, 0);
        }

        // With weather enabled + week numbers at 2.0x scale, today renders up to 8 event rows inside bounds.
        assert!(view.apply_action(CalendarPopupAction::JumpToday));
        view.set_config(CalendarConfig {
            week_start: WeekStart::Monday,
            show_week_numbers: true,
            ics_paths: vec!["/tmp/test.ics".to_string()],
            ..CalendarConfig::default()
        });
        view.set_weather_config(WeatherConfig { enabled: true, ..Default::default() });
        let w2 = calendar_popup_logical_width_with_agenda(true, true) as f32 * 2.0;
        let h2 = calendar_popup_logical_height(true) as f32 * 2.0;
        {
            let layout = view.layout(&theme, BarPosition::Top, w2, h2, 2.0, &mut text);
            assert_all_ops_in_bounds(layout, w2, h2);
            let row_count = layout
                .draw_ops
                .iter()
                .filter(|op| {
                    matches!(
                        op,
                        DrawOp::RoundedRect { rect, style }
                            if rect.width > 300.0
                                && (rect.height - 68.0).abs() < 1.0
                                && (style.radius - 16.0).abs() < 0.2
                    )
                })
                .count();
            assert_eq!(row_count, 8);
        }
        let (rx, ry) = hit_center_for(&view, CalendarPopupAction::RefreshWeather);
        assert_eq!(view.hit_test(rx, ry), Some(CalendarPopupAction::RefreshWeather));
        let (nx, ny) = hit_center_for(&view, CalendarPopupAction::NextMonth);
        assert_eq!(view.hit_test(nx, ny), Some(CalendarPopupAction::NextMonth));
    }
}
