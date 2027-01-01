use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, FlexWrap,
    JustifyContent, LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    config::{AnimationStyle, NotificationsConfig, Rgba, ShellConfig, ThemeConfig},
    notifications::{Notification, NotificationAction, Urgency},
    render::{GlesRenderer, RectF, RoundedRectStyle, TextEngine},
    ui::{
        anim::MotionFloat,
        layout::{compute_layout, HitId, LayoutOutput, TextSpec, UiBackground, UiContent, UiNode},
    },
};

pub const TOAST_LOGICAL_W: u32 = 360;
pub const TOAST_ICON_RADIUS_LOGICAL: f32 = 10.0;

const OPEN_DURATION: Duration = Duration::from_millis(180);
const CLOSE_DURATION: Duration = Duration::from_millis(130);

const TOAST_GAP_LOGICAL: u32 = 10;
const CARD_PAD_X_LOGICAL: f32 = 14.0;
const CARD_PAD_Y_LOGICAL: u32 = 12;
const CARD_BORDER_LOGICAL: u32 = 1;
const CARD_RADIUS_LOGICAL: f32 = 14.0;
const ICON_SIZE_LOGICAL: f32 = 34.0;
const ICON_GAP_LOGICAL: f32 = 12.0;
const CLOSE_BTN_SIZE_LOGICAL: f32 = 18.0;
const PROGRESS_H_LOGICAL: f32 = 2.0;
const ICON_SENTINEL_BASE: u64 = u64::MAX - 100;
const ACTION_LABEL_MAX_CHARS: usize = 20;
const ACTION_BTN_HEIGHT_LOGICAL: u32 = 26;
const ACTION_BTN_GAP_LOGICAL: u32 = 6;
const ACTION_BTN_PAD_X_LOGICAL: u32 = 10;
const ACTION_ROW_TOP_MARGIN_LOGICAL: u32 = 8;
const DIAGNOSTIC_BOX_HEIGHT_LOGICAL: u32 = 54;
const DIAGNOSTIC_VALUE_MAX_CHARS: usize = 24;

/// Interactive action produced when clicking inside [`NotificationStackView`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ToastAction {
    Dismiss(u32),
    Invoke { id: u32, key: String },
}

/// Overlay toast stack layout, icon placeholder tracker, and hit-tester.
pub struct NotificationStackView {
    opened: bool,
    open_anim: MotionFloat,
    last_layout: LayoutOutput,
    hit_actions: HashMap<HitId, ToastAction>,
    icon_rects: Vec<(RectF, u32)>,
    hovered_hit: Option<HitId>,
}

impl Default for NotificationStackView {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationStackView {
    /// Create an empty [`NotificationStackView`].
    pub fn new() -> Self {
        Self {
            opened: false,
            open_anim: MotionFloat::new(1.0, AnimationStyle::Smooth, OPEN_DURATION, CLOSE_DURATION),
            last_layout: LayoutOutput::default(),
            hit_actions: HashMap::new(),
            icon_rects: Vec::new(),
            hovered_hit: None,
        }
    }

    /// Update hovered interactive target at physical coordinates `(phys_x, phys_y)`.
    /// Returns `true` when the hovered target changed and a redraw is needed.
    pub fn set_hover(&mut self, phys_x: f32, phys_y: f32) -> bool {
        let next = self.last_layout.hit_test(phys_x, phys_y);
        let changed = next != self.hovered_hit;
        self.hovered_hit = next;
        changed
    }

    /// Clear any hovered target. Returns `true` if a target was previously hovered.
    pub fn clear_hover(&mut self) -> bool {
        self.hovered_hit.take().is_some()
    }

    /// Start opening or closing the toast stack with `style`, smoothly reversing if in flight.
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

    /// Advance open/close animation to `now`, returning `true` if the value changed.
    pub fn step_animations(&mut self, now: Instant) -> bool {
        self.open_anim.step(now)
    }

    /// Whether the open/close animation is currently active.
    pub fn has_active_animations(&self) -> bool {
        self.open_anim.is_active()
    }

    /// Current normalized open animation progress in `[0.0, 1.0]`.
    pub fn open_progress(&self) -> f32 {
        self.open_anim.value().clamp(0.0, 1.0)
    }

    /// Whether the view was closed and its close animation has fully settled at `0.0`.
    pub fn is_fully_closed(&self) -> bool {
        self.opened
            && !self.open_anim.is_active()
            && self.open_anim.target() <= 0.0
            && self.open_anim.value() <= 0.001
    }

    /// Compute the logical stack height for up to `cfg.max_visible` notifications.
    pub fn preferred_height_for_config(toasts: &[Notification], cfg: &NotificationsConfig) -> u32 {
        let max_visible = (cfg.max_visible as usize).clamp(1, 8);
        let visible = &toasts[..toasts.len().min(max_visible)];
        if visible.is_empty() {
            return 0;
        }
        let cards_h: u32 = visible.iter().map(|n| toast_logical_height(n, cfg)).sum();
        let gaps_h = (visible.len() as u32 - 1) * TOAST_GAP_LOGICAL;
        cards_h + gaps_h
    }

    /// Compute the logical stack height using default [`NotificationsConfig`].
    pub fn preferred_height(toasts: &[Notification]) -> u32 {
        Self::preferred_height_for_config(toasts, &NotificationsConfig::default())
    }

    /// Physical pixel icon placeholder rectangles paired with their notification IDs.
    pub fn icon_rects(&self) -> &[(RectF, u32)] {
        &self.icon_rects
    }

    /// Access the most recently computed [`LayoutOutput`].
    pub fn last_layout(&self) -> &LayoutOutput {
        &self.last_layout
    }

    /// Compute the `taffy` layout for `(phys_w, phys_h)` at `scale`, extracting icon
    /// rectangles via sentinel [`HitId`]s and stripping them from `last_layout.hit_rects`.
    #[allow(clippy::too_many_arguments)]
    pub fn layout_with_pause(
        &mut self,
        config: &ShellConfig,
        toasts: &[Notification],
        now: Instant,
        paused_at: Option<Instant>,
        pause_offsets: &HashMap<(u32, Instant), Duration>,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        text: &mut TextEngine,
    ) {
        self.hit_actions.clear();
        self.icon_rects.clear();

        let notif_cfg = &config.notifications;
        let max_visible = (notif_cfg.max_visible as usize).clamp(1, 8);
        let visible = &toasts[..toasts.len().min(max_visible)];
        if visible.is_empty() {
            self.last_layout = LayoutOutput::default();
            return;
        }

        let s = scale.max(0.5);
        let w = phys_w.max(1.0);
        let h = phys_h.max(1.0);
        let border_w = (CARD_BORDER_LOGICAL as f32 * s).max(1.0);
        let theme = &config.theme;

        let mut next_hit_id = 1_u64;
        let mut cards = Vec::with_capacity(visible.len());

        for (idx, notif) in visible.iter().enumerate() {
            let card_hit_id = HitId(next_hit_id);
            next_hit_id += 1;
            self.hit_actions
                .insert(card_hit_id, ToastAction::Dismiss(notif.id));

            let close_hit_id = if notif.diagnostic.is_none() {
                let id = HitId(next_hit_id);
                next_hit_id += 1;
                self.hit_actions.insert(id, ToastAction::Dismiss(notif.id));
                Some(id)
            } else {
                None
            };

            let icon_sentinel = notif
                .icon_rgba
                .as_ref()
                .map(|_| HitId(ICON_SENTINEL_BASE - idx as u64));

            let mut action_hits = Vec::with_capacity(notif.actions.len());
            for action in notif.actions.iter().take(4) {
                let btn_hit_id = HitId(next_hit_id);
                next_hit_id += 1;
                self.hit_actions.insert(
                    btn_hit_id,
                    ToastAction::Invoke { id: notif.id, key: action.key.clone() },
                );
                action_hits.push((btn_hit_id, action));
            }

            cards.push(build_toast_card(
                theme,
                notif_cfg,
                notif,
                now,
                paused_at,
                pause_offsets,
                card_hit_id,
                close_hit_id,
                self.hovered_hit,
                icon_sentinel,
                &action_hits,
                s,
                border_w,
            ));
        }

        let root = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                size: Size { width: Dimension::length(w), height: Dimension::length(h) },
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(TOAST_GAP_LOGICAL as f32 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(cards),
        };

        self.last_layout = compute_layout(&root, w, h, text);

        self.last_layout.hit_rects.retain(|hr| {
            if hr.id.0 <= ICON_SENTINEL_BASE && hr.id.0 > ICON_SENTINEL_BASE - max_visible as u64 {
                let idx = (ICON_SENTINEL_BASE - hr.id.0) as usize;
                if let Some(notif) = visible.get(idx) {
                    self.icon_rects.push((hr.rect, notif.id));
                }
                false
            } else {
                true
            }
        });

        let p = self.open_anim.value();
        if (p - 1.0).abs() > 1e-4 {
            let offset_x = 20.0 * s * (1.0 - p);
            let anim_scale = (0.97 + 0.03 * p).max(0.0);
            self.last_layout.apply_motion_transform(
                w,
                h,
                offset_x,
                0.0,
                anim_scale,
                p.clamp(0.0, 1.0),
            );
            let cx = w * 0.5;
            let cy = h * 0.5;
            for (rect, _) in &mut self.icon_rects {
                rect.x = cx + (rect.x - cx) * anim_scale + offset_x;
                rect.y = cy + (rect.y - cy) * anim_scale;
                rect.width *= anim_scale;
                rect.height *= anim_scale;
            }
        }
    }

    /// Compute the `taffy` layout for `(phys_w, phys_h)` at `scale` without hover pause.
    #[allow(clippy::too_many_arguments)]
    pub fn layout(
        &mut self,
        config: &ShellConfig,
        toasts: &[Notification],
        now: Instant,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        text: &mut TextEngine,
    ) {
        self.layout_with_pause(
            config,
            toasts,
            now,
            None,
            &HashMap::new(),
            phys_w,
            phys_h,
            scale,
            text,
        );
    }

    /// Recompute layout with hover pause state and paint all toast cards, urgency stripes,
    /// buttons, progress bars, and text.
    #[allow(clippy::too_many_arguments)]
    pub fn build_and_render_with_pause(
        &mut self,
        config: &ShellConfig,
        toasts: &[Notification],
        now: Instant,
        paused_at: Option<Instant>,
        pause_offsets: &HashMap<(u32, Instant), Duration>,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
    ) {
        self.layout_with_pause(
            config,
            toasts,
            now,
            paused_at,
            pause_offsets,
            phys_w,
            phys_h,
            scale,
            text,
        );
        self.last_layout.paint(renderer, text);
    }

    /// Recompute layout and paint all toast cards, urgency stripes, buttons, progress bars, and text.
    #[allow(clippy::too_many_arguments)]
    pub fn build_and_render(
        &mut self,
        config: &ShellConfig,
        toasts: &[Notification],
        now: Instant,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
    ) {
        self.build_and_render_with_pause(
            config,
            toasts,
            now,
            None,
            &HashMap::new(),
            phys_w,
            phys_h,
            scale,
            renderer,
            text,
        );
    }

    /// Hit-test interactive targets at physical coordinates `(phys_x, phys_y)`.
    ///
    /// Action buttons are children of the card and painted after it, so reverse hit-test order
    /// ensures [`ToastAction::Invoke`] always wins over the enclosing [`ToastAction::Dismiss`].
    pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<ToastAction> {
        let id = self.last_layout.hit_test(phys_x, phys_y)?;
        self.hit_actions.get(&id).cloned()
    }
}

fn estimate_action_rows(actions: &[NotificationAction], max_row_width: u32) -> u32 {
    let mut rows = 0_u32;
    let mut row_w = 0_u32;
    for action in actions.iter().take(4) {
        let label = sanitize_and_truncate(&action.label, ACTION_LABEL_MAX_CHARS);
        let btn_w = (label.chars().count() as u32) * 7 + ACTION_BTN_PAD_X_LOGICAL * 2 + 2;
        if rows == 0 {
            rows = 1;
            row_w = btn_w;
        } else if row_w + ACTION_BTN_GAP_LOGICAL + btn_w <= max_row_width {
            row_w += ACTION_BTN_GAP_LOGICAL + btn_w;
        } else {
            rows += 1;
            row_w = btn_w;
        }
    }
    rows
}

fn toast_logical_height(notif: &Notification, notif_cfg: &NotificationsConfig) -> u32 {
    let mut inner_h = 40_u32;
    if notif.diagnostic.is_none() && !notif_cfg.hide_body && !notif.body.trim().is_empty() {
        inner_h += 34;
    }
    if notif.diagnostic.is_some() {
        inner_h += DIAGNOSTIC_BOX_HEIGHT_LOGICAL;
    }
    let icon_reserve = if notif.diagnostic.is_none() {
        (ICON_SIZE_LOGICAL as u32) + (ICON_GAP_LOGICAL as u32)
    } else {
        0
    };
    let action_row_w = notif_cfg
        .width
        .saturating_sub(CARD_BORDER_LOGICAL * 2 + (CARD_PAD_X_LOGICAL as u32) * 2 + icon_reserve);
    let action_rows = estimate_action_rows(&notif.actions, action_row_w);
    if action_rows > 0 {
        inner_h += ACTION_ROW_TOP_MARGIN_LOGICAL
            + action_rows * ACTION_BTN_HEIGHT_LOGICAL
            + (action_rows - 1) * ACTION_BTN_GAP_LOGICAL;
    }
    if notif_cfg.show_countdown && notif.expires_at.is_some() {
        inner_h += 8;
    }
    CARD_PAD_Y_LOGICAL * 2 + CARD_BORDER_LOGICAL * 2 + inner_h
}

fn urgency_color(theme: &ThemeConfig, urgency: Urgency) -> Rgba {
    match urgency {
        Urgency::Low => theme.muted,
        Urgency::Normal => theme.highlight,
        Urgency::Critical => theme.danger,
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

fn with_alpha(color: Rgba, alpha: u8) -> Rgba {
    Rgba::new(color.r, color.g, color.b, alpha)
}

fn blend_rgba(base: Rgba, tint: Rgba, t: f32, alpha: u8) -> Rgba {
    let t = t.clamp(0.0, 1.0);
    let mix = |a: u8, b: u8| -> u8 {
        ((a as f32) * (1.0 - t) + (b as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Rgba::new(mix(base.r, tint.r), mix(base.g, tint.g), mix(base.b, tint.b), alpha)
}

fn format_relative_age(created_at: Instant, now: Instant) -> String {
    let secs = now.saturating_duration_since(created_at).as_secs();
    if secs < 5 {
        "now".to_string()
    } else if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h", secs / 3600)
    }
}

fn fallback_icon_glyph(notif: &Notification) -> &'static str {
    if notif.urgency == Urgency::Critical {
        "\u{f0026}"
    } else if notif.app_name.eq_ignore_ascii_case("tema-shell") {
        "\u{f044a}"
    } else {
        "\u{f009a}"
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

fn sanitize_and_truncate(raw: &str, max_chars: usize) -> String {
    let single_line: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = single_line.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let trimmed: String = head.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{trimmed}…")
    } else {
        head
    }
}

#[allow(clippy::too_many_arguments)]
fn build_toast_card(
    theme: &ThemeConfig,
    notif_cfg: &NotificationsConfig,
    notif: &Notification,
    now: Instant,
    paused_at: Option<Instant>,
    pause_offsets: &HashMap<(u32, Instant), Duration>,
    card_hit_id: HitId,
    close_hit_id: Option<HitId>,
    hovered_hit: Option<HitId>,
    icon_sentinel: Option<HitId>,
    action_hits: &[(HitId, &crate::notifications::NotificationAction)],
    s: f32,
    border_w: f32,
) -> UiNode {
    let accent = urgency_color(theme, notif.urgency);
    let is_critical = notif.urgency == Urgency::Critical;
    let is_diagnostic = notif.diagnostic.is_some();
    let card_hovered = hovered_hit.is_some_and(|h| {
        h == card_hit_id || Some(h) == close_hit_id || action_hits.iter().any(|(id, _)| *id == h)
    });
    let card_fill = if is_critical {
        blend_rgba(theme.background, theme.danger, 0.12, 242)
    } else {
        with_alpha(theme.background, 234)
    };
    let border_alpha = if card_hovered {
        215
    } else if is_critical {
        185
    } else {
        140
    };
    let border_color =
        with_alpha(if is_critical { theme.danger } else { theme.accent }, border_alpha);

    let toast_w = notif_cfg.width as f32;
    let card_h = toast_logical_height(notif, notif_cfg) as f32 * s;
    let inner_w = toast_w
        - (CARD_BORDER_LOGICAL as f32 * 2.0)
        - (CARD_PAD_X_LOGICAL * 2.0)
        - if !is_diagnostic { ICON_SIZE_LOGICAL + ICON_GAP_LOGICAL } else { 0.0 };
    let text_max_w = (inner_w * s).max(40.0);

    let action_row = if !action_hits.is_empty() {
        let primary_idx = action_hits.iter().position(|(_, a)| a.key != "dismiss");
        let btn_radius = if is_diagnostic { 6.0 * s } else { 8.0 * s };
        let btn_nodes = action_hits
            .iter()
            .enumerate()
            .map(|(idx, (hit_id, action))| {
                let label = sanitize_and_truncate(&action.label, ACTION_LABEL_MAX_CHARS);
                let btn_hovered = hovered_hit == Some(*hit_id);
                let (fill, btn_border_color, text_color, bold, btn_border_w) = if is_diagnostic {
                    if action.key != "dismiss" {
                        (theme.highlight, theme.highlight, theme.background, true, border_w)
                    } else {
                        let transparent = Rgba::new(0, 0, 0, 0);
                        (transparent, transparent, theme.muted, false, 0.0)
                    }
                } else if Some(idx) == primary_idx {
                    let fill_alpha = if btn_hovered {
                        82
                    } else if is_critical {
                        56
                    } else {
                        52
                    };
                    let (base, border_alpha) =
                        if is_critical { (theme.danger, 155) } else { (accent, 130) };
                    (
                        with_alpha(base, fill_alpha),
                        with_alpha(base, border_alpha),
                        theme.text,
                        true,
                        border_w,
                    )
                } else {
                    (
                        with_alpha(theme.surface, if btn_hovered { 245 } else { 210 }),
                        with_alpha(theme.accent, 75),
                        theme.text,
                        false,
                        border_w,
                    )
                };
                let btn_border_len = LengthPercentage::length(btn_border_w);
                UiNode {
                    style: Style {
                        display: Display::Flex,
                        flex_direction: FlexDirection::Row,
                        align_items: AlignItems::CENTER,
                        justify_content: JustifyContent::CENTER,
                        box_sizing: BoxSizing::BorderBox,
                        size: Size {
                            width: Dimension::auto(),
                            height: Dimension::length(ACTION_BTN_HEIGHT_LOGICAL as f32 * s),
                        },
                        padding: taffy::Rect {
                            left: LengthPercentage::length(ACTION_BTN_PAD_X_LOGICAL as f32 * s),
                            right: LengthPercentage::length(ACTION_BTN_PAD_X_LOGICAL as f32 * s),
                            top: LengthPercentage::ZERO,
                            bottom: LengthPercentage::ZERO,
                        },
                        border: taffy::Rect {
                            left: btn_border_len,
                            right: btn_border_len,
                            top: btn_border_len,
                            bottom: btn_border_len,
                        },
                        ..Default::default()
                    },
                    background: UiBackground::RoundedRect(rounded_style(
                        fill,
                        btn_radius,
                        btn_border_w,
                        btn_border_color,
                    )),
                    hit_id: Some(*hit_id),
                    content: UiContent::Container(vec![text_node(
                        label,
                        theme,
                        11.0 * s,
                        bold,
                        text_color,
                        None,
                    )]),
                }
            })
            .collect();

        let margin_top = if is_diagnostic {
            LengthPercentageAuto::ZERO
        } else {
            LengthPercentageAuto::length((ACTION_ROW_TOP_MARGIN_LOGICAL as f32 - 2.0) * s)
        };
        Some(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                flex_wrap: FlexWrap::Wrap,
                justify_content: if is_diagnostic {
                    JustifyContent::FLEX_END
                } else {
                    JustifyContent::FLEX_START
                },
                margin: taffy::Rect {
                    left: LengthPercentageAuto::ZERO,
                    right: LengthPercentageAuto::ZERO,
                    top: margin_top,
                    bottom: LengthPercentageAuto::ZERO,
                },
                gap: Size {
                    width: LengthPercentage::length(ACTION_BTN_GAP_LOGICAL as f32 * s),
                    height: LengthPercentage::length(ACTION_BTN_GAP_LOGICAL as f32 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(btn_nodes),
        })
    } else {
        None
    };

    let mut body_col_children = if let Some(diag) = &notif.diagnostic {
        let title_label = format!("\u{f0026}  {}", sanitize_and_truncate(&notif.summary, 32));
        let title_max_w = ((inner_w - 76.0).max(40.0)) * s;
        let badge_label = sanitize_and_truncate(&diag.badge, 16);
        let badge_node = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                flex_shrink: 0.0,
                padding: taffy::Rect {
                    left: LengthPercentage::length(7.0 * s),
                    right: LengthPercentage::length(7.0 * s),
                    top: LengthPercentage::length(2.0 * s),
                    bottom: LengthPercentage::length(2.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                with_alpha(theme.danger, 38),
                999.0 * s,
                0.0,
                Rgba::new(0, 0, 0, 0),
            )),
            hit_id: None,
            content: UiContent::Container(vec![text_node(
                badge_label,
                theme,
                9.5 * s,
                true,
                theme.danger,
                None,
            )]),
        };
        let header_row = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::SPACE_BETWEEN,
                gap: Size {
                    width: LengthPercentage::length(8.0 * s),
                    height: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![
                text_node(title_label, theme, 12.5 * s, true, theme.text, Some(title_max_w)),
                badge_node,
            ]),
        };

        let col_max_w =
            ((inner_w - 16.0 - (CARD_BORDER_LOGICAL as f32 * 2.0) - 8.0).max(40.0) * 0.5) * s;
        let make_diag_col = |label: &str, value: &str| UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                flex_grow: 1.0,
                flex_basis: Dimension::length(0.0),
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(2.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![
                text_node(
                    sanitize_and_truncate(label, DIAGNOSTIC_VALUE_MAX_CHARS),
                    theme,
                    9.5 * s,
                    false,
                    theme.muted,
                    Some(col_max_w),
                ),
                text_node(
                    sanitize_and_truncate(value, DIAGNOSTIC_VALUE_MAX_CHARS),
                    theme,
                    11.0 * s,
                    true,
                    theme.text,
                    Some(col_max_w),
                ),
            ]),
        };
        let diag_box = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                box_sizing: BoxSizing::BorderBox,
                padding: taffy::Rect {
                    left: LengthPercentage::length(8.0 * s),
                    right: LengthPercentage::length(8.0 * s),
                    top: LengthPercentage::length(8.0 * s),
                    bottom: LengthPercentage::length(8.0 * s),
                },
                border: taffy::Rect {
                    left: LengthPercentage::length(border_w),
                    right: LengthPercentage::length(border_w),
                    top: LengthPercentage::length(border_w),
                    bottom: LengthPercentage::length(border_w),
                },
                gap: Size {
                    width: LengthPercentage::length(8.0 * s),
                    height: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                theme.background,
                6.0 * s,
                border_w,
                theme.accent,
            )),
            hit_id: None,
            content: UiContent::Container(vec![
                make_diag_col(&diag.trigger_label, &diag.trigger_value),
                make_diag_col(&diag.offender_label, &diag.offender_value),
            ]),
        };
        let mut children = vec![header_row, diag_box];
        if let Some(row) = action_row {
            children.push(row);
        }
        children
    } else {
        let app_label = if notif.app_name.trim().is_empty() {
            "Notification".to_string()
        } else {
            sanitize_and_truncate(&notif.app_name, 28)
        };
        let app_max_w = ((inner_w - 64.0).max(40.0)) * s;
        let age_label = format_relative_age(notif.created_at, now);
        let close_hovered = hovered_hit.is_some_and(|h| Some(h) == close_hit_id);
        let close_fill =
            if close_hovered { with_alpha(theme.surface, 220) } else { Rgba::new(0, 0, 0, 0) };
        let close_text_color = if close_hovered { theme.text } else { theme.muted };
        let close_btn = UiNode {
            style: Style {
                display: Display::Flex,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                flex_shrink: 0.0,
                size: Size {
                    width: Dimension::length(CLOSE_BTN_SIZE_LOGICAL * s),
                    height: Dimension::length(CLOSE_BTN_SIZE_LOGICAL * s),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                close_fill,
                6.0 * s,
                0.0,
                Rgba::new(0, 0, 0, 0),
            )),
            hit_id: close_hit_id,
            content: UiContent::Container(vec![text_node(
                "\u{00d7}",
                theme,
                12.0 * s,
                false,
                close_text_color,
                None,
            )]),
        };
        let header_right = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                flex_shrink: 0.0,
                gap: Size {
                    width: LengthPercentage::length(6.0 * s),
                    height: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![
                text_node(age_label, theme, 10.0 * s, false, theme.muted, None),
                close_btn,
            ]),
        };
        let header_row = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::SPACE_BETWEEN,
                gap: Size {
                    width: LengthPercentage::length(8.0 * s),
                    height: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![
                text_node(app_label, theme, 10.5 * s, true, theme.muted, Some(app_max_w)),
                header_right,
            ]),
        };

        let summary_label = sanitize_and_truncate(&notif.summary, 32);
        let mut text_col_children = vec![
            header_row,
            text_node(summary_label, theme, 13.0 * s, true, theme.text, Some(text_max_w)),
        ];

        if !notif_cfg.hide_body && !notif.body.trim().is_empty() {
            let body_label = sanitize_and_truncate(&notif.body, 64);
            text_col_children.push(text_node(
                body_label,
                theme,
                11.5 * s,
                false,
                theme.secondary_text,
                Some(text_max_w),
            ));
        }

        if let Some(row) = action_row {
            text_col_children.push(row);
        }

        let text_col = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                flex_grow: 1.0,
                flex_basis: Dimension::length(0.0),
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

        let icon_px = ICON_SIZE_LOGICAL * s;
        let icon_tile = if let Some(sentinel_id) = icon_sentinel {
            UiNode {
                style: Style {
                    size: Size {
                        width: Dimension::length(icon_px),
                        height: Dimension::length(icon_px),
                    },
                    flex_shrink: 0.0,
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    with_alpha(theme.surface, 200),
                    TOAST_ICON_RADIUS_LOGICAL * s,
                    0.0,
                    Rgba::new(0, 0, 0, 0),
                )),
                hit_id: Some(sentinel_id),
                content: UiContent::Container(Vec::new()),
            }
        } else {
            UiNode {
                style: Style {
                    display: Display::Flex,
                    align_items: AlignItems::CENTER,
                    justify_content: JustifyContent::CENTER,
                    box_sizing: BoxSizing::BorderBox,
                    flex_shrink: 0.0,
                    size: Size {
                        width: Dimension::length(icon_px),
                        height: Dimension::length(icon_px),
                    },
                    border: taffy::Rect {
                        left: LengthPercentage::length(border_w),
                        right: LengthPercentage::length(border_w),
                        top: LengthPercentage::length(border_w),
                        bottom: LengthPercentage::length(border_w),
                    },
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    with_alpha(accent, 38),
                    TOAST_ICON_RADIUS_LOGICAL * s,
                    border_w,
                    with_alpha(accent, 84),
                )),
                hit_id: None,
                content: UiContent::Container(vec![text_node(
                    fallback_icon_glyph(notif),
                    theme,
                    15.0 * s,
                    false,
                    accent,
                    None,
                )]),
            }
        };

        let top_row = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::FLEX_START,
                gap: Size {
                    width: LengthPercentage::length(ICON_GAP_LOGICAL * s),
                    height: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![icon_tile, text_col]),
        };

        vec![top_row]
    };

    if notif_cfg.show_countdown {
        if let Some(expires_at) = notif.expires_at {
            let total = notif
                .timeout_duration
                .unwrap_or_else(|| expires_at.saturating_duration_since(notif.created_at));
            let accumulated = pause_offsets
                .get(&(notif.id, notif.created_at))
                .copied()
                .unwrap_or(Duration::ZERO);
            let effective_exp = expires_at + accumulated;
            let sample_now = match paused_at {
                Some(p) => p.max(notif.created_at),
                None => now,
            };
            let remaining = effective_exp.saturating_duration_since(sample_now);
            let frac = if total.is_zero() {
                0.0
            } else {
                (remaining.as_secs_f32() / total.as_secs_f32()).clamp(0.0, 1.0)
            };
            let track_w =
                (toast_w - (CARD_BORDER_LOGICAL as f32 * 2.0) - (CARD_PAD_X_LOGICAL * 2.0)) * s;
            let bar_h = PROGRESS_H_LOGICAL * s;
            let fill_w = (track_w * frac).max(0.0);

            let fill_node = UiNode {
                style: Style {
                    size: Size {
                        width: Dimension::length(fill_w),
                        height: Dimension::length(bar_h),
                    },
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    accent,
                    bar_h * 0.5,
                    0.0,
                    Rgba::new(0, 0, 0, 0),
                )),
                hit_id: None,
                content: UiContent::Container(Vec::new()),
            };

            body_col_children.push(UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    size: Size {
                        width: Dimension::length(track_w.max(1.0)),
                        height: Dimension::length(bar_h),
                    },
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    with_alpha(theme.surface, 160),
                    bar_h * 0.5,
                    0.0,
                    Rgba::new(0, 0, 0, 0),
                )),
                hit_id: None,
                content: UiContent::Container(vec![fill_node]),
            });
        }
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            justify_content: JustifyContent::SPACE_BETWEEN,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(toast_w * s),
                height: Dimension::length(card_h),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(CARD_PAD_X_LOGICAL * s),
                right: LengthPercentage::length(CARD_PAD_X_LOGICAL * s),
                top: LengthPercentage::length(CARD_PAD_Y_LOGICAL as f32 * s),
                bottom: LengthPercentage::length(CARD_PAD_Y_LOGICAL as f32 * s),
            },
            border: taffy::Rect {
                left: LengthPercentage::length(border_w),
                right: LengthPercentage::length(border_w),
                top: LengthPercentage::length(border_w),
                bottom: LengthPercentage::length(border_w),
            },
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(6.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            card_fill,
            CARD_RADIUS_LOGICAL * s,
            border_w,
            border_color,
        )),
        hit_id: Some(card_hit_id),
        content: UiContent::Container(body_col_children),
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use crate::{notifications::MAX_VISIBLE_TOASTS, ui::layout::DrawOp};

    use super::*;

    #[test]
    fn notification_stack_view_layouts_toasts_and_hit_tests_actions_and_dismiss() {
        let config = ShellConfig::default();
        let t0 = Instant::now();

        let n1 = Notification {
            id: 1,
            app_name: "Chat".to_string(),
            summary: "New message from Alex".to_string(),
            body: "Are we still on for the Wayland demo this afternoon?".to_string(),
            urgency: Urgency::Normal,
            resident: false,
            actions: vec![
                NotificationAction { key: "reply".to_string(), label: "Reply".to_string() },
                NotificationAction { key: "mute".to_string(), label: "Mute".to_string() },
            ],
            icon_rgba: Some((2, 2, Arc::from(vec![255; 16]))),
            internal: false,
            created_at: t0,
            expires_at: Some(t0 + Duration::from_secs(5)),
            timeout_duration: Some(Duration::from_secs(5)),
            diagnostic: None,
        };

        let n2 = Notification {
            id: 2,
            app_name: "Battery".to_string(),
            summary: "Critical battery level".to_string(),
            body: String::new(),
            urgency: Urgency::Critical,
            resident: true,
            actions: vec![],
            icon_rgba: None,
            internal: false,
            created_at: t0,
            expires_at: None,
            timeout_duration: None,
            diagnostic: None,
        };

        assert_eq!(NotificationStackView::preferred_height(&[]), 0);
        let h1 = NotificationStackView::preferred_height(std::slice::from_ref(&n1));
        let toasts = vec![n1.clone(), n2.clone()];
        let h2 = NotificationStackView::preferred_height(&toasts);
        assert!(h1 > 0 && h2 > h1);

        // preferred_height caps at MAX_VISIBLE_TOASTS (4).
        let five = vec![n1.clone(), n2.clone(), n1.clone(), n2.clone(), n1.clone()];
        assert_eq!(
            NotificationStackView::preferred_height(&five[..MAX_VISIBLE_TOASTS]),
            NotificationStackView::preferred_height(&five)
        );

        let mut text = TextEngine::new();
        let mut view = NotificationStackView::new();
        let phys_w = TOAST_LOGICAL_W as f32;
        let phys_h = h2 as f32;

        // Lay out at mid-expiry (2.5 s of 5 s) so progress bar is at ~50%.
        view.layout(
            &config,
            &toasts,
            t0 + Duration::from_millis(2_500),
            phys_w,
            phys_h,
            1.0,
            &mut text,
        );

        // Icon sentinel rect extracted for n1 only and stripped from last_layout.hit_rects.
        assert_eq!(view.icon_rects().len(), 1);
        assert_eq!(view.icon_rects()[0].1, 1);
        let icon_rect = view.icon_rects()[0].0;
        assert!((icon_rect.width - ICON_SIZE_LOGICAL).abs() < 0.5);
        assert!((icon_rect.height - ICON_SIZE_LOGICAL).abs() < 0.5);
        assert!(view
            .last_layout()
            .hit_rects
            .iter()
            .all(|hr| hr.id.0 < ICON_SENTINEL_BASE - 10));

        // 2 card rects + 2 close button rects + 2 action button rects = 6 hit_rects.
        assert_eq!(view.last_layout().hit_rects.len(), 6);

        // Close buttons and action buttons are painted after their cards.
        let close1_hr = &view.last_layout().hit_rects[1];
        let reply_hr = &view.last_layout().hit_rects[2];
        let mute_hr = &view.last_layout().hit_rects[3];
        assert_eq!(
            view.hit_test(
                close1_hr.rect.x + close1_hr.rect.width * 0.5,
                close1_hr.rect.y + close1_hr.rect.height * 0.5
            ),
            Some(ToastAction::Dismiss(1))
        );
        assert_eq!(
            view.hit_test(
                reply_hr.rect.x + reply_hr.rect.width * 0.5,
                reply_hr.rect.y + reply_hr.rect.height * 0.5
            ),
            Some(ToastAction::Invoke { id: 1, key: "reply".to_string() })
        );
        assert_eq!(
            view.hit_test(
                mute_hr.rect.x + mute_hr.rect.width * 0.5,
                mute_hr.rect.y + mute_hr.rect.height * 0.5
            ),
            Some(ToastAction::Invoke { id: 1, key: "mute".to_string() })
        );

        // Clicking inside toast #1 icon or header (away from action buttons) returns Dismiss(1).
        assert_eq!(
            view.hit_test(
                icon_rect.x + icon_rect.width * 0.5,
                icon_rect.y + icon_rect.height * 0.5
            ),
            Some(ToastAction::Dismiss(1))
        );

        // Clicking inside toast #2 card or its close button returns Dismiss(2).
        let card2_hr = &view.last_layout().hit_rects[4];
        let close2_hr = &view.last_layout().hit_rects[5];
        assert_eq!(
            view.hit_test(
                card2_hr.rect.x + card2_hr.rect.width * 0.5,
                card2_hr.rect.y + card2_hr.rect.height * 0.5
            ),
            Some(ToastAction::Dismiss(2))
        );
        assert_eq!(
            view.hit_test(
                close2_hr.rect.x + close2_hr.rect.width * 0.5,
                close2_hr.rect.y + close2_hr.rect.height * 0.5
            ),
            Some(ToastAction::Dismiss(2))
        );

        // Clicking in the gap between toast #1 and #2 or outside bounds returns None.
        let card1_hr = &view.last_layout().hit_rects[0];
        let gap_y = card1_hr.rect.y + card1_hr.rect.height + (TOAST_GAP_LOGICAL as f32) * 0.5;
        assert_eq!(view.hit_test(phys_w * 0.5, gap_y), None);
        assert_eq!(view.hit_test(phys_w + 10.0, phys_h * 0.5), None);

        // Verify all RoundedRect draw ops stay inside surface bounds and critical uses danger border.
        let rounded: Vec<_> = view
            .last_layout()
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::RoundedRect { rect, style } => Some((*rect, *style)),
                _ => None,
            })
            .collect();
        assert!(rounded
            .iter()
            .any(|(_, style)| style.border_color == with_alpha(config.theme.danger, 185)));
        for (rect, _) in &rounded {
            assert!(rect.x >= 0.0 && rect.y >= 0.0);
            assert!(rect.x + rect.width <= phys_w + 0.5);
            assert!(rect.y + rect.height <= phys_h + 0.5);
        }

        // Progress bar fill shrinks as `now` advances toward `expires_at`.
        let half_fill_w = rounded
            .iter()
            .find(|(r, s)| {
                (r.height - PROGRESS_H_LOGICAL).abs() < 0.1 && s.fill == config.theme.highlight
            })
            .map(|(r, _)| r.width)
            .expect("progress bar fill rect at 50%");

        view.layout(
            &config,
            &toasts,
            t0 + Duration::from_millis(4_000),
            phys_w,
            phys_h,
            1.0,
            &mut text,
        );
        let late_fill_w = view
            .last_layout()
            .draw_ops
            .iter()
            .find_map(|op| match op {
                DrawOp::RoundedRect { rect, style }
                    if (rect.height - PROGRESS_H_LOGICAL).abs() < 0.1
                        && style.fill == config.theme.highlight =>
                {
                    Some(rect.width)
                }
                _ => None,
            })
            .expect("progress bar fill rect at 20%");
        assert!(late_fill_w < half_fill_w);
    }

    #[test]
    fn notification_stack_view_open_and_close_slide_from_right() {
        let config = ShellConfig::default();
        let t0 = Instant::now();
        let n1 = Notification {
            id: 1,
            app_name: "Chat".to_string(),
            summary: "New message".to_string(),
            body: "Slide animation check".to_string(),
            urgency: Urgency::Normal,
            resident: false,
            actions: vec![],
            icon_rgba: Some((2, 2, Arc::from(vec![255; 16]))),
            internal: false,
            created_at: t0,
            expires_at: None,
            timeout_duration: None,
            diagnostic: None,
        };
        let toasts = vec![n1];
        let phys_w = TOAST_LOGICAL_W as f32;
        let phys_h = NotificationStackView::preferred_height(&toasts) as f32;
        let mut text = TextEngine::new();
        let mut view = NotificationStackView::new();

        assert_eq!(view.open_progress(), 1.0);
        assert!(!view.has_active_animations());
        assert!(!view.is_fully_closed());

        view.layout(&config, &toasts, t0, phys_w, phys_h, 1.0, &mut text);
        let settled_icon = view.icon_rects()[0].0;

        // Open animation starts at p=0.0 with +20 px right slide, 0.97 scale, 0 opacity.
        view.set_open(true, AnimationStyle::Smooth, t0);
        assert_eq!(view.open_progress(), 0.0);
        assert!(view.has_active_animations());
        view.layout(&config, &toasts, t0, phys_w, phys_h, 1.0, &mut text);

        let opening_icon = view.icon_rects()[0].0;
        assert!(opening_icon.x > settled_icon.x);
        assert!((opening_icon.width - settled_icon.width * 0.97).abs() < 1e-3);
        if let Some(DrawOp::RoundedRect { style, .. }) = view.last_layout().draw_ops.first() {
            assert_eq!(style.fill.a, 0);
        } else {
            panic!("expected card RoundedRect");
        }

        // Mid-open and settle at 180 ms.
        assert!(view.step_animations(t0 + Duration::from_millis(90)));
        assert!(view.open_progress() > 0.5 && view.open_progress() < 1.0);
        assert!(view.step_animations(t0 + Duration::from_millis(180)));
        assert_eq!(view.open_progress(), 1.0);
        assert!(!view.has_active_animations());

        // Close animation settles at 130 ms and marks is_fully_closed().
        let t1 = t0 + Duration::from_millis(220);
        view.set_open(false, AnimationStyle::Smooth, t1);
        assert!(!view.is_fully_closed());
        assert!(view.step_animations(t1 + Duration::from_millis(130)));
        assert_eq!(view.open_progress(), 0.0);
        assert!(view.is_fully_closed());

        // Spring overshoot above 1.0 transforms geometry while open_progress stays clamped to 1.0.
        let t2 = t1 + Duration::from_millis(200);
        view.set_open(true, AnimationStyle::Spring, t2);
        let mut now = t2;
        let mut saw_overshoot = false;
        for _ in 0..30 {
            now += Duration::from_millis(16);
            view.step_animations(now);
            if view.open_anim.value() > 1.001 {
                saw_overshoot = true;
                assert_eq!(view.open_progress(), 1.0);
                view.layout(&config, &toasts, now, phys_w, phys_h, 1.0, &mut text);
                assert!(view.icon_rects()[0].0.width > settled_icon.width);
                break;
            }
        }
        assert!(saw_overshoot, "expected spring open animation to overshoot 1.0");
    }

    #[test]
    fn preferred_height_respects_max_visible_hide_body_and_show_countdown() {
        let t0 = Instant::now();
        let make_notif = |id: u32| Notification {
            id,
            app_name: "Chat".to_string(),
            summary: "Summary".to_string(),
            body: "Body line".to_string(),
            urgency: Urgency::Normal,
            resident: false,
            actions: vec![],
            icon_rgba: None,
            internal: false,
            created_at: t0,
            expires_at: Some(t0 + Duration::from_secs(5)),
            timeout_duration: Some(Duration::from_secs(5)),
            diagnostic: None,
        };
        let toasts = vec![make_notif(1), make_notif(2), make_notif(3)];

        let default_cfg = NotificationsConfig::default();
        let full_h = NotificationStackView::preferred_height_for_config(&toasts, &default_cfg);

        // Hiding body reduces each of the 3 toasts by 34 logical px.
        let hide_body_cfg = NotificationsConfig { hide_body: true, ..default_cfg.clone() };
        let no_body_h = NotificationStackView::preferred_height_for_config(&toasts, &hide_body_cfg);
        assert_eq!(full_h - no_body_h, 3 * 34);

        // Hiding countdown reduces each of the 3 toasts by 8 logical px.
        let no_cd_cfg = NotificationsConfig { show_countdown: false, ..default_cfg.clone() };
        let no_cd_h = NotificationStackView::preferred_height_for_config(&toasts, &no_cd_cfg);
        assert_eq!(full_h - no_cd_h, 3 * 8);

        // max_visible caps the rendered count.
        let max_two_cfg = NotificationsConfig { max_visible: 2, ..default_cfg.clone() };
        let two_cfg_h = NotificationStackView::preferred_height_for_config(&toasts, &max_two_cfg);
        let two_slice_h =
            NotificationStackView::preferred_height_for_config(&toasts[..2], &default_cfg);
        assert_eq!(two_cfg_h, two_slice_h);
        assert!(two_cfg_h < full_h);
    }

    #[test]
    fn countdown_fraction_freezes_on_hover_and_resumes_without_jump() {
        let config = ShellConfig::default();
        let t0 = Instant::now();
        let total = Duration::from_secs(5);
        let n1 = Notification {
            id: 1,
            app_name: "Chat".to_string(),
            summary: "Existing toast".to_string(),
            body: String::new(),
            urgency: Urgency::Normal,
            resident: false,
            actions: vec![],
            icon_rgba: None,
            internal: false,
            created_at: t0,
            expires_at: Some(t0 + total),
            timeout_duration: Some(total),
            diagnostic: None,
        };
        // Newly arrived toast created after hover began.
        let t_pause = t0 + Duration::from_secs(2);
        let t_new = t0 + Duration::from_secs(3);
        let n2 = Notification {
            id: 2,
            app_name: "Mail".to_string(),
            summary: "Arrived during pause".to_string(),
            body: String::new(),
            urgency: Urgency::Normal,
            resident: false,
            actions: vec![],
            icon_rgba: None,
            internal: false,
            created_at: t_new,
            expires_at: Some(t_new + total),
            timeout_duration: Some(total),
            diagnostic: None,
        };

        let toasts = vec![n1.clone(), n2.clone()];
        let phys_w = config.notifications.width as f32;
        let phys_h =
            NotificationStackView::preferred_height_for_config(&toasts, &config.notifications)
                as f32;
        let mut text = TextEngine::new();
        let mut view = NotificationStackView::new();
        let offsets = HashMap::new();

        let extract_fill_widths = |view: &NotificationStackView| -> Vec<f32> {
            view.last_layout()
                .draw_ops
                .iter()
                .filter_map(|op| match op {
                    DrawOp::RoundedRect { rect, style }
                        if (rect.height - PROGRESS_H_LOGICAL).abs() < 0.1
                            && style.fill == config.theme.highlight =>
                    {
                        Some(rect.width)
                    }
                    _ => None,
                })
                .collect()
        };

        // At t_pause (2s elapsed of 5s => 60% remaining), pause starts.
        view.layout_with_pause(
            &config,
            &toasts,
            t_pause,
            Some(t_pause),
            &offsets,
            phys_w,
            phys_h,
            1.0,
            &mut text,
        );
        let paused_at_start = extract_fill_widths(&view);
        assert_eq!(paused_at_start.len(), 2);

        // Advance wall clock by 2s while paused: n1 stays frozen at 60%, n2 (created_at > paused_at)
        // samples at n2.created_at => 100% remaining.
        let t_later = t0 + Duration::from_secs(4);
        view.layout_with_pause(
            &config,
            &toasts,
            t_later,
            Some(t_pause),
            &offsets,
            phys_w,
            phys_h,
            1.0,
            &mut text,
        );
        let paused_later = extract_fill_widths(&view);
        assert_eq!(paused_later.len(), 2);
        assert!((paused_later[0] - paused_at_start[0]).abs() < 1e-3);
        assert!((paused_later[1] - paused_at_start[1]).abs() < 1e-3);
        assert!(paused_later[1] > paused_later[0]);

        // Resume at t_later: n1 accrued (t_later - t_pause) = 2s, n2 accrued (t_later - n2.created_at) = 1s.
        let mut resumed_offsets = HashMap::new();
        resumed_offsets.insert((n1.id, n1.created_at), t_later.saturating_duration_since(t_pause));
        resumed_offsets
            .insert((n2.id, n2.created_at), t_later.saturating_duration_since(n2.created_at));
        view.layout_with_pause(
            &config,
            &toasts,
            t_later,
            None,
            &resumed_offsets,
            phys_w,
            phys_h,
            1.0,
            &mut text,
        );
        let right_after_resume = extract_fill_widths(&view);
        assert_eq!(right_after_resume.len(), 2);
        assert!((right_after_resume[0] - paused_later[0]).abs() < 1e-3);
        assert!((right_after_resume[1] - paused_later[1]).abs() < 1e-3);

        // 1s after resume, both bars shrink smoothly.
        view.layout_with_pause(
            &config,
            &toasts,
            t_later + Duration::from_secs(1),
            None,
            &resumed_offsets,
            phys_w,
            phys_h,
            1.0,
            &mut text,
        );
        let after_one_sec = extract_fill_widths(&view);
        assert!(after_one_sec[0] < right_after_resume[0]);
        assert!(after_one_sec[1] < right_after_resume[1]);
    }

    #[test]
    fn layout_respects_configured_width_and_hide_body() {
        let mut config = ShellConfig::default();
        config.notifications.width = 420;
        let t0 = Instant::now();
        let n1 = Notification {
            id: 1,
            app_name: "Chat".to_string(),
            summary: "New message".to_string(),
            body: "Hidden body check".to_string(),
            urgency: Urgency::Normal,
            resident: false,
            actions: vec![],
            icon_rgba: None,
            internal: false,
            created_at: t0,
            expires_at: None,
            timeout_duration: None,
            diagnostic: None,
        };
        let toasts = vec![n1];
        let mut text = TextEngine::new();
        let mut view = NotificationStackView::new();

        let phys_w = config.notifications.width as f32;
        let phys_h_with_body =
            NotificationStackView::preferred_height_for_config(&toasts, &config.notifications)
                as f32;
        view.layout_with_pause(
            &config,
            &toasts,
            t0,
            None,
            &HashMap::new(),
            phys_w,
            phys_h_with_body,
            1.0,
            &mut text,
        );

        let card_rect = view
            .last_layout()
            .hit_rects
            .first()
            .expect("card hit rect")
            .rect;
        assert!((card_rect.width - 420.0).abs() < 0.5);
        let text_count_with_body = view
            .last_layout()
            .draw_ops
            .iter()
            .filter(|op| matches!(op, DrawOp::Text { .. }))
            .count();
        assert_eq!(text_count_with_body, 6);
        assert!(view.last_layout().draw_ops.iter().any(|op| matches!(
            op,
            DrawOp::Text { color, .. } if *color == config.theme.secondary_text
        )));

        config.notifications.hide_body = true;
        let phys_h_no_body =
            NotificationStackView::preferred_height_for_config(&toasts, &config.notifications)
                as f32;
        view.layout_with_pause(
            &config,
            &toasts,
            t0,
            None,
            &HashMap::new(),
            phys_w,
            phys_h_no_body,
            1.0,
            &mut text,
        );
        let text_count_no_body = view
            .last_layout()
            .draw_ops
            .iter()
            .filter(|op| matches!(op, DrawOp::Text { .. }))
            .count();
        assert_eq!(text_count_no_body, 5);
        assert!(!view.last_layout().draw_ops.iter().any(|op| matches!(
            op,
            DrawOp::Text { color, .. } if *color == config.theme.secondary_text
        )));
    }

    #[test]
    fn action_buttons_preserve_20_char_labels_and_wrap_four_buttons_within_width() {
        let config = ShellConfig::default();
        let t0 = Instant::now();

        let single_row_notif = Notification {
            id: 1,
            app_name: "Monitor".to_string(),
            summary: "External display connected".to_string(),
            body: "Choose display mode".to_string(),
            urgency: Urgency::Normal,
            resident: false,
            actions: vec![
                NotificationAction { key: "extend".to_string(), label: "Extend".to_string() },
                NotificationAction { key: "mirror".to_string(), label: "Mirror".to_string() },
            ],
            icon_rgba: None,
            internal: true,
            created_at: t0,
            expires_at: None,
            timeout_duration: None,
            diagnostic: None,
        };
        let four_action_notif = Notification {
            actions: vec![
                NotificationAction { key: "extend".to_string(), label: "Extend".to_string() },
                NotificationAction { key: "mirror".to_string(), label: "Mirror".to_string() },
                NotificationAction {
                    key: "external".to_string(),
                    label: "External Only".to_string(),
                },
                NotificationAction {
                    key: "settings".to_string(),
                    label: "Display Settings".to_string(),
                },
            ],
            ..single_row_notif.clone()
        };

        let one_row_h = NotificationStackView::preferred_height(&[single_row_notif]);
        let two_row_h =
            NotificationStackView::preferred_height(std::slice::from_ref(&four_action_notif));
        assert!(two_row_h > one_row_h);

        let mut text = TextEngine::new();
        let mut view = NotificationStackView::new();
        let phys_w = TOAST_LOGICAL_W as f32;
        let phys_h = two_row_h as f32;
        view.layout(&config, &[four_action_notif.clone()], t0, phys_w, phys_h, 1.0, &mut text);

        // 1 card hit rect + 1 close button hit rect + 4 action button hit rects.
        assert_eq!(view.last_layout().hit_rects.len(), 6);
        let btn_rects = &view.last_layout().hit_rects[2..];
        let expected_keys = ["extend", "mirror", "external", "settings"];
        for (hr, expected_key) in btn_rects.iter().zip(expected_keys) {
            assert!(hr.rect.x >= 0.0);
            assert!(hr.rect.y >= 0.0);
            assert!(hr.rect.x + hr.rect.width <= phys_w);
            assert!(hr.rect.y + hr.rect.height <= phys_h);
            assert_eq!(
                view.hit_test(hr.rect.x + hr.rect.width * 0.5, hr.rect.y + hr.rect.height * 0.5),
                Some(ToastAction::Invoke { id: 1, key: expected_key.to_string() }),
            );
        }
        assert!(
            btn_rects
                .iter()
                .any(|hr| hr.rect.y > btn_rects[0].rect.y + 1.0),
            "expected fourth action button to wrap onto a second row"
        );

        // Verify 20-char cap preserves "Display Settings" without truncation in build_toast_card.
        assert_eq!(
            sanitize_and_truncate("Display Settings", ACTION_LABEL_MAX_CHARS),
            "Display Settings"
        );
        let action_hits: Vec<_> = four_action_notif
            .actions
            .iter()
            .enumerate()
            .map(|(i, a)| (HitId(i as u64 + 10), a))
            .collect();
        let card = build_toast_card(
            &config.theme,
            &config.notifications,
            &four_action_notif,
            t0,
            None,
            &HashMap::new(),
            HitId(1),
            Some(HitId(2)),
            None,
            None,
            &action_hits,
            1.0,
            1.0,
        );
        fn collect_texts(node: &UiNode, out: &mut Vec<String>) {
            match &node.content {
                UiContent::Container(children) => {
                    for child in children {
                        collect_texts(child, out);
                    }
                }
                UiContent::Text(spec) | UiContent::Icon(spec) => out.push(spec.text.clone()),
                UiContent::SvgIcon { .. } => {}
            }
        }
        let mut rendered_texts = Vec::new();
        collect_texts(&card, &mut rendered_texts);
        assert!(rendered_texts.iter().any(|t| t == "Display Settings"));
    }

    #[test]
    fn single_row_action_toast_height_unchanged() {
        let t0 = Instant::now();
        let no_actions = Notification {
            id: 1,
            app_name: "System".to_string(),
            summary: "Update ready".to_string(),
            body: String::new(),
            urgency: Urgency::Normal,
            resident: false,
            actions: vec![],
            icon_rgba: None,
            internal: false,
            created_at: t0,
            expires_at: None,
            timeout_duration: None,
            diagnostic: None,
        };
        let two_short_actions = Notification {
            actions: vec![
                NotificationAction { key: "reply".to_string(), label: "Reply".to_string() },
                NotificationAction { key: "mute".to_string(), label: "Mute".to_string() },
            ],
            ..no_actions.clone()
        };

        let base_h = NotificationStackView::preferred_height(&[no_actions]);
        let with_actions_h = NotificationStackView::preferred_height(&[two_short_actions]);
        assert_eq!(with_actions_h - base_h, 34);
    }

    #[test]
    fn diagnostic_toast_increases_height_and_hit_tests_actions() {
        use crate::notifications::NotificationDiagnostic;

        let config = ShellConfig::default();
        let t0 = Instant::now();
        let base_notif = Notification {
            id: 10,
            app_name: "System Health".to_string(),
            summary: "CPU Thermal Throttling (96°C)".to_string(),
            body: String::new(),
            urgency: Urgency::Critical,
            resident: false,
            actions: vec![
                NotificationAction { key: "dismiss".to_string(), label: "Dismiss".to_string() },
                NotificationAction {
                    key: "monitor".to_string(),
                    label: "Open Monitor (CPU)".to_string(),
                },
            ],
            icon_rgba: None,
            internal: true,
            created_at: t0,
            expires_at: None,
            timeout_duration: None,
            diagnostic: None,
        };
        let diag_notif = Notification {
            diagnostic: Some(NotificationDiagnostic {
                badge: "CRITICAL".to_string(),
                trigger_label: "TRIGGER".to_string(),
                trigger_value: "PROCHOT · 96°C (exceeds max limit)".to_string(),
                offender_label: "TOP PROCESS".to_string(),
                offender_value: "cargo-rustc-worker (198% CPU)".to_string(),
            }),
            ..base_notif.clone()
        };

        let base_h = NotificationStackView::preferred_height(&[base_notif]);
        let diag_h = NotificationStackView::preferred_height(&[diag_notif.clone()]);
        assert_eq!(diag_h - base_h, DIAGNOSTIC_BOX_HEIGHT_LOGICAL);

        let mut text = TextEngine::new();
        let mut view = NotificationStackView::new();
        let phys_w = TOAST_LOGICAL_W as f32;
        let phys_h = diag_h as f32;
        view.layout(&config, &[diag_notif], t0, phys_w, phys_h, 1.0, &mut text);

        // 1 card hit rect + 2 action button hit rects.
        assert_eq!(view.last_layout().hit_rects.len(), 3);
        let card_hr = &view.last_layout().hit_rects[0];
        let dismiss_hr = &view.last_layout().hit_rects[1];
        let monitor_hr = &view.last_layout().hit_rects[2];

        // Action buttons are right-aligned with dismiss before primary action.
        assert!(dismiss_hr.rect.x < monitor_hr.rect.x);
        assert!(monitor_hr.rect.x + monitor_hr.rect.width > phys_w * 0.5);

        assert_eq!(
            view.hit_test(
                dismiss_hr.rect.x + dismiss_hr.rect.width * 0.5,
                dismiss_hr.rect.y + dismiss_hr.rect.height * 0.5,
            ),
            Some(ToastAction::Invoke { id: 10, key: "dismiss".to_string() })
        );
        assert_eq!(
            view.hit_test(
                monitor_hr.rect.x + monitor_hr.rect.width * 0.5,
                monitor_hr.rect.y + monitor_hr.rect.height * 0.5,
            ),
            Some(ToastAction::Invoke { id: 10, key: "monitor".to_string() })
        );
        // Clicking near top-left of card (away from buttons) dismisses the toast.
        assert_eq!(
            view.hit_test(card_hr.rect.x + 20.0, card_hr.rect.y + 12.0),
            Some(ToastAction::Dismiss(10))
        );

        // Verify badge pill, diagnostic box, primary highlight fill, and transparent dismiss button.
        let rounded: Vec<_> = view
            .last_layout()
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::RoundedRect { rect, style } => Some((*rect, *style)),
                _ => None,
            })
            .collect();
        assert!(rounded
            .iter()
            .any(|(_, s)| s.fill == with_alpha(config.theme.danger, 38)));
        assert!(rounded.iter().any(
            |(_, s)| s.fill == config.theme.background && s.border_color == config.theme.accent
        ));
        assert!(rounded
            .iter()
            .any(|(_, s)| s.fill == config.theme.highlight));
        assert!(rounded
            .iter()
            .any(|(r, s)| (r.x - dismiss_hr.rect.x).abs() < 0.5 && s.fill.a == 0));
    }

    #[test]
    fn fallback_icon_tile_and_close_button_hit_test_dismiss() {
        let config = ShellConfig::default();
        let t0 = Instant::now();
        let make = |id: u32, app: &str, urgency: Urgency| Notification {
            id,
            app_name: app.to_string(),
            summary: "Alert".to_string(),
            body: "Details".to_string(),
            urgency,
            resident: false,
            actions: vec![NotificationAction {
                key: "open".to_string(),
                label: "Open".to_string(),
            }],
            icon_rgba: None,
            internal: false,
            created_at: t0,
            expires_at: None,
            timeout_duration: None,
            diagnostic: None,
        };

        let normal = make(1, "Chat", Urgency::Normal);
        let capture = make(2, "tema-shell", Urgency::Normal);
        let critical = make(3, "Battery", Urgency::Critical);
        assert_eq!(fallback_icon_glyph(&normal), "\u{f009a}");
        assert_eq!(fallback_icon_glyph(&capture), "\u{f044a}");
        assert_eq!(fallback_icon_glyph(&critical), "\u{f0026}");

        let mut text = TextEngine::new();
        let mut view = NotificationStackView::new();
        let phys_w = TOAST_LOGICAL_W as f32;
        let phys_h = NotificationStackView::preferred_height(std::slice::from_ref(&normal)) as f32;
        view.layout(&config, &[normal], t0, phys_w, phys_h, 1.0, &mut text);

        assert!(view.icon_rects().is_empty());
        // 34x34 fallback icon tile RoundedRect with radius TOAST_ICON_RADIUS_LOGICAL.
        assert!(view.last_layout().draw_ops.iter().any(|op| matches!(
            op,
            DrawOp::RoundedRect { rect, style }
                if (rect.width - ICON_SIZE_LOGICAL).abs() < 0.5
                    && (rect.height - ICON_SIZE_LOGICAL).abs() < 0.5
                    && (style.radius - TOAST_ICON_RADIUS_LOGICAL).abs() < 0.1
        )));

        // hit_rects: [0] card, [1] close button, [2] Open action button.
        assert_eq!(view.last_layout().hit_rects.len(), 3);
        let close_hr = &view.last_layout().hit_rects[1];
        let action_hr = &view.last_layout().hit_rects[2];
        assert_eq!(
            view.hit_test(
                close_hr.rect.x + close_hr.rect.width * 0.5,
                close_hr.rect.y + close_hr.rect.height * 0.5,
            ),
            Some(ToastAction::Dismiss(1))
        );
        assert_eq!(
            view.hit_test(
                action_hr.rect.x + action_hr.rect.width * 0.5,
                action_hr.rect.y + action_hr.rect.height * 0.5,
            ),
            Some(ToastAction::Invoke { id: 1, key: "open".to_string() })
        );
    }

    #[test]
    fn set_hover_and_clear_hover_report_changes() {
        let config = ShellConfig::default();
        let t0 = Instant::now();
        let notif = Notification {
            id: 7,
            app_name: "Chat".to_string(),
            summary: "Ping".to_string(),
            body: String::new(),
            urgency: Urgency::Normal,
            resident: false,
            actions: vec![NotificationAction {
                key: "reply".to_string(),
                label: "Reply".to_string(),
            }],
            icon_rgba: None,
            internal: false,
            created_at: t0,
            expires_at: None,
            timeout_duration: None,
            diagnostic: None,
        };

        let mut text = TextEngine::new();
        let mut view = NotificationStackView::new();
        let phys_w = TOAST_LOGICAL_W as f32;
        let phys_h = NotificationStackView::preferred_height(std::slice::from_ref(&notif)) as f32;
        view.layout(&config, std::slice::from_ref(&notif), t0, phys_w, phys_h, 1.0, &mut text);

        let close_hr = view.last_layout().hit_rects[1].clone();
        let reply_hr = view.last_layout().hit_rects[2].clone();

        // Moving onto close button changes hover; staying on it returns false.
        assert!(view.set_hover(
            close_hr.rect.x + close_hr.rect.width * 0.5,
            close_hr.rect.y + close_hr.rect.height * 0.5,
        ));
        assert!(!view.set_hover(
            close_hr.rect.x + close_hr.rect.width * 0.5,
            close_hr.rect.y + close_hr.rect.height * 0.5,
        ));

        // Re-layout reflects hovered close button fill and brightened card border.
        view.layout(&config, std::slice::from_ref(&notif), t0, phys_w, phys_h, 1.0, &mut text);
        assert!(view.last_layout().draw_ops.iter().any(|op| matches!(
            op,
            DrawOp::RoundedRect { style, .. }
                if style.fill == with_alpha(config.theme.surface, 220)
        )));
        assert!(view.last_layout().draw_ops.iter().any(|op| matches!(
            op,
            DrawOp::RoundedRect { style, .. }
                if style.border_color == with_alpha(config.theme.accent, 215)
        )));

        // Moving onto action button changes hover; clearing hover returns true then false.
        assert!(view.set_hover(
            reply_hr.rect.x + reply_hr.rect.width * 0.5,
            reply_hr.rect.y + reply_hr.rect.height * 0.5,
        ));
        assert!(view.clear_hover());
        assert!(!view.clear_hover());
    }

    #[test]
    fn format_relative_age_formats_now_seconds_minutes_and_hours() {
        let t0 = Instant::now();
        assert_eq!(format_relative_age(t0, t0), "now");
        assert_eq!(format_relative_age(t0, t0 + Duration::from_secs(4)), "now");
        assert_eq!(format_relative_age(t0, t0 + Duration::from_secs(5)), "5s");
        assert_eq!(format_relative_age(t0, t0 + Duration::from_secs(59)), "59s");
        assert_eq!(format_relative_age(t0, t0 + Duration::from_secs(60)), "1m");
        assert_eq!(format_relative_age(t0, t0 + Duration::from_secs(3599)), "59m");
        assert_eq!(format_relative_age(t0, t0 + Duration::from_secs(3600)), "1h");
        assert_eq!(format_relative_age(t0, t0 + Duration::from_secs(7200)), "2h");
    }
}
