use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    config::{AnimationStyle, BarPosition, Rgba, ShellConfig, ThemeConfig},
    mpris::{
        format_duration_us, player_display_name, player_icon_glyph, MediaState, PlaybackStatus,
    },
    render::{GlesRenderer, RectF, RoundedRectStyle, TextEngine},
    ui::{
        anim::MotionFloat,
        layout::{compute_layout, HitId, LayoutOutput, TextSpec, UiBackground, UiContent, UiNode},
    },
};

pub const MEDIA_LOGICAL_W: u32 = 360;
pub const MEDIA_BASE_LOGICAL_H: u32 = 160;
pub const MEDIA_SWITCHER_EXTRA_H: u32 = 34;

const HIT_ART_SENTINEL: HitId = HitId(u64::MAX - 1);
const HIT_PROGRESS_BAR: HitId = HitId(u64::MAX - 2);

const OPEN_DURATION: Duration = Duration::from_millis(180);
const CLOSE_DURATION: Duration = Duration::from_millis(130);

/// Interactive action emitted when clicking inside [`MediaPopupView`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MediaPopupAction {
    Previous,
    PlayPause,
    Next,
    TogglePin,
    SelectPlayer(String),
    Seek,
}

/// Expandable MPRIS media player popup view laid out with `taffy` and painted via [`GlesRenderer`].
pub struct MediaPopupView {
    opened: bool,
    open_anim: MotionFloat,
    pinned: bool,
    last_layout: LayoutOutput,
    hit_actions: HashMap<HitId, MediaPopupAction>,
    art_rect: Option<RectF>,
    progress_rect: Option<RectF>,
}

impl Default for MediaPopupView {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaPopupView {
    /// Create an empty [`MediaPopupView`].
    pub fn new() -> Self {
        Self {
            opened: false,
            open_anim: MotionFloat::new(1.0, AnimationStyle::Smooth, OPEN_DURATION, CLOSE_DURATION),
            pinned: false,
            last_layout: LayoutOutput::default(),
            hit_actions: HashMap::new(),
            art_rect: None,
            progress_rect: None,
        }
    }

    /// Preferred logical height for `media` (adds the switcher row when 2+ players exist).
    pub fn preferred_logical_height(media: &MediaState) -> u32 {
        MEDIA_BASE_LOGICAL_H + if media.players.len() > 1 { MEDIA_SWITCHER_EXTRA_H } else { 0 }
    }

    /// Set whether the media popup is pinned open.
    pub fn set_pinned(&mut self, pinned: bool) {
        self.pinned = pinned;
    }

    /// Whether the media popup is currently pinned open.
    pub fn is_pinned(&self) -> bool {
        self.pinned
    }

    /// Begin or reverse the open/close transition using `style` at `now`.
    pub fn set_open(&mut self, open: bool, style: AnimationStyle, now: Instant) {
        self.open_anim.set_style(style);
        if open && !self.opened {
            self.opened = true;
            self.open_anim.snap(0.0);
            self.open_anim.set_target(1.0, now);
        } else if open {
            self.open_anim.set_target(1.0, now);
        } else {
            self.opened = true;
            self.open_anim.set_target(0.0, now);
        }
    }

    /// Advance active open/close animations to `now`, returning `true` if progress changed.
    pub fn step_animations(&mut self, now: Instant) -> bool {
        self.open_anim.step(now)
    }

    /// Whether an open/close animation is currently running.
    pub fn has_active_animations(&self) -> bool {
        self.open_anim.is_active()
    }

    /// Current clamped open animation progress in `[0.0, 1.0]`.
    pub fn open_progress(&self) -> f32 {
        self.open_anim.value().clamp(0.0, 1.0)
    }

    /// Whether a close transition has settled completely at `0.0`.
    pub fn is_fully_closed(&self) -> bool {
        self.opened
            && !self.open_anim.is_active()
            && self.open_anim.target() <= 0.0
            && self.open_anim.value() <= 0.001
    }

    /// Physical rectangle of the `76×76` album art slot after motion transforms, if laid out.
    pub fn art_rect(&self) -> Option<RectF> {
        self.art_rect
    }

    /// Physical rectangle of the progress bar hit track after motion transforms, if laid out.
    pub fn progress_bar_rect(&self) -> Option<RectF> {
        self.progress_rect
    }

    /// Hit-test interactive controls at physical coordinates `(x, y)`.
    pub fn hit_test(&self, x: f32, y: f32) -> Option<HitId> {
        self.last_layout.hit_test(x, y)
    }

    /// Look up the [`MediaPopupAction`] bound to `id` in the most recent layout pass.
    pub fn action_for_hit(&self, id: HitId) -> Option<&MediaPopupAction> {
        self.hit_actions.get(&id)
    }

    /// Compute seek target in microseconds for a physical X coordinate on the progress bar.
    pub fn seek_position_us_for_x(&self, x: f32, length_us: u64) -> Option<u64> {
        let rect = self.progress_rect?;
        if rect.width <= 0.0 || length_us == 0 {
            return None;
        }
        let raw = (x - rect.x) / rect.width;
        let ratio = if raw.is_finite() { raw.clamp(0.0, 1.0) } else { 0.0 };
        let target = ((length_us as f64) * f64::from(ratio)).round() as u64;
        Some(target.min(length_us))
    }

    /// Build the media popup layout for `(width, height)` at `scale` and apply open/close motion.
    #[allow(clippy::too_many_arguments)]
    pub fn layout(
        &mut self,
        config: &ShellConfig,
        bar_pos: BarPosition,
        media: &MediaState,
        has_art_texture: bool,
        now: Instant,
        width: f32,
        height: f32,
        scale: f32,
        text: &mut TextEngine,
    ) {
        self.art_rect = None;
        self.progress_rect = None;
        self.hit_actions.clear();

        let theme = &config.theme;
        let s = scale.max(0.5);
        let w = width.max(1.0);
        let h = height.max(1.0);
        let pad = 14.0 * s;
        let gap = 10.0 * s;
        let border_w = (1.0 * s).max(1.0);
        let mut next_hit_id = 1_u64;

        let mut sections = Vec::with_capacity(3);
        if media.players.len() > 1 {
            sections.push(build_switcher_row(
                theme,
                media,
                s,
                border_w,
                &mut next_hit_id,
                &mut self.hit_actions,
            ));
        }

        let inner_w = (w - 2.0 * pad - 2.0 * border_w).max(1.0);
        let art_size = 76.0 * s;
        let main_gap = 12.0 * s;
        let col_w = (inner_w - art_size - main_gap).max(1.0);

        sections.push(build_main_row(
            theme,
            media,
            has_art_texture,
            self.pinned,
            art_size,
            main_gap,
            col_w,
            s,
            border_w,
            &mut next_hit_id,
            &mut self.hit_actions,
            text,
        ));

        if let Some(length_us) = media.length_us.filter(|&len| len > 0) {
            sections.push(build_progress_row(
                theme,
                media,
                length_us,
                now,
                s,
                &mut self.hit_actions,
            ));
        }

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
                12.0 * s,
                border_w,
                theme.accent,
            )),
            hit_id: None,
            content: UiContent::Container(sections),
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

        self.last_layout.hit_rects.retain(|hr| {
            if hr.id == HIT_ART_SENTINEL {
                self.art_rect = Some(hr.rect);
                false
            } else if hr.id == HIT_PROGRESS_BAR {
                self.progress_rect = Some(hr.rect);
                media.can_seek
            } else {
                true
            }
        });
    }

    /// Paint the most recently computed layout using `renderer`.
    pub fn render(&self, renderer: &mut GlesRenderer, text: &mut TextEngine) {
        self.last_layout.paint(renderer, text);
    }

    /// Access the most recently computed [`LayoutOutput`].
    pub fn last_layout(&self) -> &LayoutOutput {
        &self.last_layout
    }
}

fn alloc_hit(
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, MediaPopupAction>,
    action: MediaPopupAction,
) -> HitId {
    let id = HitId(*next_hit_id);
    *next_hit_id += 1;
    hit_actions.insert(id, action);
    id
}

fn build_switcher_row(
    theme: &ThemeConfig,
    media: &MediaState,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, MediaPopupAction>,
) -> UiNode {
    let pills: Vec<UiNode> = media
        .players
        .iter()
        .map(|player| {
            let is_active = media.player_name.as_deref() == Some(player.bus_name.as_str());
            let (fill, border, text_color, bold) = if is_active {
                (theme.highlight, theme.highlight, theme.background, true)
            } else {
                (theme.surface, theme.accent, theme.secondary_text, false)
            };
            let label = if player.display_name.is_empty() {
                player_display_name(&player.bus_name)
            } else {
                player.display_name.clone()
            };
            let hit_id = alloc_hit(
                next_hit_id,
                hit_actions,
                MediaPopupAction::SelectPlayer(player.bus_name.clone()),
            );
            UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    justify_content: JustifyContent::CENTER,
                    box_sizing: BoxSizing::BorderBox,
                    size: Size {
                        width: Dimension::auto(),
                        height: Dimension::length(22.0 * s),
                    },
                    padding: taffy::Rect {
                        left: LengthPercentage::length(9.0 * s),
                        right: LengthPercentage::length(9.0 * s),
                        top: LengthPercentage::ZERO,
                        bottom: LengthPercentage::ZERO,
                    },
                    border: uniform_padding(border_w),
                    flex_shrink: 1.0,
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    fill,
                    999.0 * s,
                    border_w,
                    border,
                )),
                hit_id: Some(hit_id),
                content: UiContent::Container(vec![text_node(
                    label,
                    theme,
                    10.5 * s,
                    bold,
                    text_color,
                    None,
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
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(24.0 * s),
            },
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(pills),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_main_row(
    theme: &ThemeConfig,
    media: &MediaState,
    has_art_texture: bool,
    pinned: bool,
    art_size: f32,
    main_gap: f32,
    col_w: f32,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hit_actions: &mut HashMap<HitId, MediaPopupAction>,
    text: &mut TextEngine,
) -> UiNode {
    let is_playing = media.status == PlaybackStatus::Playing;
    let art_box = if has_art_texture {
        UiNode {
            style: Style {
                size: Size {
                    width: Dimension::length(art_size),
                    height: Dimension::length(art_size),
                },
                flex_shrink: 0.0,
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: Some(HIT_ART_SENTINEL),
            content: UiContent::Container(Vec::new()),
        }
    } else {
        let glyph_color = if is_playing { theme.highlight } else { theme.muted };
        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                size: Size {
                    width: Dimension::length(art_size),
                    height: Dimension::length(art_size),
                },
                flex_shrink: 0.0,
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                theme.surface,
                10.0 * s,
                0.0,
                Rgba::new(0, 0, 0, 0),
            )),
            hit_id: Some(HIT_ART_SENTINEL),
            content: UiContent::Container(vec![text_node(
                player_icon_glyph(media.player_name.as_deref()),
                theme,
                28.0 * s,
                false,
                glyph_color,
                None,
            )]),
        }
    };

    let player_label = media
        .player_name
        .as_deref()
        .map(player_display_name)
        .unwrap_or_else(|| "Media".to_string());
    let player_badge = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(18.0 * s),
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
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            999.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: None,
        content: UiContent::Container(vec![text_node(
            player_label,
            theme,
            10.0 * s,
            false,
            theme.secondary_text,
            None,
        )]),
    };

    let pin_id = alloc_hit(next_hit_id, hit_actions, MediaPopupAction::TogglePin);
    let pin_button = build_pin_button(theme, pinned, pin_id, s, border_w);

    let top_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::SPACE_BETWEEN,
            align_items: AlignItems::CENTER,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            flex_shrink: 0.0,
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![player_badge, pin_button]),
    };

    let mut col_children = vec![top_row];

    let raw_title = if media.title.trim().is_empty() { "No Media" } else { media.title.as_str() };
    let title_text =
        truncate_single_line_to_width(raw_title, &theme.font, 13.0 * s, true, col_w, text);
    col_children.push(text_node(title_text, theme, 13.0 * s, true, theme.text, Some(col_w)));

    if !media.artist.trim().is_empty() {
        let artist_text = truncate_single_line_to_width(
            media.artist.as_str(),
            &theme.font,
            11.5 * s,
            false,
            col_w,
            text,
        );
        col_children.push(text_node(
            artist_text,
            theme,
            11.5 * s,
            false,
            theme.secondary_text,
            Some(col_w),
        ));
    }

    if !media.album.trim().is_empty() {
        let album_text = truncate_single_line_to_width(
            media.album.as_str(),
            &theme.font,
            10.5 * s,
            false,
            col_w,
            text,
        );
        col_children.push(text_node(album_text, theme, 10.5 * s, false, theme.muted, Some(col_w)));
    }

    let prev_id = alloc_hit(next_hit_id, hit_actions, MediaPopupAction::Previous);
    let play_pause_id = alloc_hit(next_hit_id, hit_actions, MediaPopupAction::PlayPause);
    let next_id = alloc_hit(next_hit_id, hit_actions, MediaPopupAction::Next);

    let play_glyph = if is_playing { "\u{f03e4}" } else { "\u{f040a}" };
    let transport_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            margin: taffy::Rect {
                left: LengthPercentageAuto::ZERO,
                right: LengthPercentageAuto::ZERO,
                top: LengthPercentageAuto::length(4.0 * s),
                bottom: LengthPercentageAuto::ZERO,
            },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            build_transport_button(theme, "\u{f04ae}", false, prev_id, s, border_w),
            build_transport_button(theme, play_glyph, true, play_pause_id, s, border_w),
            build_transport_button(theme, "\u{f04ad}", false, next_id, s, border_w),
        ]),
    };
    col_children.push(transport_row);

    let right_col = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(4.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(col_children),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_grow: 1.0,
            gap: Size {
                width: LengthPercentage::length(main_gap),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![art_box, right_col]),
    }
}

fn build_pin_button(
    theme: &ThemeConfig,
    pinned: bool,
    hit_id: HitId,
    s: f32,
    border_w: f32,
) -> UiNode {
    let label = if pinned { "\u{f0403} Pinned" } else { "\u{f0403} Pin" };
    let fill = if pinned { with_alpha(theme.highlight, 45) } else { theme.surface };
    let border = if pinned { theme.highlight } else { theme.accent };
    let text_color = if pinned { theme.highlight } else { theme.secondary_text };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(18.0 * s),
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
        background: UiBackground::RoundedRect(rounded_style(fill, 999.0 * s, border_w, border)),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![text_node(
            label,
            theme,
            10.0 * s,
            pinned,
            text_color,
            None,
        )]),
    }
}

fn build_transport_button(
    theme: &ThemeConfig,
    glyph: &str,
    accented: bool,
    hit_id: HitId,
    s: f32,
    border_w: f32,
) -> UiNode {
    let (fill, border, text_color, width) = if accented {
        (theme.highlight, theme.highlight, theme.background, 34.0 * s)
    } else {
        (theme.surface, theme.accent, theme.text, 28.0 * s)
    };
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(width),
                height: Dimension::length(22.0 * s),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 999.0 * s, border_w, border)),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![icon_node(glyph, theme, 12.0 * s, text_color)]),
    }
}

fn build_progress_row(
    theme: &ThemeConfig,
    media: &MediaState,
    length_us: u64,
    now: Instant,
    s: f32,
    hit_actions: &mut HashMap<HitId, MediaPopupAction>,
) -> UiNode {
    let pos_us = media.interpolated_position_us(now);
    let ratio = (pos_us as f32 / length_us as f32).clamp(0.0, 1.0);
    if media.can_seek {
        hit_actions.insert(HIT_PROGRESS_BAR, MediaPopupAction::Seek);
    }

    let fill_nodes = if ratio > 0.0 {
        vec![UiNode {
            style: Style {
                size: Size {
                    width: Dimension::percent(ratio),
                    height: Dimension::percent(1.0),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                theme.highlight,
                999.0 * s,
                0.0,
                Rgba::new(0, 0, 0, 0),
            )),
            hit_id: None,
            content: UiContent::Container(Vec::new()),
        }]
    } else {
        Vec::new()
    };

    let visual_track = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(4.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.accent,
            999.0 * s,
            0.0,
            Rgba::new(0, 0, 0, 0),
        )),
        hit_id: None,
        content: UiContent::Container(fill_nodes),
    };

    let track_hit_area = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(14.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: Some(HIT_PROGRESS_BAR),
        content: UiContent::Container(vec![visual_track]),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(14.0 * s),
            },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node(format_duration_us(pos_us), theme, 10.0 * s, false, theme.muted, None),
            track_hit_area,
            text_node(format_duration_us(length_us), theme, 10.0 * s, false, theme.muted, None),
        ]),
    }
}

fn truncate_single_line_to_width(
    raw: &str,
    font: &str,
    font_size_px: f32,
    bold: bool,
    max_width: f32,
    text: &mut TextEngine,
) -> String {
    let single_line: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.is_empty() || max_width <= 0.0 {
        return single_line;
    }
    if text
        .shape_line(&single_line, font, font_size_px, bold, None)
        .width
        <= max_width
    {
        return single_line;
    }

    let chars: Vec<char> = single_line.chars().collect();
    let mut lo = 0_usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let mut candidate: String = chars[..mid].iter().collect();
        candidate.push('…');
        if text
            .shape_line(&candidate, font, font_size_px, bold, None)
            .width
            <= max_width
        {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }

    if lo == 0 {
        "…".to_string()
    } else {
        let mut out: String = chars[..lo].iter().collect();
        out.push('…');
        out
    }
}

fn with_alpha(color: Rgba, alpha: u8) -> Rgba {
    Rgba::new(color.r, color.g, color.b, alpha)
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

fn icon_node(glyph: impl Into<String>, theme: &ThemeConfig, size_px: f32, color: Rgba) -> UiNode {
    UiNode {
        style: Style::default(),
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Icon(TextSpec {
            text: glyph.into(),
            font_family: theme.font.clone(),
            font_size_px: size_px,
            bold: false,
            color,
        }),
    }
}

fn text_node(
    label: impl Into<String>,
    theme: &ThemeConfig,
    size_px: f32,
    bold: bool,
    color: Rgba,
    max_width: Option<f32>,
) -> UiNode {
    UiNode {
        style: Style {
            max_size: Size {
                width: max_width
                    .map(LengthPercentageAuto::length)
                    .unwrap_or(LengthPercentageAuto::auto()),
                height: LengthPercentageAuto::auto(),
            },
            ..Default::default()
        },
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
        crate::{mpris::MediaPlayerSummary, ui::layout::DrawOp},
    };

    fn sample_media(now: Instant) -> MediaState {
        MediaState {
            player_name: Some("org.mpris.MediaPlayer2.spotify".into()),
            title: "Nightcall (Remastered Extended Mix With A Very Long Title That Must Truncate)"
                .into(),
            artist: "Kavinsky".into(),
            album: "OutRun".into(),
            art_url: Some("https://example.com/cover.jpg".into()),
            track_id: Some("/com/spotify/track/1".into()),
            length_us: Some(240_000_000),
            position_us: 60_000_000,
            position_sampled_at: Some(now),
            can_seek: true,
            status: PlaybackStatus::Playing,
            players: vec![MediaPlayerSummary {
                bus_name: "org.mpris.MediaPlayer2.spotify".into(),
                display_name: "Spotify".into(),
                status: PlaybackStatus::Playing,
                title: "Nightcall".into(),
            }],
        }
    }

    fn center_of(rect: RectF) -> (f32, f32) {
        (rect.x + rect.width * 0.5, rect.y + rect.height * 0.5)
    }

    #[test]
    fn media_popup_layouts_controls_progress_and_hit_tests_actions() {
        let config = ShellConfig::default();
        let now = Instant::now();
        let mut media = sample_media(now);
        let mut text = TextEngine::new();
        let mut view = MediaPopupView::new();

        let phys_w = MEDIA_LOGICAL_W as f32;
        let phys_h = MediaPopupView::preferred_logical_height(&media) as f32;
        assert_eq!(phys_h, MEDIA_BASE_LOGICAL_H as f32);

        // Without art texture, art_rect is still captured (76x76) and fallback glyph is drawn.
        view.layout(
            &config,
            BarPosition::Bottom,
            &media,
            false,
            now,
            phys_w,
            phys_h,
            1.0,
            &mut text,
        );

        let art_rect = view.art_rect().expect("art_rect captured");
        assert!((art_rect.width - 76.0).abs() < 0.5);
        assert!((art_rect.height - 76.0).abs() < 0.5);
        let progress_rect = view.progress_bar_rect().expect("progress_rect captured");
        assert!(progress_rect.width > 100.0);

        // Sentinel art hit id is stripped; TogglePin, Previous, PlayPause, Next, Seek are present.
        let mut found_pin = None;
        let mut found_prev = None;
        let mut found_play = None;
        let mut found_next = None;
        let mut found_seek = None;
        for hr in &view.last_layout().hit_rects {
            match view.action_for_hit(hr.id) {
                Some(MediaPopupAction::TogglePin) => found_pin = Some(hr.rect),
                Some(MediaPopupAction::Previous) => found_prev = Some(hr.rect),
                Some(MediaPopupAction::PlayPause) => found_play = Some(hr.rect),
                Some(MediaPopupAction::Next) => found_next = Some(hr.rect),
                Some(MediaPopupAction::Seek) => found_seek = Some(hr.rect),
                other => panic!("unexpected action: {other:?}"),
            }
        }
        let pin_rect = found_pin.expect("pin hit rect");
        let prev_rect = found_prev.expect("prev hit rect");
        let play_rect = found_play.expect("play/pause hit rect");
        let next_rect = found_next.expect("next hit rect");
        let seek_rect = found_seek.expect("seek hit rect");

        assert_eq!(view.hit_test(art_rect.x + 10.0, art_rect.y + 10.0), None);
        assert_eq!(
            view.action_for_hit(
                view.hit_test(center_of(pin_rect).0, center_of(pin_rect).1)
                    .unwrap()
            ),
            Some(&MediaPopupAction::TogglePin)
        );
        assert_eq!(
            view.action_for_hit(
                view.hit_test(center_of(prev_rect).0, center_of(prev_rect).1)
                    .unwrap()
            ),
            Some(&MediaPopupAction::Previous)
        );
        assert_eq!(
            view.action_for_hit(
                view.hit_test(center_of(play_rect).0, center_of(play_rect).1)
                    .unwrap()
            ),
            Some(&MediaPopupAction::PlayPause)
        );
        assert_eq!(
            view.action_for_hit(
                view.hit_test(center_of(next_rect).0, center_of(next_rect).1)
                    .unwrap()
            ),
            Some(&MediaPopupAction::Next)
        );
        assert_eq!(
            view.action_for_hit(
                view.hit_test(center_of(seek_rect).0, center_of(seek_rect).1)
                    .unwrap()
            ),
            Some(&MediaPopupAction::Seek)
        );

        // No DrawOp overflows the popup bounds.
        for op in &view.last_layout().draw_ops {
            if let DrawOp::RoundedRect { rect, .. } = op {
                assert!(rect.x >= 0.0 && rect.y >= 0.0, "negative rect: {rect:?}");
                assert!(rect.x + rect.width <= phys_w + 0.5, "width overflow: {rect:?}");
                assert!(rect.y + rect.height <= phys_h + 0.5, "height overflow: {rect:?}");
            }
        }

        // Unseekable stream still captures progress_bar_rect for visuals, but strips Seek hit_rect.
        media.can_seek = false;
        view.layout(
            &config,
            BarPosition::Bottom,
            &media,
            true,
            now,
            phys_w,
            phys_h,
            1.0,
            &mut text,
        );
        assert!(view.progress_bar_rect().is_some());
        assert_eq!(view.hit_test(center_of(seek_rect).0, center_of(seek_rect).1), None);
        assert!(view
            .last_layout()
            .hit_rects
            .iter()
            .all(|hr| view.action_for_hit(hr.id) != Some(&MediaPopupAction::Seek)));
    }

    #[test]
    fn media_popup_shows_player_switcher_only_for_multiple_players() {
        let config = ShellConfig::default();
        let now = Instant::now();
        let mut media = sample_media(now);
        let mut text = TextEngine::new();
        let mut view = MediaPopupView::new();

        // Single player: no SelectPlayer hit rects, base height = 160.
        assert_eq!(MediaPopupView::preferred_logical_height(&media), MEDIA_BASE_LOGICAL_H);
        view.layout(
            &config,
            BarPosition::Top,
            &media,
            false,
            now,
            MEDIA_LOGICAL_W as f32,
            MEDIA_BASE_LOGICAL_H as f32,
            1.0,
            &mut text,
        );
        assert!(view.last_layout().hit_rects.iter().all(|hr| !matches!(
            view.action_for_hit(hr.id),
            Some(MediaPopupAction::SelectPlayer(_))
        )));

        // Two players: height increases by MEDIA_SWITCHER_EXTRA_H and both switcher pills hit-test.
        media.players.push(MediaPlayerSummary {
            bus_name: "org.mpris.MediaPlayer2.firefox.instance_1".into(),
            display_name: "Firefox".into(),
            status: PlaybackStatus::Paused,
            title: "Video".into(),
        });
        let h = MediaPopupView::preferred_logical_height(&media);
        assert_eq!(h, MEDIA_BASE_LOGICAL_H + MEDIA_SWITCHER_EXTRA_H);

        view.layout(
            &config,
            BarPosition::Top,
            &media,
            false,
            now,
            MEDIA_LOGICAL_W as f32,
            h as f32,
            1.0,
            &mut text,
        );
        let switcher_hits: Vec<_> = view
            .last_layout()
            .hit_rects
            .iter()
            .filter_map(|hr| match view.action_for_hit(hr.id) {
                Some(MediaPopupAction::SelectPlayer(bus)) => Some((bus.clone(), hr.rect)),
                _ => None,
            })
            .collect();
        assert_eq!(switcher_hits.len(), 2);
        assert_eq!(switcher_hits[0].0, "org.mpris.MediaPlayer2.spotify");
        assert_eq!(switcher_hits[1].0, "org.mpris.MediaPlayer2.firefox.instance_1");

        let (fx, fy) = center_of(switcher_hits[1].1);
        let hit_id = view.hit_test(fx, fy).expect("firefox pill hit");
        assert_eq!(
            view.action_for_hit(hit_id),
            Some(&MediaPopupAction::SelectPlayer(
                "org.mpris.MediaPlayer2.firefox.instance_1".into()
            ))
        );

        // All DrawOps remain inside the expanded bounds.
        for op in &view.last_layout().draw_ops {
            if let DrawOp::RoundedRect { rect, .. } = op {
                assert!(rect.x >= 0.0 && rect.y >= 0.0, "negative rect: {rect:?}");
                assert!(
                    rect.x + rect.width <= MEDIA_LOGICAL_W as f32 + 0.5,
                    "width overflow: {rect:?}"
                );
                assert!(rect.y + rect.height <= h as f32 + 0.5, "height overflow: {rect:?}");
            }
        }
    }

    #[test]
    fn media_popup_seek_position_clamps_to_track_bounds() {
        let config = ShellConfig::default();
        let now = Instant::now();
        let media = sample_media(now);
        let mut text = TextEngine::new();
        let mut view = MediaPopupView::new();

        // Before layout, no progress_rect exists.
        assert_eq!(view.seek_position_us_for_x(100.0, 240_000_000), None);

        view.layout(
            &config,
            BarPosition::Bottom,
            &media,
            false,
            now,
            MEDIA_LOGICAL_W as f32,
            MEDIA_BASE_LOGICAL_H as f32,
            1.0,
            &mut text,
        );
        let rect = view.progress_bar_rect().expect("progress bar rect");
        let len = 240_000_000_u64;

        assert_eq!(view.seek_position_us_for_x(rect.x - 50.0, len), Some(0));
        assert_eq!(view.seek_position_us_for_x(rect.x, len), Some(0));
        assert_eq!(view.seek_position_us_for_x(rect.x + rect.width * 0.5, len), Some(120_000_000));
        assert_eq!(view.seek_position_us_for_x(rect.x + rect.width, len), Some(len));
        assert_eq!(view.seek_position_us_for_x(rect.x + rect.width + 50.0, len), Some(len));
        assert_eq!(view.seek_position_us_for_x(rect.x + rect.width * 0.5, 0), None);
    }

    #[test]
    fn media_popup_open_and_close_animations_settle() {
        let config = ShellConfig::default();
        let now_base = Instant::now();
        let media = sample_media(now_base);
        let mut text = TextEngine::new();
        let mut view = MediaPopupView::new();
        let phys_w = MEDIA_LOGICAL_W as f32;
        let phys_h = MEDIA_BASE_LOGICAL_H as f32;

        // Default constructed view starts settled at full opacity.
        assert_eq!(view.open_progress(), 1.0);
        assert!(!view.has_active_animations());
        assert!(!view.is_fully_closed());

        view.layout(
            &config,
            BarPosition::Bottom,
            &media,
            true,
            now_base,
            phys_w,
            phys_h,
            1.0,
            &mut text,
        );
        let settled_art = view.art_rect().expect("settled art rect");

        // Open animation in Smooth mode starts at 0.0 and transforms art_rect + opacity.
        let t0 = now_base;
        view.set_open(true, AnimationStyle::Smooth, t0);
        assert_eq!(view.open_progress(), 0.0);
        assert!(view.has_active_animations());
        assert!(!view.is_fully_closed());

        view.layout(&config, BarPosition::Bottom, &media, true, t0, phys_w, phys_h, 1.0, &mut text);
        let bottom_start_art = view.art_rect().expect("bottom start art rect");
        assert!(bottom_start_art.width < settled_art.width);
        assert!(bottom_start_art.y > settled_art.y);
        match &view.last_layout().draw_ops[0] {
            DrawOp::RoundedRect { style, .. } => assert_eq!(style.fill.a, 0),
            other => panic!("expected root RoundedRect, got {other:?}"),
        }

        // Top bar slides from negative Y instead of positive Y.
        view.layout(&config, BarPosition::Top, &media, true, t0, phys_w, phys_h, 1.0, &mut text);
        let top_start_art = view.art_rect().expect("top start art rect");
        assert!(top_start_art.y < bottom_start_art.y);

        // Settle open transition after 180ms.
        assert!(view.step_animations(t0 + Duration::from_millis(90)));
        assert!(view.open_progress() > 0.0 && view.open_progress() < 1.0);
        assert!(view.step_animations(t0 + Duration::from_millis(180)));
        assert_eq!(view.open_progress(), 1.0);
        assert!(!view.has_active_animations());
        assert!(!view.is_fully_closed());

        // Close transition settles after 130ms and marks is_fully_closed().
        let t1 = t0 + Duration::from_millis(250);
        view.set_open(false, AnimationStyle::Smooth, t1);
        assert!(view.has_active_animations());
        assert!(!view.is_fully_closed());
        assert!(view.step_animations(t1 + Duration::from_millis(65)));
        assert!(view.open_progress() > 0.0 && view.open_progress() < 1.0);
        assert!(view.step_animations(t1 + Duration::from_millis(130)));
        assert!(view.is_fully_closed());
        assert_eq!(view.open_progress(), 0.0);
    }
}
