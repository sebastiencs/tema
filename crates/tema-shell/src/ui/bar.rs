use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, Size, Style,
};

use crate::{
    audio::AudioState,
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
    audio: AudioState,
    audio_hit_steps: HashMap<HitId, u8>,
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
            audio: AudioState::default(),
            audio_hit_steps: HashMap::new(),
        }
    }

    /// Update the live PipeWire [`AudioState`] snapshot rendered by `BarModule::Audio`.
    pub fn set_audio_state(&mut self, state: AudioState) {
        self.audio = state;
    }

    /// Return the currently hovered pill [`HitId`], if any.
    pub fn hovered(&self) -> Option<HitId> {
        self.hovered
    }

    /// Return the clamped scroll step (`1..=100`) if `id` corresponds to an audio pill.
    pub fn audio_step_for_hit(&self, id: HitId) -> Option<u8> {
        self.audio_hit_steps.get(&id).copied()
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
        self.audio_hit_steps.clear();
        let mut next_hit_id = 1_u64;
        let mut active_ids = HashSet::new();
        let mut audio_hit_steps = std::mem::take(&mut self.audio_hit_steps);

        let left = self.build_section(
            &bar_cfg.left,
            config,
            bar_cfg,
            output_name,
            phys_h,
            scale,
            &mut next_hit_id,
            &mut active_ids,
            &mut audio_hit_steps,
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
            &mut audio_hit_steps,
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
            &mut audio_hit_steps,
        );
        self.audio_hit_steps = audio_hit_steps;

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
        audio_hit_steps: &mut HashMap<HitId, u8>,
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
                    audio_hit_steps,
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
        audio_hit_steps: &mut HashMap<HitId, u8>,
    ) -> UiNode {
        let hit_id = HitId(*next_hit_id);
        *next_hit_id += 1;
        active_ids.insert(hit_id);
        if let Some(step) = find_audio_step(module) {
            audio_hit_steps.insert(hit_id, step);
        }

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
                    .map(|child| {
                        build_inner_module_node(child, &self.audio, config, output_name, scale)
                    })
                    .collect(),
            ),
            other => {
                (0.0, vec![build_inner_module_node(other, &self.audio, config, output_name, scale)])
            }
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

fn find_audio_step(module: &BarModule) -> Option<u8> {
    match module {
        BarModule::Audio { step } => Some((*step).clamp(1, 100) as u8),
        BarModule::Pill { children, .. } => children.iter().find_map(find_audio_step),
        _ => None,
    }
}

fn build_inner_module_node(
    module: &BarModule,
    audio: &AudioState,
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
                    .map(|child| build_inner_module_node(child, audio, config, output_name, scale))
                    .collect(),
            ),
        };
    }

    let (label, color) = module_label_and_color(module, audio, config, output_name);
    UiNode {
        style: Style::default(),
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Text(TextSpec {
            text: label,
            font_family: config.theme.font.clone(),
            font_size_px: 12.0 * scale,
            bold: false,
            color,
        }),
    }
}

fn module_label_and_color(
    module: &BarModule,
    audio: &AudioState,
    config: &ShellConfig,
    output_name: &str,
) -> (String, Rgba) {
    match module {
        BarModule::Tray => ("Tray".to_string(), config.theme.text),
        BarModule::Workspaces { count, .. } => {
            let n = (*count).clamp(1, 9);
            let text = (1..=n)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join("  ");
            (text, config.theme.text)
        }
        BarModule::Title => {
            let text = if output_name.is_empty() {
                "tema-shell".to_string()
            } else {
                output_name.to_string()
            };
            (text, config.theme.text)
        }
        BarModule::Media => ("Media".to_string(), config.theme.text),
        BarModule::Stats { .. } => ("Stats".to_string(), config.theme.text),
        BarModule::Audio { .. } => match audio.default_sink() {
            Some(sink) if sink.muted => ("Muted".to_string(), config.theme.muted),
            Some(sink) => (format!("{}%", sink.volume_pct), config.theme.text),
            None => ("--%".to_string(), config.theme.muted),
        },
        BarModule::Battery { .. } => ("Battery".to_string(), config.theme.text),
        BarModule::Clock { .. } => ("Clock".to_string(), config.theme.text),
        BarModule::ControlCenter => ("Control".to_string(), config.theme.text),
        BarModule::Pill { .. } => (String::new(), config.theme.text),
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

    #[test]
    fn bar_view_formats_audio_volume_and_muted_state() {
        use crate::audio::AudioDevice;

        let config = ShellConfig::default();
        let bar_cfg = config.bar_for_output(Some("eDP-1"));
        let mut text = TextEngine::new();
        let mut bar = BarView::new();

        // Unavailable state formats as "--%" in muted color.
        assert_eq!(
            module_label_and_color(
                &BarModule::Audio { step: 3 },
                &AudioState::default(),
                &config,
                "eDP-1",
            ),
            ("--%".to_string(), config.theme.muted)
        );
        bar.layout(&config, &bar_cfg, "eDP-1", 1280.0, 38.0, 1.0, &mut text);
        // Default config: 3 left + 1 center + [Stats, Pill(Audio, Battery), Clock, ControlCenter]
        // Pill(Audio, Battery) is hit_rects[5] (1-indexed HitId(6)).
        assert_eq!(bar.last_layout().hit_rects.len(), 8);
        let audio_pill_id = bar.last_layout().hit_rects[5].id;
        assert_eq!(bar.audio_step_for_hit(audio_pill_id), Some(3));
        assert_eq!(bar.audio_step_for_hit(bar.last_layout().hit_rects[0].id), None);
        assert!(bar
            .last_layout()
            .draw_ops
            .iter()
            .any(|op| matches!(op, DrawOp::Text { color, .. } if *color == config.theme.muted)));

        // Unmuted sink formats as "<pct>%" in primary text color.
        let unmuted_state = AudioState {
            available: true,
            default_sink_name: Some("sink-1".to_string()),
            default_source_name: None,
            sinks: vec![AudioDevice {
                id: 42,
                name: "sink-1".to_string(),
                description: "Speakers".to_string(),
                is_sink: true,
                volume_pct: 68,
                muted: false,
                channels: 2,
            }],
            sources: Vec::new(),
        };
        assert_eq!(
            module_label_and_color(&BarModule::Audio { step: 3 }, &unmuted_state, &config, "eDP-1",),
            ("68%".to_string(), config.theme.text)
        );
        bar.set_audio_state(unmuted_state.clone());
        bar.layout(&config, &bar_cfg, "eDP-1", 1280.0, 38.0, 1.0, &mut text);
        assert!(!bar
            .last_layout()
            .draw_ops
            .iter()
            .any(|op| matches!(op, DrawOp::Text { color, .. } if *color == config.theme.muted)));

        // Muted sink formats as "Muted" in muted color.
        let mut muted_state = unmuted_state;
        muted_state.sinks[0].muted = true;
        assert_eq!(
            module_label_and_color(&BarModule::Audio { step: 3 }, &muted_state, &config, "eDP-1",),
            ("Muted".to_string(), config.theme.muted)
        );
        bar.set_audio_state(muted_state);
        bar.layout(&config, &bar_cfg, "eDP-1", 1280.0, 38.0, 1.0, &mut text);
        assert!(bar
            .last_layout()
            .draw_ops
            .iter()
            .any(|op| matches!(op, DrawOp::Text { color, .. } if *color == config.theme.muted)));

        // hovered() accessor and standalone Audio step clamping (0 -> 1, 250 -> 100).
        let now = Instant::now();
        assert_eq!(bar.hovered(), None);
        assert!(bar.set_hovered(Some(audio_pill_id), now));
        assert_eq!(bar.hovered(), Some(audio_pill_id));

        let mut custom_cfg = bar_cfg;
        custom_cfg.right = vec![BarModule::Audio { step: 0 }, BarModule::Audio { step: 250 }];
        bar.layout(&config, &custom_cfg, "eDP-1", 1280.0, 38.0, 1.0, &mut text);
        let rects = &bar.last_layout().hit_rects;
        assert_eq!(bar.audio_step_for_hit(rects[rects.len() - 2].id), Some(1));
        assert_eq!(bar.audio_step_for_hit(rects[rects.len() - 1].id), Some(100));

        // Rebuilding without audio clears previous audio_hit_steps entries.
        custom_cfg.right = vec![BarModule::Clock { format: "%H:%M".to_string() }];
        bar.layout(&config, &custom_cfg, "eDP-1", 1280.0, 38.0, 1.0, &mut text);
        assert_eq!(bar.audio_step_for_hit(audio_pill_id), None);
    }
}
