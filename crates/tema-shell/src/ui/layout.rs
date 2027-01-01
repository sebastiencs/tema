use taffy::{
    AvailableSpace, BoxSizing, Dimension, Display, ExpandedLengthPercentage,
    ExpandedLengthPercentageAuto, LengthPercentage, LengthPercentageAuto, NodeId, Size, Style,
    TaffyTree,
};

use crate::{
    config::{Rgba, ThemeConfig},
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
    /// Single-glyph icon normalized to its tight ink bounding box for exact centering.
    Icon(TextSpec),
    /// Static inline SVG icon rasterized at physical pixels and tinted by `color`.
    SvgIcon {
        svg: &'static [u8],
        size_px: f32,
        color: Rgba,
    },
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
    SvgIcon { rect: RectF, svg: &'static [u8], color: Rgba },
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

    /// Scale all draw ops and hit rects around `(phys_w * 0.5, phys_h * 0.5)`, translate by
    /// `(offset_x, offset_y)`, and fade all RGBA alpha channels by `opacity.clamp(0.0, 1.0)`.
    pub fn apply_motion_transform(
        &mut self,
        phys_w: f32,
        phys_h: f32,
        offset_x: f32,
        offset_y: f32,
        scale_factor: f32,
        opacity: f32,
    ) {
        let cx = phys_w * 0.5;
        let cy = phys_h * 0.5;
        let transform_rect = |r: &mut RectF| {
            r.x = cx + (r.x - cx) * scale_factor + offset_x;
            r.y = cy + (r.y - cy) * scale_factor + offset_y;
            r.width *= scale_factor;
            r.height *= scale_factor;
        };

        for op in &mut self.draw_ops {
            match op {
                DrawOp::RoundedRect { rect, style } => {
                    transform_rect(rect);
                    style.radius *= scale_factor;
                    style.border_width *= scale_factor;
                    style.shadow_radius *= scale_factor;
                    style.shadow_offset_y *= scale_factor;
                    style.fill = fade_rgba(style.fill, opacity);
                    style.border_color = fade_rgba(style.border_color, opacity);
                    style.shadow_color = fade_rgba(style.shadow_color, opacity);
                }
                DrawOp::Gradient { rect, radius, gradient } => {
                    transform_rect(rect);
                    *radius *= scale_factor;
                    match gradient {
                        GradientKind::Linear { start, end, .. } => {
                            *start = fade_rgba(*start, opacity);
                            *end = fade_rgba(*end, opacity);
                        }
                        GradientKind::Radial { inner, outer, .. } => {
                            *inner = fade_rgba(*inner, opacity);
                            *outer = fade_rgba(*outer, opacity);
                        }
                    }
                }
                DrawOp::Text { x, y, shaped, color } => {
                    *x = cx + (*x - cx) * scale_factor + offset_x;
                    *y = cy + (*y - cy) * scale_factor + offset_y;
                    shaped.width *= scale_factor;
                    shaped.height *= scale_factor;
                    for quad in &mut shaped.quads {
                        quad.x *= scale_factor;
                        quad.y *= scale_factor;
                        quad.width *= scale_factor;
                        quad.height *= scale_factor;
                    }
                    *color = fade_rgba(*color, opacity);
                }
                DrawOp::SvgIcon { rect, color, .. } => {
                    transform_rect(rect);
                    *color = fade_rgba(*color, opacity);
                }
            }
        }

        for hr in &mut self.hit_rects {
            transform_rect(&mut hr.rect);
        }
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
                DrawOp::SvgIcon { rect, svg, color } => renderer.draw_svg_icon(*rect, *svg, *color),
            }
        }
    }

    /// Deterministic 64-bit hash of all visual `draw_ops` (geometry, styles,
    /// gradients, shaped glyph quads, SVG icon identity & color).
    pub fn render_hash(&self) -> u64 {
        let mut h = Fnv1a64::new();
        h.write_usize(self.draw_ops.len());
        for op in &self.draw_ops {
            hash_draw_op(&mut h, op);
        }
        h.finish()
    }

    /// Visual bounding boxes (including shadow/AA padding, clamped to
    /// `[0, phys_w] x [0, phys_h]`) paired with per-op content hashes.
    pub fn damage_items(&self, phys_w: u32, phys_h: u32) -> Vec<DamageItem> {
        let mut items = Vec::with_capacity(self.draw_ops.len());
        for op in &self.draw_ops {
            let bounds = match op {
                DrawOp::RoundedRect { rect, style } => {
                    if rect.width <= 0.0 || rect.height <= 0.0 {
                        continue;
                    }
                    let has_fill = style.fill.a > 0;
                    let has_border = style.border_width > 0.0 && style.border_color.a > 0;
                    let has_shadow = style.shadow_radius > 0.0 && style.shadow_color.a > 0;
                    if !has_fill && !has_border && !has_shadow {
                        continue;
                    }
                    let pad = style.shadow_radius.max(0.0) + 1.5;
                    DamageRectI32::from_f32_bounds(
                        rect.x - pad,
                        rect.y + style.shadow_offset_y.min(0.0) - pad,
                        rect.x + rect.width + pad,
                        rect.y + rect.height + style.shadow_offset_y.max(0.0) + pad,
                        phys_w,
                        phys_h,
                    )
                }
                DrawOp::Gradient { rect, .. } => {
                    if rect.width <= 0.0 || rect.height <= 0.0 {
                        continue;
                    }
                    let pad = 1.5;
                    DamageRectI32::from_f32_bounds(
                        rect.x - pad,
                        rect.y - pad,
                        rect.x + rect.width + pad,
                        rect.y + rect.height + pad,
                        phys_w,
                        phys_h,
                    )
                }
                DrawOp::Text { x, y, shaped, .. } => {
                    if shaped.quads.is_empty() {
                        continue;
                    }
                    let mut min_x = f32::INFINITY;
                    let mut min_y = f32::INFINITY;
                    let mut max_x = f32::NEG_INFINITY;
                    let mut max_y = f32::NEG_INFINITY;
                    for quad in &shaped.quads {
                        if quad.width <= 0.0 || quad.height <= 0.0 {
                            continue;
                        }
                        let qx0 = *x + quad.x;
                        let qy0 = *y + quad.y;
                        min_x = min_x.min(qx0);
                        min_y = min_y.min(qy0);
                        max_x = max_x.max(qx0 + quad.width);
                        max_y = max_y.max(qy0 + quad.height);
                    }
                    DamageRectI32::from_f32_bounds(
                        min_x - 1.0,
                        min_y - 1.0,
                        max_x + 1.0,
                        max_y + 1.0,
                        phys_w,
                        phys_h,
                    )
                }
                DrawOp::SvgIcon { rect, .. } => {
                    if rect.width <= 0.0 || rect.height <= 0.0 {
                        continue;
                    }
                    DamageRectI32::from_f32_bounds(
                        rect.x - 1.0,
                        rect.y - 1.0,
                        rect.x + rect.width + 1.0,
                        rect.y + rect.height + 1.0,
                        phys_w,
                        phys_h,
                    )
                }
            };
            if let Some(rect) = bounds {
                let mut h = Fnv1a64::new();
                hash_draw_op(&mut h, op);
                items.push(DamageItem { rect, hash: h.finish() });
            }
        }
        items
    }
}

/// Physical pixel rectangle for partial `wl_surface::damage_buffer` reporting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DamageRectI32 {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl DamageRectI32 {
    /// Convert floating-point bounds `[x0, x1] x [y0, y1]` to integer pixel bounds
    /// using `[floor, ceil]`, clamped to `[0, phys_w] x [0, phys_h]`. Returns `None`
    /// for empty or non-finite bounds.
    pub fn from_f32_bounds(
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        phys_w: u32,
        phys_h: u32,
    ) -> Option<Self> {
        if !x0.is_finite() || !y0.is_finite() || !x1.is_finite() || !y1.is_finite() {
            return None;
        }
        let max_w = i32::try_from(phys_w).unwrap_or(i32::MAX);
        let max_h = i32::try_from(phys_h).unwrap_or(i32::MAX);
        let ix0 = (x0.floor() as i64).clamp(0, i64::from(max_w)) as i32;
        let iy0 = (y0.floor() as i64).clamp(0, i64::from(max_h)) as i32;
        let ix1 = (x1.ceil() as i64).clamp(0, i64::from(max_w)) as i32;
        let iy1 = (y1.ceil() as i64).clamp(0, i64::from(max_h)) as i32;
        let width = ix1 - ix0;
        let height = iy1 - iy0;
        (width > 0 && height > 0).then_some(Self { x: ix0, y: iy0, width, height })
    }
}

/// Visual primitive bounding box paired with its content hash for frame diffing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DamageItem {
    pub rect: DamageRectI32,
    pub hash: u64,
}

fn clamp_damage_rect_i32(r: DamageRectI32, phys_w: u32, phys_h: u32) -> Option<DamageRectI32> {
    if r.width <= 0 || r.height <= 0 {
        return None;
    }
    let max_w = i64::from(i32::try_from(phys_w).unwrap_or(i32::MAX));
    let max_h = i64::from(i32::try_from(phys_h).unwrap_or(i32::MAX));
    let x0 = i64::from(r.x).clamp(0, max_w) as i32;
    let y0 = i64::from(r.y).clamp(0, max_h) as i32;
    let x1 = (i64::from(r.x) + i64::from(r.width)).clamp(0, max_w) as i32;
    let y1 = (i64::from(r.y) + i64::from(r.height)).clamp(0, max_h) as i32;
    let width = x1 - x0;
    let height = y1 - y0;
    (width > 0 && height > 0).then_some(DamageRectI32 { x: x0, y: y0, width, height })
}

fn rects_overlap_or_touch(a: DamageRectI32, b: DamageRectI32) -> bool {
    let ax1 = i64::from(a.x) + i64::from(a.width);
    let ay1 = i64::from(a.y) + i64::from(a.height);
    let bx1 = i64::from(b.x) + i64::from(b.width);
    let by1 = i64::from(b.y) + i64::from(b.height);
    i64::from(a.x) <= bx1 && i64::from(b.x) <= ax1 && i64::from(a.y) <= by1 && i64::from(b.y) <= ay1
}

fn union_damage_rect(a: DamageRectI32, b: DamageRectI32) -> DamageRectI32 {
    let x0 = a.x.min(b.x);
    let y0 = a.y.min(b.y);
    let x1 = (i64::from(a.x) + i64::from(a.width)).max(i64::from(b.x) + i64::from(b.width));
    let y1 = (i64::from(a.y) + i64::from(a.height)).max(i64::from(b.y) + i64::from(b.height));
    DamageRectI32 {
        x: x0,
        y: y0,
        width: (x1 - i64::from(x0)) as i32,
        height: (y1 - i64::from(y0)) as i32,
    }
}

/// Compute changed physical rects between `prev` and `curr` (union of removed,
/// added, and modified items, clamped to `[0, phys_w] x [0, phys_h]`, coalesced
/// to at most `max_rects` by merging into bounding box if exceeded).
pub fn diff_damage_items(
    prev: &[DamageItem],
    curr: &[DamageItem],
    phys_w: u32,
    phys_h: u32,
    max_rects: usize,
) -> Vec<DamageRectI32> {
    let mut counts: std::collections::HashMap<DamageItem, isize> =
        std::collections::HashMap::with_capacity(prev.len().max(curr.len()));
    for &item in prev {
        *counts.entry(item).or_insert(0) += 1;
    }
    for &item in curr {
        *counts.entry(item).or_insert(0) -= 1;
    }

    let mut rects: Vec<DamageRectI32> = counts
        .into_iter()
        .filter_map(|(item, delta)| {
            (delta != 0)
                .then(|| clamp_damage_rect_i32(item.rect, phys_w, phys_h))
                .flatten()
        })
        .collect();

    loop {
        let mut changed = false;
        let mut i = 0;
        while i < rects.len() {
            let mut j = i + 1;
            while j < rects.len() {
                if rects_overlap_or_touch(rects[i], rects[j]) {
                    rects[i] = union_damage_rect(rects[i], rects[j]);
                    rects.swap_remove(j);
                    changed = true;
                } else {
                    j += 1;
                }
            }
            i += 1;
        }
        if !changed {
            break;
        }
    }

    if rects.len() > max_rects {
        if max_rects == 0 {
            rects.clear();
        } else if let Some(first) = rects.first().copied() {
            let combined = rects
                .iter()
                .skip(1)
                .fold(first, |acc, &r| union_damage_rect(acc, r));
            rects.clear();
            rects.push(combined);
        }
    }

    rects.sort_unstable_by_key(|r| (r.y, r.x, r.width, r.height));
    rects
}

fn hash_draw_op(h: &mut Fnv1a64, op: &DrawOp) {
    match op {
        DrawOp::RoundedRect { rect, style } => {
            h.write_u8(0);
            h.write_rect(*rect);
            h.write_rgba(style.fill);
            h.write_f32(style.radius);
            h.write_f32(style.border_width);
            h.write_rgba(style.border_color);
            h.write_f32(style.shadow_radius);
            h.write_f32(style.shadow_offset_y);
            h.write_rgba(style.shadow_color);
        }
        DrawOp::Gradient { rect, radius, gradient } => {
            h.write_u8(1);
            h.write_rect(*rect);
            h.write_f32(*radius);
            match gradient {
                GradientKind::Linear { angle_deg, start, end } => {
                    h.write_u8(0);
                    h.write_f32(*angle_deg);
                    h.write_rgba(*start);
                    h.write_rgba(*end);
                }
                GradientKind::Radial { center_x, center_y, inner, outer } => {
                    h.write_u8(1);
                    h.write_f32(*center_x);
                    h.write_f32(*center_y);
                    h.write_rgba(*inner);
                    h.write_rgba(*outer);
                }
            }
        }
        DrawOp::Text { x, y, shaped, color } => {
            h.write_u8(2);
            h.write_f32(*x);
            h.write_f32(*y);
            h.write_rgba(*color);
            h.write_usize(shaped.quads.len());
            for quad in &shaped.quads {
                h.write_f32(quad.x);
                h.write_f32(quad.y);
                h.write_f32(quad.width);
                h.write_f32(quad.height);
                h.write_f32(quad.u0);
                h.write_f32(quad.v0);
                h.write_f32(quad.u1);
                h.write_f32(quad.v1);
                h.write_u8(u8::from(quad.is_color));
            }
        }
        DrawOp::SvgIcon { rect, svg, color } => {
            h.write_u8(3);
            h.write_rect(*rect);
            h.write_usize(svg.as_ptr() as usize);
            h.write_usize(svg.len());
            h.write_rgba(*color);
        }
    }
}

struct Fnv1a64(u64);

impl Fnv1a64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0100_0000_01b3;

    fn new() -> Self {
        Self(Self::OFFSET_BASIS)
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(Self::PRIME);
        }
    }

    fn write_u8(&mut self, v: u8) {
        self.write_bytes(&[v]);
    }

    fn write_u32(&mut self, v: u32) {
        self.write_bytes(&v.to_le_bytes());
    }

    fn write_u64(&mut self, v: u64) {
        self.write_bytes(&v.to_le_bytes());
    }

    fn write_usize(&mut self, v: usize) {
        self.write_u64(v as u64);
    }

    fn write_f32(&mut self, v: f32) {
        self.write_u32(v.to_bits());
    }

    fn write_rgba(&mut self, c: Rgba) {
        self.write_bytes(&[c.r, c.g, c.b, c.a]);
    }

    fn write_rect(&mut self, r: RectF) {
        self.write_f32(r.x);
        self.write_f32(r.y);
        self.write_f32(r.width);
        self.write_f32(r.height);
    }

    fn finish(self) -> u64 {
        self.0
    }
}

/// Formats a compact label for a `wp_security_context_v1` sandboxed window.
pub(crate) fn sandbox_badge_label(sandbox: &tema_ipc::WindowSandbox) -> String {
    let raw = match (
        sandbox
            .engine
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        sandbox
            .app_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) {
        (Some(engine), Some(app_id)) => format!("{engine}:{app_id}"),
        (Some(engine), None) => engine.to_string(),
        (None, Some(app_id)) => format!("sandbox:{app_id}"),
        (None, None) => "sandbox".to_string(),
    };
    let mut out = String::new();
    for ch in raw.chars().take(24) {
        if !ch.is_control() {
            out.push(ch);
        }
    }
    if out.is_empty() {
        "sandbox".to_string()
    } else {
        out
    }
}

/// Subtle pill badge marking a `wp_security_context_v1` sandboxed window (e.g. `microbox:gui`).
pub(crate) fn sandbox_badge_node(theme: &ThemeConfig, label: &str, scale: f32) -> UiNode {
    let border_width = 1.0 * scale;
    let pad_x = 5.0 * scale;
    let pad_y = 1.0 * scale;
    UiNode {
        style: Style {
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            padding: taffy::Rect {
                left: LengthPercentage::length(pad_x),
                right: LengthPercentage::length(pad_x),
                top: LengthPercentage::length(pad_y),
                bottom: LengthPercentage::length(pad_y),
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
            fill: fade_rgba(theme.highlight, 0.25),
            radius: 4.0 * scale,
            border_width,
            border_color: theme.highlight,
            shadow_radius: 0.0,
            shadow_offset_y: 0.0,
            shadow_color: Rgba::new(0, 0, 0, 0),
        }),
        hit_id: None,
        content: UiContent::Text(TextSpec {
            text: label.to_string(),
            font_family: theme.font.clone(),
            font_size_px: 9.5 * scale,
            bold: true,
            color: theme.highlight,
        }),
    }
}

/// Subtle pill badge marking an Xwayland-backed window in bars and workspace previews.
pub(crate) fn x11_badge_node(theme: &ThemeConfig, scale: f32) -> UiNode {
    let border_width = 1.0 * scale;
    let pad_x = 4.0 * scale;
    let pad_y = 1.0 * scale;
    UiNode {
        style: Style {
            box_sizing: BoxSizing::BorderBox,
            flex_shrink: 0.0,
            padding: taffy::Rect {
                left: LengthPercentage::length(pad_x),
                right: LengthPercentage::length(pad_x),
                top: LengthPercentage::length(pad_y),
                bottom: LengthPercentage::length(pad_y),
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
            fill: fade_rgba(theme.accent, 0.35),
            radius: 4.0 * scale,
            border_width,
            border_color: theme.accent,
            shadow_radius: 0.0,
            shadow_offset_y: 0.0,
            shadow_color: Rgba::new(0, 0, 0, 0),
        }),
        hit_id: None,
        content: UiContent::Text(TextSpec {
            text: "X11".to_string(),
            font_family: theme.font.clone(),
            font_size_px: 9.5 * scale,
            bold: true,
            color: theme.secondary_text,
        }),
    }
}

/// Scale the alpha channel of `c` by `factor` (clamped to `[0.0, 1.0]`).
pub fn fade_rgba(c: Rgba, factor: f32) -> Rgba {
    let factor = if factor.is_finite() {
        factor.clamp(0.0, 1.0)
    } else if factor.is_infinite() && factor.is_sign_positive() {
        1.0
    } else {
        0.0
    };
    let alpha = (f32::from(c.a) * factor).round().clamp(0.0, 255.0) as u8;
    Rgba::new(c.r, c.g, c.b, alpha)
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
        UiContent::Text(spec) | UiContent::Icon(spec) => {
            let is_icon = matches!(node.content, UiContent::Icon(_));
            let mut style = node.style.clone();
            let shaped = if style.display == Display::None {
                None
            } else {
                let max_width = definite_lpa(style.max_size.width)
                    .or_else(|| style.size.width.into_option())
                    .filter(|&w| w > 0.0);
                let mut shaped = text.shape_line(
                    &spec.text,
                    &spec.font_family,
                    spec.font_size_px,
                    spec.bold,
                    max_width,
                );
                if is_icon {
                    shaped.normalize_to_ink_bounds();
                }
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
        UiContent::SvgIcon { size_px, .. } => {
            let mut style = node.style.clone();
            if style.display != Display::None {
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
                    style.size.width = Dimension::length(*size_px + border_box_adj_w);
                }
                if style.size.height.is_auto() {
                    style.size.height = Dimension::length(*size_px + border_box_adj_h);
                }
            }
            let node_id = tree.new_leaf(style).ok()?;
            Some(BuiltNode { node_id, ui_node: node, shaped: None, children: Vec::new() })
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

    if let (UiContent::Text(spec) | UiContent::Icon(spec), Some(shaped)) =
        (&node.ui_node.content, node.shaped)
    {
        let text_x = abs_x + layout.border.left + layout.padding.left;
        let text_y = abs_y + layout.border.top + layout.padding.top;
        out.draw_ops
            .push(DrawOp::Text { x: text_x, y: text_y, shaped, color: spec.color });
    } else if let UiContent::SvgIcon { svg, color, .. } = &node.ui_node.content {
        let icon_x = abs_x + layout.border.left + layout.padding.left;
        let icon_y = abs_y + layout.border.top + layout.padding.top;
        let icon_w = (layout.size.width
            - layout.border.left
            - layout.border.right
            - layout.padding.left
            - layout.padding.right)
            .max(0.0);
        let icon_h = (layout.size.height
            - layout.border.top
            - layout.border.bottom
            - layout.padding.top
            - layout.padding.bottom)
            .max(0.0);
        out.draw_ops.push(DrawOp::SvgIcon {
            rect: RectF { x: icon_x, y: icon_y, width: icon_w, height: icon_h },
            svg: *svg,
            color: *color,
        });
    }

    for child in node.children {
        collect_output(tree, child, abs_x, abs_y, out);
    }
}

/// Persistent `taffy` node storage reused across layout passes to avoid
/// per-frame `TaffyTree` heap allocations.
#[derive(Default)]
pub struct LayoutScratch {
    tree: TaffyTree<()>,
}

impl LayoutScratch {
    /// Create an empty [`LayoutScratch`].
    pub fn new() -> Self {
        Self { tree: TaffyTree::new() }
    }
}

/// Compute `taffy` layout for `root` inside `(viewport_w, viewport_h)`, reusing
/// `scratch` node buffers and emitting paint-ordered [`DrawOp`]s and [`HitRect`]s.
pub fn compute_layout_with_scratch(
    scratch: &mut LayoutScratch,
    root: &UiNode,
    viewport_w: f32,
    viewport_h: f32,
    text: &mut TextEngine,
) -> LayoutOutput {
    let mut built_root = None;
    for _attempt in 0..4 {
        let gen_before = text.atlas().generation();
        scratch.tree.clear();
        let Some(built) = build_taffy_tree(&mut scratch.tree, root, text) else {
            return LayoutOutput::default();
        };
        built_root = Some(built);
        if text.atlas().generation() == gen_before {
            break;
        }
    }
    let Some(built_root) = built_root else {
        return LayoutOutput::default();
    };
    let available = Size {
        width: AvailableSpace::Definite(viewport_w),
        height: AvailableSpace::Definite(viewport_h),
    };
    if scratch
        .tree
        .compute_layout(built_root.node_id, available)
        .is_err()
    {
        return LayoutOutput::default();
    }

    let mut output = LayoutOutput::default();
    collect_output(&scratch.tree, built_root, 0.0, 0.0, &mut output);
    output
}

/// Compute `taffy` layout for `root` inside `(viewport_w, viewport_h)`, measuring text leaves
/// once and emitting paint-ordered [`DrawOp`]s and [`HitRect`]s.
pub fn compute_layout(
    root: &UiNode,
    viewport_w: f32,
    viewport_h: f32,
    text: &mut TextEngine,
) -> LayoutOutput {
    compute_layout_with_scratch(&mut LayoutScratch::new(), root, viewport_w, viewport_h, text)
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

    #[test]
    fn layout_output_apply_motion_transform_scales_translates_and_fades() {
        use crate::render::GlyphQuad;

        assert_eq!(fade_rgba(Rgba::new(10, 20, 30, 200), 0.5), Rgba::new(10, 20, 30, 100));
        assert_eq!(fade_rgba(Rgba::new(10, 20, 30, 200), -1.0), Rgba::new(10, 20, 30, 0));
        assert_eq!(fade_rgba(Rgba::new(10, 20, 30, 200), 2.0), Rgba::new(10, 20, 30, 200));

        let mut layout = LayoutOutput {
            draw_ops: vec![
                DrawOp::RoundedRect {
                    rect: RectF { x: 20.0, y: 10.0, width: 160.0, height: 80.0 },
                    style: RoundedRectStyle {
                        fill: Rgba::new(10, 20, 30, 200),
                        radius: 10.0,
                        border_width: 2.0,
                        border_color: Rgba::new(40, 50, 60, 100),
                        shadow_radius: 4.0,
                        shadow_offset_y: 2.0,
                        shadow_color: Rgba::new(0, 0, 0, 80),
                    },
                },
                DrawOp::Gradient {
                    rect: RectF { x: 50.0, y: 25.0, width: 100.0, height: 50.0 },
                    radius: 8.0,
                    gradient: GradientKind::Linear {
                        angle_deg: 90.0,
                        start: Rgba::new(255, 0, 0, 200),
                        end: Rgba::new(0, 0, 255, 100),
                    },
                },
                DrawOp::Gradient {
                    rect: RectF { x: 60.0, y: 30.0, width: 80.0, height: 40.0 },
                    radius: 4.0,
                    gradient: GradientKind::Radial {
                        center_x: 0.5,
                        center_y: 0.5,
                        inner: Rgba::new(0, 255, 0, 200),
                        outer: Rgba::new(0, 0, 0, 0),
                    },
                },
                DrawOp::Text {
                    x: 40.0,
                    y: 20.0,
                    shaped: ShapedText {
                        width: 40.0,
                        height: 20.0,
                        quads: vec![GlyphQuad {
                            x: 2.0,
                            y: 4.0,
                            width: 10.0,
                            height: 12.0,
                            u0: 0.0,
                            v0: 0.0,
                            u1: 0.5,
                            v1: 0.5,
                            is_color: false,
                        }],
                    },
                    color: Rgba::new(255, 255, 255, 200),
                },
            ],
            hit_rects: vec![HitRect {
                id: HitId(7),
                rect: RectF { x: 20.0, y: 10.0, width: 160.0, height: 80.0 },
            }],
        };

        // Viewport 200x100 => center (100, 50). Scale 0.5, offset (10, -5), opacity 0.5.
        layout.apply_motion_transform(200.0, 100.0, 10.0, -5.0, 0.5, 0.5);

        match &layout.draw_ops[0] {
            DrawOp::RoundedRect { rect, style } => {
                assert_eq!(rect.x, 70.0);
                assert_eq!(rect.y, 25.0);
                assert_eq!(rect.width, 80.0);
                assert_eq!(rect.height, 40.0);
                assert_eq!(style.radius, 5.0);
                assert_eq!(style.border_width, 1.0);
                assert_eq!(style.shadow_radius, 2.0);
                assert_eq!(style.shadow_offset_y, 1.0);
                assert_eq!(style.fill.a, 100);
                assert_eq!(style.border_color.a, 50);
                assert_eq!(style.shadow_color.a, 40);
            }
            other => panic!("expected RoundedRect, got {other:?}"),
        }

        match &layout.draw_ops[1] {
            DrawOp::Gradient { rect, radius, gradient } => {
                assert_eq!(rect.x, 85.0);
                assert_eq!(rect.y, 32.5);
                assert_eq!(rect.width, 50.0);
                assert_eq!(rect.height, 25.0);
                assert_eq!(*radius, 4.0);
                match gradient {
                    GradientKind::Linear { start, end, .. } => {
                        assert_eq!(start.a, 100);
                        assert_eq!(end.a, 50);
                    }
                    other => panic!("expected Linear gradient, got {other:?}"),
                }
            }
            other => panic!("expected Gradient, got {other:?}"),
        }

        match &layout.draw_ops[2] {
            DrawOp::Gradient { gradient, .. } => match gradient {
                GradientKind::Radial { center_x, center_y, inner, outer } => {
                    assert_eq!(*center_x, 0.5);
                    assert_eq!(*center_y, 0.5);
                    assert_eq!(inner.a, 100);
                    assert_eq!(outer.a, 0);
                }
                other => panic!("expected Radial gradient, got {other:?}"),
            },
            other => panic!("expected Gradient, got {other:?}"),
        }

        match &layout.draw_ops[3] {
            DrawOp::Text { x, y, shaped, color } => {
                assert_eq!(*x, 80.0);
                assert_eq!(*y, 30.0);
                assert_eq!(shaped.width, 20.0);
                assert_eq!(shaped.height, 10.0);
                assert_eq!(shaped.quads[0].x, 1.0);
                assert_eq!(shaped.quads[0].y, 2.0);
                assert_eq!(shaped.quads[0].width, 5.0);
                assert_eq!(shaped.quads[0].height, 6.0);
                assert_eq!(color.a, 100);
            }
            other => panic!("expected Text, got {other:?}"),
        }

        assert_eq!(layout.hit_rects[0].rect.x, 70.0);
        assert_eq!(layout.hit_rects[0].rect.y, 25.0);
        assert_eq!(layout.hit_rects[0].rect.width, 80.0);
        assert_eq!(layout.hit_rects[0].rect.height, 40.0);
    }

    #[test]
    fn render_hash_is_deterministic_and_sensitive_to_visual_changes() {
        use crate::render::GlyphQuad;

        static SVG_A: &[u8] = b"<svg id='a'/>";
        static SVG_B: &[u8] = b"<svg id='b'/>";

        let base_layout = || LayoutOutput {
            draw_ops: vec![
                DrawOp::RoundedRect {
                    rect: RectF { x: 10.0, y: 20.0, width: 100.0, height: 30.0 },
                    style: RoundedRectStyle {
                        fill: Rgba::new(10, 20, 30, 255),
                        radius: 6.0,
                        border_width: 1.0,
                        border_color: Rgba::new(40, 50, 60, 255),
                        shadow_radius: 2.0,
                        shadow_offset_y: 1.0,
                        shadow_color: Rgba::new(0, 0, 0, 80),
                    },
                },
                DrawOp::Gradient {
                    rect: RectF { x: 12.0, y: 22.0, width: 50.0, height: 10.0 },
                    radius: 4.0,
                    gradient: GradientKind::Linear {
                        angle_deg: 90.0,
                        start: Rgba::new(255, 0, 0, 255),
                        end: Rgba::new(0, 0, 255, 255),
                    },
                },
                DrawOp::Text {
                    x: 15.0,
                    y: 25.0,
                    shaped: ShapedText {
                        width: 20.0,
                        height: 12.0,
                        quads: vec![GlyphQuad {
                            x: 0.0,
                            y: 1.0,
                            width: 8.0,
                            height: 10.0,
                            u0: 0.1,
                            v0: 0.2,
                            u1: 0.3,
                            v1: 0.4,
                            is_color: false,
                        }],
                    },
                    color: Rgba::new(240, 240, 240, 255),
                },
                DrawOp::SvgIcon {
                    rect: RectF { x: 80.0, y: 24.0, width: 16.0, height: 16.0 },
                    svg: SVG_A,
                    color: Rgba::new(200, 210, 220, 255),
                },
            ],
            hit_rects: Vec::new(),
        };

        let base = base_layout();
        let baseline_hash = base.render_hash();
        assert_eq!(baseline_hash, base_layout().render_hash());

        let mut rect_changed = base_layout();
        if let DrawOp::RoundedRect { rect, .. } = &mut rect_changed.draw_ops[0] {
            rect.x += 1.0;
        }
        assert_ne!(baseline_hash, rect_changed.render_hash());

        let mut color_changed = base_layout();
        if let DrawOp::RoundedRect { style, .. } = &mut color_changed.draw_ops[0] {
            style.fill.r = 11;
        }
        assert_ne!(baseline_hash, color_changed.render_hash());

        let mut gradient_changed = base_layout();
        gradient_changed.draw_ops[1] = DrawOp::Gradient {
            rect: RectF { x: 12.0, y: 22.0, width: 50.0, height: 10.0 },
            radius: 4.0,
            gradient: GradientKind::Radial {
                center_x: 0.5,
                center_y: 0.5,
                inner: Rgba::new(255, 0, 0, 255),
                outer: Rgba::new(0, 0, 255, 255),
            },
        };
        assert_ne!(baseline_hash, gradient_changed.render_hash());

        let mut glyph_changed = base_layout();
        if let DrawOp::Text { shaped, .. } = &mut glyph_changed.draw_ops[2] {
            shaped.quads[0].u0 = 0.15;
        }
        assert_ne!(baseline_hash, glyph_changed.render_hash());

        let mut svg_changed = base_layout();
        if let DrawOp::SvgIcon { svg, .. } = &mut svg_changed.draw_ops[3] {
            *svg = SVG_B;
        }
        assert_ne!(baseline_hash, svg_changed.render_hash());
    }

    #[test]
    fn compute_layout_with_scratch_matches_fresh_tree_across_calls() {
        let mut text = TextEngine::new();
        let mut scratch = LayoutScratch::new();

        let tree_a = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                gap: Size {
                    width: LengthPercentage::length(8.0),
                    height: LengthPercentage::ZERO,
                },
                size: Size {
                    width: Dimension::length(320.0),
                    height: Dimension::length(40.0),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: Some(HitId(1)),
            content: UiContent::Container(vec![
                box_node(50.0, 28.0, Some(HitId(2)), vec![]),
                UiNode {
                    style: Style::default(),
                    background: UiBackground::None,
                    hit_id: Some(HitId(3)),
                    content: UiContent::Text(TextSpec {
                        text: "hello scratch".to_string(),
                        font_family: String::new(),
                        font_size_px: 13.0,
                        bold: false,
                        color: Rgba::rgb(255, 255, 255),
                    }),
                },
            ]),
        };

        let tree_b = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                size: Size {
                    width: Dimension::length(200.0),
                    height: Dimension::length(120.0),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: Some(HitId(10)),
            content: UiContent::Container(vec![
                box_node(120.0, 32.0, Some(HitId(11)), vec![]),
                box_node(90.0, 44.0, Some(HitId(12)), vec![]),
            ]),
        };

        let scratch_a = compute_layout_with_scratch(&mut scratch, &tree_a, 320.0, 40.0, &mut text);
        let fresh_a = compute_layout(&tree_a, 320.0, 40.0, &mut text);
        assert_eq!(scratch_a.render_hash(), fresh_a.render_hash());
        assert_eq!(scratch_a.hit_rects.len(), fresh_a.hit_rects.len());
        for (s, f) in scratch_a.hit_rects.iter().zip(&fresh_a.hit_rects) {
            assert_eq!(s.id, f.id);
            assert_eq!(
                (s.rect.x, s.rect.y, s.rect.width, s.rect.height),
                (f.rect.x, f.rect.y, f.rect.width, f.rect.height)
            );
        }

        let scratch_b = compute_layout_with_scratch(&mut scratch, &tree_b, 200.0, 120.0, &mut text);
        let fresh_b = compute_layout(&tree_b, 200.0, 120.0, &mut text);
        assert_eq!(scratch_b.render_hash(), fresh_b.render_hash());
        assert_eq!(scratch_b.hit_rects.len(), fresh_b.hit_rects.len());
        for (s, f) in scratch_b.hit_rects.iter().zip(&fresh_b.hit_rects) {
            assert_eq!(s.id, f.id);
            assert_eq!(
                (s.rect.x, s.rect.y, s.rect.width, s.rect.height),
                (f.rect.x, f.rect.y, f.rect.width, f.rect.height)
            );
        }
    }

    #[test]
    fn diff_damage_items_returns_only_changed_rects_and_coalesces() {
        let item = |x, y, w, h, hash| DamageItem {
            rect: DamageRectI32 { x, y, width: w, height: h },
            hash,
        };

        let prev =
            vec![item(10, 4, 80, 30, 100), item(100, 4, 60, 30, 200), item(200, 4, 90, 30, 300)];

        // Identical frame produces zero damage rects.
        assert!(diff_damage_items(&prev, &prev, 1920, 40, 16).is_empty());

        // Modifying one pill's content emits only that pill's rect.
        let mut modified = prev.clone();
        modified[1].hash = 201;
        assert_eq!(
            diff_damage_items(&prev, &modified, 1920, 40, 16),
            vec![DamageRectI32 { x: 100, y: 4, width: 60, height: 30 }]
        );

        // Moving one pill overlaps old+new rect and merges into their union.
        let mut moved = prev.clone();
        moved[1] = item(110, 4, 70, 30, 201);
        assert_eq!(
            diff_damage_items(&prev, &moved, 1920, 40, 16),
            vec![DamageRectI32 { x: 100, y: 4, width: 80, height: 30 }]
        );

        // Exceeding max_rects coalesces into the overall union bounding box.
        let many_prev: Vec<DamageItem> =
            (0..6).map(|i| item(i * 40, 4, 20, 30, i as u64)).collect();
        let many_curr: Vec<DamageItem> = (0..6)
            .map(|i| item(i * 40, 4, 20, 30, (i + 100) as u64))
            .collect();
        assert_eq!(
            diff_damage_items(&many_prev, &many_curr, 1920, 40, 4),
            vec![DamageRectI32 { x: 0, y: 4, width: 220, height: 30 }]
        );
    }

    #[test]
    fn compute_layout_retries_when_atlas_grows_mid_tree() {
        use crate::render::{GlyphAtlas, MAX_ATLAS_SIZE};

        let mut text = TextEngine::new();
        text.set_atlas_for_test(GlyphAtlas::new_growable(32, 32, MAX_ATLAS_SIZE, MAX_ATLAS_SIZE));
        let gen_before = text.atlas().generation();

        let make_text_leaf = |s: &str| UiNode {
            style: Style::default(),
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Text(TextSpec {
                text: s.to_string(),
                font_family: String::new(),
                font_size_px: 20.0,
                bold: false,
                color: Rgba::rgb(255, 255, 255),
            }),
        };

        let leaves =
            ["ABCDEFGHIJKLM", "NOPQRSTUVWXYZ", "abcdefghijklm", "nopqrstuvwxyz", "0123456789!@#"];
        let root = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                size: Size {
                    width: Dimension::length(400.0),
                    height: Dimension::length(400.0),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(leaves.iter().map(|s| make_text_leaf(s)).collect()),
        };

        let output = compute_layout(&root, 400.0, 400.0, &mut text);
        assert!(text.atlas().generation() > gen_before);
        assert!(text.atlas().dimensions().0 >= 128);

        let text_ops: Vec<&ShapedText> = output
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Text { shaped, .. } => Some(shaped),
                _ => None,
            })
            .collect();
        assert_eq!(text_ops.len(), leaves.len());

        text.trim_caches();
        let expected_first = text.shape_line(leaves[0], "", 20.0, false, None);
        let expected_last = text.shape_line(leaves[leaves.len() - 1], "", 20.0, false, None);
        assert_eq!(text_ops[0].quads, expected_first.quads);
        assert_eq!(text_ops[text_ops.len() - 1].quads, expected_last.quads);
    }
}
