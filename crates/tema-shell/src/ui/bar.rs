use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, Size, Style,
};

use crate::{
    config::{BarConfig, BarModule, Rgba, ShellConfig},
    render::{GlesRenderer, RoundedRectStyle, TextEngine},
    ui::{
        anim::{lerp_rgba, AnimFloat, CubicBezier},
        layout::{compute_layout, HitId, LayoutOutput, TextSpec, UiBackground, UiContent, UiNode},
    },
};

const HOVER_DURATION: Duration = Duration::from_millis(120);

/// Stateful styled bar view owning per-pill hover animations and the latest `taffy` layout.
pub struct BarView {
    hovered: Option<HitId>,
    hover_anims: HashMap<HitId, AnimFloat>,
    last_layout: LayoutOutput,
}

impl Default for BarView {
    fn default() -> Self {
        Self::new()
    }
}

impl BarView {
    /// Create an unhovered [`BarView`] with an empty layout.
    pub fn new() -> Self {
        Self {
            hovered: None,
            hover_anims: HashMap::new(),
            last_layout: LayoutOutput::default(),
        }
    }

    /// Update the hovered pill [`HitId`], starting 120 ms `EASE_OUT_CUBIC` border transitions.
    ///
    /// Returns `true` if the hovered state changed and a redraw is needed.
    pub fn set_hovered(&mut self, hit: Option<HitId>, now: Instant) -> bool {
        if self.hovered == hit {
            return false;
        }
        if let Some(prev) = self.hovered {
            if let Some(anim) = self.hover_anims.get_mut(&prev) {
                anim.set_target(0.0, now);
            }
        }
        if let Some(next) = hit {
            let anim = self.hover_anims.entry(next).or_insert_with(|| {
                AnimFloat::new(0.0, HOVER_DURATION, CubicBezier::EASE_OUT_CUBIC)
            });
            anim.set_target(1.0, now);
        }
        self.hovered = hit;
        true
    }

    /// Advance all active hover interpolators to `now`, returning `true` if any value changed.
    pub fn step_animations(&mut self, now: Instant) -> bool {
        let mut changed = false;
        for anim in self.hover_anims.values_mut() {
            if anim.step(now) {
                changed = true;
            }
        }
        self.hover_anims
            .retain(|_, anim| anim.is_active() || anim.value() > 0.0);
        changed
    }

    /// Whether any pill hover transition is currently animating.
    pub fn has_active_animations(&self) -> bool {
        self.hover_anims.values().any(AnimFloat::is_active)
    }

    /// Compute the bar's `taffy` layout for `(phys_w, phys_h)` at `scale` and store it.
    #[allow(clippy::too_many_arguments)]
    pub fn layout(
        &mut self,
        config: &ShellConfig,
        bar_cfg: &BarConfig,
        output_name: &str,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        text: &mut TextEngine,
    ) {
        let mut next_hit_id = 1_u64;
        let mut active_ids = HashSet::new();

        let left = self.build_section(
            &bar_cfg.left,
            config,
            bar_cfg,
            output_name,
            phys_h,
            scale,
            &mut next_hit_id,
            &mut active_ids,
        );
        let center = self.build_section(
            &bar_cfg.center,
            config,
            bar_cfg,
            output_name,
            phys_h,
            scale,
            &mut next_hit_id,
            &mut active_ids,
        );
        let right = self.build_section(
            &bar_cfg.right,
            config,
            bar_cfg,
            output_name,
            phys_h,
            scale,
            &mut next_hit_id,
            &mut active_ids,
        );

        let pad_x = 12.0 * scale;
        let root = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                justify_content: JustifyContent::SPACE_BETWEEN,
                align_items: AlignItems::CENTER,
                box_sizing: BoxSizing::BorderBox,
                size: Size {
                    width: Dimension::length(phys_w.max(1.0)),
                    height: Dimension::length(phys_h.max(1.0)),
                },
                padding: taffy::Rect {
                    left: LengthPercentage::length(pad_x),
                    right: LengthPercentage::length(pad_x),
                    top: LengthPercentage::ZERO,
                    bottom: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![left, center, right]),
        };

        self.last_layout = compute_layout(&root, phys_w.max(1.0), phys_h.max(1.0), text);

        if let Some(h) = self.hovered {
            if !active_ids.contains(&h) {
                self.hovered = None;
            }
        }
        self.hover_anims.retain(|id, _| active_ids.contains(id));
    }

    /// Recompute layout and paint all bar primitives with `renderer`.
    #[allow(clippy::too_many_arguments)]
    pub fn build_and_render(
        &mut self,
        config: &ShellConfig,
        bar_cfg: &BarConfig,
        output_name: &str,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
    ) {
        self.layout(config, bar_cfg, output_name, phys_w, phys_h, scale, text);
        self.last_layout.paint(renderer, text);
    }

    /// Return the topmost interactive pill [`HitId`] at physical coordinates `(phys_x, phys_y)`.
    pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<HitId> {
        self.last_layout.hit_test(phys_x, phys_y)
    }

    /// Access the most recently computed [`LayoutOutput`].
    pub fn last_layout(&self) -> &LayoutOutput {
        &self.last_layout
    }

    #[allow(clippy::too_many_arguments)]
    fn build_section(
        &self,
        modules: &[BarModule],
        config: &ShellConfig,
        bar_cfg: &BarConfig,
        output_name: &str,
        phys_h: f32,
        scale: f32,
        next_hit_id: &mut u64,
        active_ids: &mut HashSet<HitId>,
    ) -> UiNode {
        let children = modules
            .iter()
            .map(|module| {
                self.build_pill_node(
                    module,
                    config,
                    bar_cfg,
                    output_name,
                    phys_h,
                    scale,
                    next_hit_id,
                    active_ids,
                )
            })
            .collect();

        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                gap: Size {
                    width: LengthPercentage::length(8.0 * scale),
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
    fn build_pill_node(
        &self,
        module: &BarModule,
        config: &ShellConfig,
        bar_cfg: &BarConfig,
        output_name: &str,
        phys_h: f32,
        scale: f32,
        next_hit_id: &mut u64,
        active_ids: &mut HashSet<HitId>,
    ) -> UiNode {
        let hit_id = HitId(*next_hit_id);
        *next_hit_id += 1;
        active_ids.insert(hit_id);

        let hover_t = self
            .hover_anims
            .get(&hit_id)
            .map(AnimFloat::value)
            .unwrap_or(0.0);
        let border_color = lerp_rgba(config.theme.accent, config.theme.highlight, hover_t);
        let pill_h = (phys_h - 8.0 * scale).max(1.0);
        let pill_radius = (bar_cfg.radius as f32 * scale).min(pill_h * 0.5);
        let border_width = (1.0 * scale).max(1.0);
        let pad_x = 12.0 * scale;

        let (gap, inner_nodes) = match module {
            BarModule::Pill { spacing, children } => (
                (*spacing as f32) * scale,
                children
                    .iter()
                    .map(|child| build_inner_module_node(child, config, output_name, scale))
                    .collect(),
            ),
            other => (0.0, vec![build_inner_module_node(other, config, output_name, scale)]),
        };

        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                box_sizing: BoxSizing::BorderBox,
                gap: Size {
                    width: LengthPercentage::length(gap),
                    height: LengthPercentage::ZERO,
                },
                size: Size { width: Dimension::auto(), height: Dimension::length(pill_h) },
                padding: taffy::Rect {
                    left: LengthPercentage::length(pad_x),
                    right: LengthPercentage::length(pad_x),
                    top: LengthPercentage::ZERO,
                    bottom: LengthPercentage::ZERO,
                },
                border: taffy::Rect {
                    left: LengthPercentage::length(border_width),
                    right: LengthPercentage::length(border_width),
                    top: LengthPercentage::length(border_width),
                    bottom: LengthPercentage::length(border_width),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(RoundedRectStyle {
                fill: config.theme.surface,
                radius: pill_radius,
                border_width,
                border_color,
                shadow_radius: 0.0,
                shadow_offset_y: 0.0,
                shadow_color: Rgba::new(0, 0, 0, 0),
            }),
            hit_id: Some(hit_id),
            content: UiContent::Container(inner_nodes),
        }
    }
}

fn build_inner_module_node(
    module: &BarModule,
    config: &ShellConfig,
    output_name: &str,
    scale: f32,
) -> UiNode {
    if let BarModule::Pill { spacing, children } = module {
        return UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                gap: Size {
                    width: LengthPercentage::length((*spacing as f32) * scale),
                    height: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(
                children
                    .iter()
                    .map(|child| build_inner_module_node(child, config, output_name, scale))
                    .collect(),
            ),
        };
    }

    let label = module_label(module, output_name);
    UiNode {
        style: Style::default(),
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Text(TextSpec {
            text: label,
            font_family: config.theme.font.clone(),
            font_size_px: 12.0 * scale,
            bold: false,
            color: config.theme.text,
        }),
    }
}

fn module_label(module: &BarModule, output_name: &str) -> String {
    match module {
        BarModule::Tray => "Tray".to_string(),
        BarModule::Workspaces { count, .. } => {
            let n = (*count).clamp(1, 9);
            (1..=n)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join("  ")
        }
        BarModule::Title => {
            if output_name.is_empty() {
                "tema-shell".to_string()
            } else {
                output_name.to_string()
            }
        }
        BarModule::Media => "Media".to_string(),
        BarModule::Stats { .. } => "Stats".to_string(),
        BarModule::Audio { .. } => "Audio".to_string(),
        BarModule::Battery { .. } => "Battery".to_string(),
        BarModule::Clock { .. } => "Clock".to_string(),
        BarModule::ControlCenter => "Control".to_string(),
        BarModule::Pill { .. } => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::ui::layout::DrawOp};

    #[test]
    fn bar_view_builds_left_center_right_pills_and_hit_tests_hover() {
        let config = ShellConfig::default();
        let bar_cfg = config.bar_for_output(Some("eDP-1"));
        let mut text = TextEngine::new();
        let mut bar = BarView::new();

        bar.layout(&config, &bar_cfg, "eDP-1", 1280.0, 38.0, 1.0, &mut text);
        let out = bar.last_layout();

        // Default config has 3 left + 1 center + 4 right = 8 top-level pills.
        assert_eq!(out.hit_rects.len(), 8);

        let rect_count = out
            .draw_ops
            .iter()
            .filter(|op| matches!(op, DrawOp::RoundedRect { .. }))
            .count();
        assert_eq!(rect_count, 8);

        // Hit-test inside first and last pills, and outside in the padding gutter.
        let first_id = out.hit_rects[0].id;
        let first_rect = out.hit_rects[0].rect;
        let last_id = out.hit_rects[7].id;
        let last_rect = out.hit_rects[7].rect;
        assert!(first_rect.x >= 12.0);
        assert!(last_rect.x > first_rect.x);
        assert_eq!(
            bar.hit_test(first_rect.x + first_rect.width * 0.5, first_rect.y + 5.0),
            Some(first_id)
        );
        assert_eq!(
            bar.hit_test(last_rect.x + last_rect.width * 0.5, last_rect.y + 5.0),
            Some(last_id)
        );
        assert_eq!(bar.hit_test(2.0, 19.0), None);

        // Hovering first pill starts a 120 ms animation and transitions border accent -> highlight.
        let t0 = Instant::now();
        assert!(bar.set_hovered(Some(first_id), t0));
        assert!(!bar.set_hovered(Some(first_id), t0));
        assert!(bar.has_active_animations());

        assert!(bar.step_animations(t0 + Duration::from_millis(60)));
        assert!(bar.has_active_animations());

        assert!(bar.step_animations(t0 + Duration::from_millis(120)));
        assert!(!bar.has_active_animations());

        bar.layout(&config, &bar_cfg, "eDP-1", 1280.0, 38.0, 1.0, &mut text);
        match &bar.last_layout().draw_ops[0] {
            DrawOp::RoundedRect { style, .. } => {
                assert_eq!(style.border_color, config.theme.highlight)
            }
            other => panic!("expected RoundedRect first, got {other:?}"),
        }

        // Unhover animates back to accent and settles inactive.
        let t1 = t0 + Duration::from_millis(200);
        assert!(bar.set_hovered(None, t1));
        assert!(bar.has_active_animations());
        assert!(bar.step_animations(t1 + Duration::from_millis(120)));
        assert!(!bar.has_active_animations());

        bar.layout(&config, &bar_cfg, "eDP-1", 1280.0, 38.0, 1.0, &mut text);
        match &bar.last_layout().draw_ops[0] {
            DrawOp::RoundedRect { style, .. } => {
                assert_eq!(style.border_color, config.theme.accent)
            }
            other => panic!("expected RoundedRect first, got {other:?}"),
        }
    }
}
