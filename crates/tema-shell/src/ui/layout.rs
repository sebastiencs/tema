use taffy::{
    AvailableSpace, BoxSizing, Dimension, Display, ExpandedLengthPercentage,
    ExpandedLengthPercentageAuto, LengthPercentage, LengthPercentageAuto, NodeId, Size, Style,
    TaffyTree,
};

use crate::{
    config::Rgba,
    render::{GlesRenderer, GradientKind, RectF, RoundedRectStyle, ShapedText, TextEngine},
};

/// Opaque identifier for interactive hit-tested UI nodes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct HitId(pub u64);

/// Background fill/decoration drawn for a [`UiNode`].
#[derive(Clone, Debug)]
pub enum UiBackground {
    None,
    RoundedRect(RoundedRectStyle),
    Gradient { radius: f32, gradient: GradientKind },
}

/// Text leaf specification measured once per layout pass via [`TextEngine`].
#[derive(Clone, Debug)]
pub struct TextSpec {
    pub text: String,
    pub font_family: String,
    pub font_size_px: f32,
    pub bold: bool,
    pub color: Rgba,
}

/// Content carried by a [`UiNode`].
#[derive(Clone, Debug)]
pub enum UiContent {
    Container(Vec<UiNode>),
    Text(TextSpec),
}

/// Declarative UI layout node backed by `taffy`.
#[derive(Clone, Debug)]
pub struct UiNode {
    pub style: Style,
    pub background: UiBackground,
    pub hit_id: Option<HitId>,
    pub content: UiContent,
}

/// Interactive rectangle recorded in paint order.
#[derive(Clone, Debug)]
pub struct HitRect {
    pub id: HitId,
    pub rect: RectF,
}

/// Paint command emitted by [`compute_layout`] in back-to-front order.
#[derive(Clone, Debug)]
pub enum DrawOp {
    RoundedRect { rect: RectF, style: RoundedRectStyle },
    Gradient { rect: RectF, radius: f32, gradient: GradientKind },
    Text { x: f32, y: f32, shaped: ShapedText, color: Rgba },
}

/// Computed draw list and hit-test regions for a UI tree.
#[derive(Clone, Debug, Default)]
pub struct LayoutOutput {
    pub draw_ops: Vec<DrawOp>,
    pub hit_rects: Vec<HitRect>,
}

impl LayoutOutput {
    /// Return the topmost [`HitId`] containing `(x, y)`, iterating in reverse paint order.
    pub fn hit_test(&self, x: f32, y: f32) -> Option<HitId> {
        self.hit_rects.iter().rev().find_map(|hr| {
            let inside = x >= hr.rect.x
                && x < hr.rect.x + hr.rect.width
                && y >= hr.rect.y
                && y < hr.rect.y + hr.rect.height;
            inside.then_some(hr.id)
        })
    }

    /// Sync the glyph atlas once and dispatch every recorded [`DrawOp`] to `renderer`.
    pub fn paint(&self, renderer: &mut GlesRenderer, text: &mut TextEngine) {
        renderer.sync_text_atlas(text);
        for op in &self.draw_ops {
            match op {
                DrawOp::RoundedRect { rect, style } => renderer.draw_rounded_rect(*rect, *style),
                DrawOp::Gradient { rect, radius, gradient } => {
                    renderer.draw_gradient(*rect, *radius, *gradient);
                }
                DrawOp::Text { x, y, shaped, color } => renderer.draw_text(*x, *y, shaped, *color),
            }
        }
    }
}

struct BuiltNode<'a> {
    node_id: NodeId,
    ui_node: &'a UiNode,
    shaped: Option<ShapedText>,
    children: Vec<BuiltNode<'a>>,
}

fn definite_lp(lp: LengthPercentage) -> f32 {
    match lp.expand() {
        ExpandedLengthPercentage::Length(v) => v,
        _ => 0.0,
    }
}

fn definite_lpa(lpa: LengthPercentageAuto) -> Option<f32> {
    match lpa.expand() {
        ExpandedLengthPercentageAuto::Length(v) => Some(v),
        _ => None,
    }
}

fn build_taffy_tree<'a>(
    tree: &mut TaffyTree<()>,
    node: &'a UiNode,
    text: &mut TextEngine,
) -> Option<BuiltNode<'a>> {
    match &node.content {
        UiContent::Container(children) => {
            let mut built_children = Vec::with_capacity(children.len());
            let mut child_ids = Vec::with_capacity(children.len());
            for child in children {
                let built = build_taffy_tree(tree, child, text)?;
                child_ids.push(built.node_id);
                built_children.push(built);
            }
            let node_id = tree
                .new_with_children(node.style.clone(), &child_ids)
                .ok()?;
            Some(BuiltNode {
                node_id,
                ui_node: node,
                shaped: None,
                children: built_children,
            })
        }
        UiContent::Text(spec) => {
            let mut style = node.style.clone();
            let shaped = if style.display == Display::None {
                None
            } else {
                let max_width = definite_lpa(style.max_size.width)
                    .or_else(|| style.size.width.into_option())
                    .filter(|&w| w > 0.0);
                let shaped = text.shape_line(
                    &spec.text,
                    &spec.font_family,
                    spec.font_size_px,
                    spec.bold,
                    max_width,
                );
                let border_box_adj_w = if style.box_sizing == BoxSizing::BorderBox {
                    definite_lp(style.padding.left)
                        + definite_lp(style.padding.right)
                        + definite_lp(style.border.left)
                        + definite_lp(style.border.right)
                } else {
                    0.0
                };
                let border_box_adj_h = if style.box_sizing == BoxSizing::BorderBox {
                    definite_lp(style.padding.top)
                        + definite_lp(style.padding.bottom)
                        + definite_lp(style.border.top)
                        + definite_lp(style.border.bottom)
                } else {
                    0.0
                };
                if style.size.width.is_auto() {
                    style.size.width = Dimension::length(shaped.width + border_box_adj_w);
                }
                if style.size.height.is_auto() {
                    style.size.height = Dimension::length(shaped.height + border_box_adj_h);
                }
                Some(shaped)
            };
            let node_id = tree.new_leaf(style).ok()?;
            Some(BuiltNode { node_id, ui_node: node, shaped, children: Vec::new() })
        }
    }
}

fn collect_output(
    tree: &TaffyTree<()>,
    node: BuiltNode<'_>,
    parent_x: f32,
    parent_y: f32,
    out: &mut LayoutOutput,
) {
    if node.ui_node.style.display == Display::None {
        return;
    }
    let Ok(layout) = tree.layout(node.node_id) else {
        return;
    };

    let abs_x = parent_x + layout.location.x;
    let abs_y = parent_y + layout.location.y;
    let rect = RectF {
        x: abs_x,
        y: abs_y,
        width: layout.size.width,
        height: layout.size.height,
    };

    match &node.ui_node.background {
        UiBackground::None => {}
        UiBackground::RoundedRect(style) => {
            out.draw_ops
                .push(DrawOp::RoundedRect { rect, style: *style });
        }
        UiBackground::Gradient { radius, gradient } => {
            out.draw_ops
                .push(DrawOp::Gradient { rect, radius: *radius, gradient: *gradient });
        }
    }

    if let Some(id) = node.ui_node.hit_id {
        out.hit_rects.push(HitRect { id, rect });
    }

    if let (UiContent::Text(spec), Some(shaped)) = (&node.ui_node.content, node.shaped) {
        let text_x = abs_x + layout.border.left + layout.padding.left;
        let text_y = abs_y + layout.border.top + layout.padding.top;
        out.draw_ops
            .push(DrawOp::Text { x: text_x, y: text_y, shaped, color: spec.color });
    }

    for child in node.children {
        collect_output(tree, child, abs_x, abs_y, out);
    }
}

/// Compute `taffy` layout for `root` inside `(viewport_w, viewport_h)`, measuring text leaves
/// once and emitting paint-ordered [`DrawOp`]s and [`HitRect`]s.
pub fn compute_layout(
    root: &UiNode,
    viewport_w: f32,
    viewport_h: f32,
    text: &mut TextEngine,
) -> LayoutOutput {
    let mut tree: TaffyTree<()> = TaffyTree::new();
    let Some(built_root) = build_taffy_tree(&mut tree, root, text) else {
        return LayoutOutput::default();
    };
    let available = Size {
        width: AvailableSpace::Definite(viewport_w),
        height: AvailableSpace::Definite(viewport_h),
    };
    if tree.compute_layout(built_root.node_id, available).is_err() {
        return LayoutOutput::default();
    }

    let mut output = LayoutOutput::default();
    collect_output(&tree, built_root, 0.0, 0.0, &mut output);
    output
}

#[cfg(test)]
mod tests {
    use taffy::{prelude::TaffyZero, FlexDirection, LengthPercentageAuto};

    use super::*;

    fn box_node(width: f32, height: f32, hit_id: Option<HitId>, children: Vec<UiNode>) -> UiNode {
        UiNode {
            style: Style {
                size: Size {
                    width: Dimension::length(width),
                    height: Dimension::length(height),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(RoundedRectStyle {
                fill: Rgba::rgb(0x1D, 0x25, 0x34),
                radius: 8.0,
                border_width: 0.0,
                border_color: Rgba::new(0, 0, 0, 0),
                shadow_radius: 0.0,
                shadow_offset_y: 0.0,
                shadow_color: Rgba::new(0, 0, 0, 0),
            }),
            hit_id,
            content: UiContent::Container(children),
        }
    }

    #[test]
    fn layout_positions_row_children_and_hit_test_prefers_topmost_child() {
        let mut text = TextEngine::new();

        // Outer row has hit_id(1) and two children with hit_id(2) and hit_id(3).
        let child_a = box_node(60.0, 30.0, Some(HitId(2)), vec![]);
        let child_b = box_node(80.0, 30.0, Some(HitId(3)), vec![]);
        let root = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                gap: Size {
                    width: LengthPercentage::length(10.0),
                    height: LengthPercentage::ZERO,
                },
                padding: taffy::Rect {
                    left: LengthPercentage::length(12.0),
                    right: LengthPercentage::length(12.0),
                    top: LengthPercentage::length(4.0),
                    bottom: LengthPercentage::length(4.0),
                },
                size: Size {
                    width: Dimension::length(300.0),
                    height: Dimension::length(38.0),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: Some(HitId(1)),
            content: UiContent::Container(vec![child_a, child_b]),
        };

        let out = compute_layout(&root, 300.0, 38.0, &mut text);
        assert_eq!(out.hit_rects.len(), 3);

        // Parent covers [0, 300) x [0, 38).
        assert_eq!(out.hit_rects[0].id, HitId(1));
        assert_eq!(out.hit_rects[0].rect.x, 0.0);
        assert_eq!(out.hit_rects[0].rect.y, 0.0);

        // child_a starts at x=12, y=4, width=60.
        assert_eq!(out.hit_rects[1].id, HitId(2));
        assert_eq!(out.hit_rects[1].rect.x, 12.0);
        assert_eq!(out.hit_rects[1].rect.y, 4.0);
        assert_eq!(out.hit_rects[1].rect.width, 60.0);

        // child_b starts at x = 12 + 60 + 10 = 82, y=4, width=80.
        assert_eq!(out.hit_rects[2].id, HitId(3));
        assert_eq!(out.hit_rects[2].rect.x, 82.0);
        assert_eq!(out.hit_rects[2].rect.y, 4.0);
        assert_eq!(out.hit_rects[2].rect.width, 80.0);

        // Inside child_a prefers HitId(2) over parent HitId(1).
        assert_eq!(out.hit_test(20.0, 10.0), Some(HitId(2)));
        // Inside child_b prefers HitId(3) over parent HitId(1).
        assert_eq!(out.hit_test(100.0, 10.0), Some(HitId(3)));
        // In the 10 px gap between children hits parent HitId(1).
        assert_eq!(out.hit_test(75.0, 10.0), Some(HitId(1)));
        // Outside root returns None.
        assert_eq!(out.hit_test(350.0, 10.0), None);
    }

    #[test]
    fn layout_measures_text_leaf_and_emits_text_draw_op() {
        let mut text = TextEngine::new();
        let text_leaf = UiNode {
            style: Style::default(),
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Text(TextSpec {
                text: "tema-shell".to_string(),
                font_family: String::new(),
                font_size_px: 14.0,
                bold: false,
                color: Rgba::rgb(0xE6, 0xED, 0xF7),
            }),
        };

        let root = UiNode {
            style: Style {
                display: Display::Flex,
                padding: taffy::Rect {
                    left: LengthPercentage::length(10.0),
                    right: LengthPercentage::length(10.0),
                    top: LengthPercentage::length(6.0),
                    bottom: LengthPercentage::length(6.0),
                },
                margin: taffy::Rect {
                    left: LengthPercentageAuto::ZERO,
                    right: LengthPercentageAuto::ZERO,
                    top: LengthPercentageAuto::ZERO,
                    bottom: LengthPercentageAuto::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(RoundedRectStyle {
                fill: Rgba::rgb(0x1D, 0x25, 0x34),
                radius: 12.0,
                border_width: 1.0,
                border_color: Rgba::rgb(0x2E, 0x3E, 0x59),
                shadow_radius: 0.0,
                shadow_offset_y: 0.0,
                shadow_color: Rgba::new(0, 0, 0, 0),
            }),
            hit_id: Some(HitId(42)),
            content: UiContent::Container(vec![text_leaf]),
        };

        let out = compute_layout(&root, 400.0, 100.0, &mut text);
        assert_eq!(out.draw_ops.len(), 2);

        let container_rect = match &out.draw_ops[0] {
            DrawOp::RoundedRect { rect, .. } => *rect,
            other => panic!("expected RoundedRect first, got {other:?}"),
        };
        let (tx, ty, shaped_w, shaped_h, color) = match &out.draw_ops[1] {
            DrawOp::Text { x, y, shaped, color } => (*x, *y, shaped.width, shaped.height, *color),
            other => panic!("expected Text second, got {other:?}"),
        };

        assert!(shaped_w > 0.0);
        assert!(shaped_h > 0.0);
        assert_eq!(tx, 10.0);
        assert_eq!(ty, 6.0);
        assert_eq!(color, Rgba::rgb(0xE6, 0xED, 0xF7));
        assert!((container_rect.height - (shaped_h + 12.0)).abs() <= 1.0);
    }
}
