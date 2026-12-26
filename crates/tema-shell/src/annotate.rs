use crate::{
    config::{Rgba, ThemeConfig},
    render::{
        scene::rgba_to_premul_f32, GlesRenderer, GlesTexture, RectF, RedactMode, RoundedRectStyle,
        TextEngine,
    },
    screenshot::CropRect,
};

/// Active markup tool in [`AnnotateDocument`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AnnotateTool {
    #[default]
    Arrow,
    Rect,
    Pen,
    Highlighter,
    Text,
    Blur,
    Pixelate,
    Crop,
}

/// Non-destructive markup element stored in [`AnnotateDocument`].
#[derive(Clone, Debug, PartialEq)]
pub enum Annotation {
    Arrow { start: (f32, f32), end: (f32, f32), color: Rgba, width: f32 },
    Rect { x: f32, y: f32, w: f32, h: f32, color: Rgba, width: f32 },
    Stroke { points: Vec<(f32, f32)>, color: Rgba, width: f32, highlighter: bool },
    Text { x: f32, y: f32, content: String, color: Rgba, size: f32 },
    Redact { x: f32, y: f32, w: f32, h: f32, mode: RedactMode, strength: f32 },
}

pub const ANNOTATE_PALETTE: [Rgba; 6] = [
    Rgba { r: 239, g: 68, b: 68, a: 255 },   // Red
    Rgba { r: 245, g: 158, b: 11, a: 255 },  // Amber
    Rgba { r: 34, g: 197, b: 94, a: 255 },   // Green
    Rgba { r: 59, g: 130, b: 246, a: 255 },  // Blue
    Rgba { r: 255, g: 255, b: 255, a: 255 }, // White
    Rgba { r: 17, g: 24, b: 39, a: 255 },    // Black
];
pub const ANNOTATE_STROKE_WIDTHS: [f32; 3] = [2.0, 4.0, 8.0];
pub const ANNOTATE_HIGHLIGHTER_ALPHA: u8 = 96;
pub const ANNOTATE_HIGHLIGHTER_WIDTH_MULT: f32 = 4.0;
pub const ANNOTATE_DEFAULT_TEXT_SIZE: f32 = 22.0;
pub const ANNOTATE_DEFAULT_BLUR_STRENGTH: f32 = 6.0;
pub const ANNOTATE_DEFAULT_PIXELATE_STRENGTH: f32 = 12.0;

/// Headless-testable screenshot markup state machine (tools, undo/redo, text input, and crop).
#[derive(Clone, Debug)]
pub struct AnnotateDocument {
    pub image_w: u32,
    pub image_h: u32,
    pub tool: AnnotateTool,
    pub color_idx: usize,
    pub stroke_idx: usize,
    pub annotations: Vec<Annotation>,
    pub redo_stack: Vec<Annotation>,
    pub active_draft: Option<Annotation>,
    pub crop: Option<CropRect>,
    pub active_crop_drag: Option<((f32, f32), (f32, f32))>,
    pub editing_text: Option<(f32, f32, String)>,
    drag_anchor: Option<(f32, f32)>,
}

impl AnnotateDocument {
    /// Create an empty markup document for an image of size `image_w × image_h`.
    pub fn new(image_w: u32, image_h: u32) -> Self {
        Self {
            image_w,
            image_h,
            tool: AnnotateTool::default(),
            color_idx: 0,
            stroke_idx: 1,
            annotations: Vec::new(),
            redo_stack: Vec::new(),
            active_draft: None,
            crop: None,
            active_crop_drag: None,
            editing_text: None,
            drag_anchor: None,
        }
    }

    /// Active palette color (clamped safely to [`ANNOTATE_PALETTE`]).
    pub fn current_color(&self) -> Rgba {
        ANNOTATE_PALETTE
            .get(self.color_idx)
            .copied()
            .unwrap_or(ANNOTATE_PALETTE[0])
    }

    /// Active base stroke width (clamped safely to [`ANNOTATE_STROKE_WIDTHS`]).
    pub fn current_stroke_width(&self) -> f32 {
        ANNOTATE_STROKE_WIDTHS
            .get(self.stroke_idx)
            .copied()
            .unwrap_or(ANNOTATE_STROKE_WIDTHS[1])
    }

    /// Switch the active tool, committing any active text draft first.
    pub fn set_tool(&mut self, tool: AnnotateTool) {
        self.commit_text();
        self.active_draft = None;
        self.active_crop_drag = None;
        self.drag_anchor = None;
        self.tool = tool;
    }

    fn clamp_to_image(&self, x: f32, y: f32) -> (f32, f32) {
        (x.clamp(0.0, self.image_w as f32), y.clamp(0.0, self.image_h as f32))
    }

    fn normalize_rect(a: (f32, f32), b: (f32, f32)) -> (f32, f32, f32, f32) {
        (a.0.min(b.0), a.1.min(b.1), (b.0 - a.0).abs(), (b.1 - a.1).abs())
    }

    /// Handle a primary pointer press at image-space coordinates `(img_x, img_y)`.
    pub fn pointer_down(&mut self, img_x: f32, img_y: f32) {
        if !img_x.is_finite() || !img_y.is_finite() {
            return;
        }
        self.commit_text();
        self.active_draft = None;
        self.active_crop_drag = None;
        self.drag_anchor = None;

        match self.tool {
            AnnotateTool::Arrow => {
                let p = (img_x, img_y);
                self.drag_anchor = Some(p);
                self.active_draft = Some(Annotation::Arrow {
                    start: p,
                    end: p,
                    color: self.current_color(),
                    width: self.current_stroke_width(),
                });
            }
            AnnotateTool::Rect => {
                self.drag_anchor = Some((img_x, img_y));
                self.active_draft = Some(Annotation::Rect {
                    x: img_x,
                    y: img_y,
                    w: 0.0,
                    h: 0.0,
                    color: self.current_color(),
                    width: self.current_stroke_width(),
                });
            }
            AnnotateTool::Pen | AnnotateTool::Highlighter => {
                let highlighter = self.tool == AnnotateTool::Highlighter;
                let base_color = self.current_color();
                let color = if highlighter {
                    Rgba::new(base_color.r, base_color.g, base_color.b, ANNOTATE_HIGHLIGHTER_ALPHA)
                } else {
                    base_color
                };
                let base_w = self.current_stroke_width();
                let width =
                    if highlighter { base_w * ANNOTATE_HIGHLIGHTER_WIDTH_MULT } else { base_w };
                self.drag_anchor = Some((img_x, img_y));
                self.active_draft = Some(Annotation::Stroke {
                    points: vec![(img_x, img_y)],
                    color,
                    width,
                    highlighter,
                });
            }
            AnnotateTool::Text => {
                self.editing_text = Some((img_x, img_y, String::new()));
            }
            AnnotateTool::Blur | AnnotateTool::Pixelate => {
                let (cx, cy) = self.clamp_to_image(img_x, img_y);
                let (mode, strength) = if self.tool == AnnotateTool::Blur {
                    (RedactMode::Blur, ANNOTATE_DEFAULT_BLUR_STRENGTH)
                } else {
                    (RedactMode::Pixelate, ANNOTATE_DEFAULT_PIXELATE_STRENGTH)
                };
                self.drag_anchor = Some((cx, cy));
                self.active_draft =
                    Some(Annotation::Redact { x: cx, y: cy, w: 0.0, h: 0.0, mode, strength });
            }
            AnnotateTool::Crop => {
                let p = self.clamp_to_image(img_x, img_y);
                self.drag_anchor = Some(p);
                self.active_crop_drag = Some((p, p));
            }
        }
    }

    /// Update the active drag at image-space coordinates `(img_x, img_y)`.
    pub fn pointer_move(&mut self, img_x: f32, img_y: f32) {
        if !img_x.is_finite() || !img_y.is_finite() {
            return;
        }

        let clamped = self.clamp_to_image(img_x, img_y);
        if let Some((_, ref mut end)) = self.active_crop_drag {
            *end = clamped;
            return;
        }
        let Some(draft) = self.active_draft.as_mut() else {
            return;
        };

        match draft {
            Annotation::Arrow { ref mut end, .. } => {
                *end = (img_x, img_y);
            }
            Annotation::Rect { ref mut x, ref mut y, ref mut w, ref mut h, .. } => {
                if let Some(anchor) = self.drag_anchor {
                    let (nx, ny, nw, nh) = Self::normalize_rect(anchor, (img_x, img_y));
                    *x = nx;
                    *y = ny;
                    *w = nw;
                    *h = nh;
                }
            }
            Annotation::Stroke { ref mut points, .. } => {
                let should_push = match points.last() {
                    Some(&(lx, ly)) => {
                        let dx = img_x - lx;
                        let dy = img_y - ly;
                        dx * dx + dy * dy >= 0.25
                    }
                    None => true,
                };
                if should_push {
                    points.push((img_x, img_y));
                }
            }
            Annotation::Redact { ref mut x, ref mut y, ref mut w, ref mut h, .. } => {
                if let Some(anchor) = self.drag_anchor {
                    let (nx, ny, nw, nh) = Self::normalize_rect(anchor, clamped);
                    *x = nx;
                    *y = ny;
                    *w = nw;
                    *h = nh;
                }
            }
            Annotation::Text { .. } => {}
        }
    }

    /// Finalize the active drag at image-space coordinates `(img_x, img_y)`.
    pub fn pointer_up(&mut self, img_x: f32, img_y: f32) {
        if !img_x.is_finite() || !img_y.is_finite() {
            return;
        }

        let anchor = self.drag_anchor.take();
        if let Some((start, _)) = self.active_crop_drag.take() {
            let end = self.clamp_to_image(img_x, img_y);
            let x0 = start.0.min(end.0).floor().max(0.0) as u32;
            let y0 = start.1.min(end.1).floor().max(0.0) as u32;
            let x1 = (start.0.max(end.0).ceil() as u32).min(self.image_w);
            let y1 = (start.1.max(end.1).ceil() as u32).min(self.image_h);
            let width = x1.saturating_sub(x0);
            let height = y1.saturating_sub(y0);
            if width > 0 && height > 0 {
                self.crop = Some(CropRect { x: x0, y: y0, width, height });
            }
            return;
        }

        let Some(draft) = self.active_draft.take() else {
            return;
        };

        let committed = match draft {
            Annotation::Arrow { start, color, width, .. } => {
                let end = (img_x, img_y);
                let dx = end.0 - start.0;
                let dy = end.1 - start.1;
                (dx * dx + dy * dy >= 1.0).then_some(Annotation::Arrow { start, end, color, width })
            }
            Annotation::Rect { color, width, .. } => anchor.and_then(|a| {
                let (x, y, w, h) = Self::normalize_rect(a, (img_x, img_y));
                (w >= 1.0 && h >= 1.0).then_some(Annotation::Rect { x, y, w, h, color, width })
            }),
            Annotation::Stroke { mut points, color, width, highlighter } => {
                if points.last().copied() != Some((img_x, img_y)) {
                    let push_end = match points.last() {
                        Some(&(lx, ly)) => {
                            let dx = img_x - lx;
                            let dy = img_y - ly;
                            dx * dx + dy * dy >= 0.25
                        }
                        None => true,
                    };
                    if push_end {
                        points.push((img_x, img_y));
                    }
                }
                (!points.is_empty()).then_some(Annotation::Stroke {
                    points,
                    color,
                    width,
                    highlighter,
                })
            }
            Annotation::Redact { mode, strength, .. } => {
                let clamped = self.clamp_to_image(img_x, img_y);
                anchor.and_then(|a| {
                    let (x, y, w, h) = Self::normalize_rect(a, clamped);
                    (w >= 1.0 && h >= 1.0).then_some(Annotation::Redact {
                        x,
                        y,
                        w,
                        h,
                        mode,
                        strength,
                    })
                })
            }
            Annotation::Text { .. } => None,
        };

        if let Some(ann) = committed {
            self.annotations.push(ann);
            self.redo_stack.clear();
        }
    }

    /// Append a printable character to the active text draft, if any.
    pub fn push_text_char(&mut self, ch: char) {
        if ch.is_control() {
            return;
        }
        if let Some((_, _, ref mut content)) = self.editing_text {
            content.push(ch);
        }
    }

    /// Remove the last character from the active text draft, if any.
    pub fn backspace_text(&mut self) {
        if let Some((_, _, ref mut content)) = self.editing_text {
            content.pop();
        }
    }

    /// Commit the active text draft into `annotations` (no-op if empty).
    pub fn commit_text(&mut self) {
        let Some((x, y, content)) = self.editing_text.take() else {
            return;
        };
        if content.is_empty() {
            return;
        }
        self.annotations.push(Annotation::Text {
            x,
            y,
            content,
            color: self.current_color(),
            size: ANNOTATE_DEFAULT_TEXT_SIZE,
        });
        self.redo_stack.clear();
    }

    /// Cancel any in-progress draft, crop drag, or text input. Returns `true` if anything was cancelled.
    pub fn cancel_active(&mut self) -> bool {
        let had_active = self.active_draft.is_some()
            || self.active_crop_drag.is_some()
            || self.editing_text.is_some()
            || self.drag_anchor.is_some();
        self.active_draft = None;
        self.active_crop_drag = None;
        self.editing_text = None;
        self.drag_anchor = None;
        had_active
    }

    /// Undo the most recent committed annotation, moving it onto `redo_stack`.
    pub fn undo(&mut self) -> bool {
        let Some(ann) = self.annotations.pop() else {
            return false;
        };
        self.redo_stack.push(ann);
        true
    }

    /// Re-apply the most recently undone annotation from `redo_stack`.
    pub fn redo(&mut self) -> bool {
        let Some(ann) = self.redo_stack.pop() else {
            return false;
        };
        self.annotations.push(ann);
        true
    }

    /// Return `self.crop` clamped to `(image_w, image_h)`, or full `(0, 0, image_w, image_h)` when unset/empty.
    pub fn effective_crop(&self) -> CropRect {
        if self.image_w == 0 || self.image_h == 0 {
            return CropRect { x: 0, y: 0, width: 0, height: 0 };
        }
        let Some(crop) = self.crop else {
            return CropRect { x: 0, y: 0, width: self.image_w, height: self.image_h };
        };
        let x = crop.x.min(self.image_w);
        let y = crop.y.min(self.image_h);
        let width = crop.width.min(self.image_w.saturating_sub(x));
        let height = crop.height.min(self.image_h.saturating_sub(y));
        if width == 0 || height == 0 {
            return CropRect { x: 0, y: 0, width: self.image_w, height: self.image_h };
        }
        CropRect { x, y, width, height }
    }
}

#[inline]
fn emit_tri(out: &mut Vec<[f32; 6]>, a: (f32, f32), b: (f32, f32), c: (f32, f32), col: [f32; 4]) {
    out.push([a.0, a.1, col[0], col[1], col[2], col[3]]);
    out.push([b.0, b.1, col[0], col[1], col[2], col[3]]);
    out.push([c.0, c.1, col[0], col[1], col[2], col[3]]);
}

#[inline]
fn emit_quad(
    out: &mut Vec<[f32; 6]>,
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    p3: (f32, f32),
    col: [f32; 4],
) {
    emit_tri(out, p0, p1, p2, col);
    emit_tri(out, p0, p2, p3, col);
}

fn transform_valid_params(width: f32, scale: f32, offset: (f32, f32), color: Rgba) -> bool {
    width.is_finite()
        && width > 0.0
        && scale.is_finite()
        && scale > 0.0
        && offset.0.is_finite()
        && offset.1.is_finite()
        && color.a > 0
}

/// Append premultiplied `GL_TRIANGLES` vertices for a stroke polyline into `out`.
///
/// Adjacent segment joints use non-overlapping exterior bevel wedges so translucent
/// highlighter strokes do not double-blend at bends.
pub fn tessellate_polyline(
    points: &[(f32, f32)],
    width: f32,
    color: Rgba,
    offset: (f32, f32),
    scale: f32,
    out: &mut Vec<[f32; 6]>,
) {
    if points.is_empty() || !transform_valid_params(width, scale, offset, color) {
        return;
    }

    let c = rgba_to_premul_f32(color);
    let half_w = (width * scale).max(1.0) * 0.5;

    let mut first_pt: Option<(f32, f32)> = None;
    let mut prev_pt: Option<(f32, f32)> = None;
    let mut prev_dir: Option<(f32, f32)> = None;
    let mut prev_edge: Option<((f32, f32), (f32, f32))> = None;
    let mut emitted_segment = false;

    for &(px, py) in points {
        if !px.is_finite() || !py.is_finite() {
            continue;
        }
        let cur = (offset.0 + px * scale, offset.1 + py * scale);
        if first_pt.is_none() {
            first_pt = Some(cur);
        }

        let Some(p0) = prev_pt else {
            prev_pt = Some(cur);
            continue;
        };

        let dx = cur.0 - p0.0;
        let dy = cur.1 - p0.1;
        let len = dx.hypot(dy);
        if len <= 1e-4 {
            continue;
        }

        let ux = dx / len;
        let uy = dy / len;
        let nx = -uy * half_w;
        let ny = ux * half_w;

        let a0 = (p0.0 + nx, p0.1 + ny);
        let b0 = (p0.0 - nx, p0.1 - ny);
        let a1 = (cur.0 + nx, cur.1 + ny);
        let b1 = (cur.0 - nx, cur.1 - ny);

        if let (Some((dux, duy)), Some((prev_a1, prev_b1))) = (prev_dir, prev_edge) {
            let cross = dux * uy - duy * ux;
            if cross > 1e-4 {
                emit_tri(out, p0, prev_b1, b0, c);
            } else if cross < -1e-4 {
                emit_tri(out, p0, a0, prev_a1, c);
            }
        }

        emit_quad(out, a0, b0, b1, a1, c);
        prev_pt = Some(cur);
        prev_dir = Some((ux, uy));
        prev_edge = Some((a1, b1));
        emitted_segment = true;
    }

    if !emitted_segment {
        if let Some(p0) = first_pt {
            emit_quad(
                out,
                (p0.0 - half_w, p0.1 - half_w),
                (p0.0 - half_w, p0.1 + half_w),
                (p0.0 + half_w, p0.1 + half_w),
                (p0.0 + half_w, p0.1 - half_w),
                c,
            );
        }
    }
}

/// Append premultiplied `GL_TRIANGLES` vertices for an arrow from `start` to `end` into `out`.
pub fn tessellate_arrow(
    start: (f32, f32),
    end: (f32, f32),
    width: f32,
    color: Rgba,
    offset: (f32, f32),
    scale: f32,
    out: &mut Vec<[f32; 6]>,
) {
    if !transform_valid_params(width, scale, offset, color)
        || !start.0.is_finite()
        || !start.1.is_finite()
        || !end.0.is_finite()
        || !end.1.is_finite()
    {
        return;
    }

    let p0 = (offset.0 + start.0 * scale, offset.1 + start.1 * scale);
    let p1 = (offset.0 + end.0 * scale, offset.1 + end.1 * scale);
    let dx = p1.0 - p0.0;
    let dy = p1.1 - p0.1;
    let len = dx.hypot(dy);
    if len <= 1e-3 {
        return;
    }

    let c = rgba_to_premul_f32(color);
    let ux = dx / len;
    let uy = dy / len;
    let nx = -uy;
    let ny = ux;

    let sw = (width * scale).max(1.0);
    let half_w = sw * 0.5;
    let head_len = (sw * 4.0).max(12.0 * scale).min(len * 0.65);
    let head_half_w = (sw * 2.2).max(6.0 * scale);
    let shaft_end = (p1.0 - ux * head_len, p1.1 - uy * head_len);

    if len > head_len + 1e-3 {
        emit_quad(
            out,
            (p0.0 + nx * half_w, p0.1 + ny * half_w),
            (p0.0 - nx * half_w, p0.1 - ny * half_w),
            (shaft_end.0 - nx * half_w, shaft_end.1 - ny * half_w),
            (shaft_end.0 + nx * half_w, shaft_end.1 + ny * half_w),
            c,
        );
    }

    let wing_l = (shaft_end.0 + nx * head_half_w, shaft_end.1 + ny * head_half_w);
    let wing_r = (shaft_end.0 - nx * head_half_w, shaft_end.1 - ny * head_half_w);
    emit_tri(out, p1, wing_l, wing_r, c);
}

/// Append premultiplied `GL_TRIANGLES` vertices for a hollow rectangle outline into `out`.
pub fn tessellate_rect_outline(
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    width: f32,
    color: Rgba,
    offset: (f32, f32),
    scale: f32,
    out: &mut Vec<[f32; 6]>,
) {
    if !transform_valid_params(width, scale, offset, color)
        || !x.is_finite()
        || !y.is_finite()
        || !w.is_finite()
        || !h.is_finite()
        || w <= 0.0
        || h <= 0.0
    {
        return;
    }

    let c = rgba_to_premul_f32(color);
    let rx = offset.0 + x * scale;
    let ry = offset.1 + y * scale;
    let rw = w * scale;
    let rh = h * scale;
    let t = (width * scale).max(1.0);

    if rw <= t * 2.0 || rh <= t * 2.0 {
        emit_quad(out, (rx, ry), (rx, ry + rh), (rx + rw, ry + rh), (rx + rw, ry), c);
        return;
    }

    // Top bar
    emit_quad(out, (rx, ry), (rx, ry + t), (rx + rw, ry + t), (rx + rw, ry), c);
    // Bottom bar
    emit_quad(out, (rx, ry + rh - t), (rx, ry + rh), (rx + rw, ry + rh), (rx + rw, ry + rh - t), c);
    // Left inner bar
    emit_quad(out, (rx, ry + t), (rx, ry + rh - t), (rx + t, ry + rh - t), (rx + t, ry + t), c);
    // Right inner bar
    emit_quad(
        out,
        (rx + rw - t, ry + t),
        (rx + rw - t, ry + rh - t),
        (rx + rw, ry + rh - t),
        (rx + rw, ry + t),
        c,
    );
}

fn flush_triangles(renderer: &mut GlesRenderer, scratch: &mut Vec<[f32; 6]>) {
    if !scratch.is_empty() {
        renderer.draw_triangles(scratch);
        scratch.clear();
    }
}

/// Composite all annotations (and optionally active drafts + text caret) onto the current render target.
#[allow(clippy::too_many_arguments)]
pub fn render_annotations_to_renderer(
    renderer: &mut GlesRenderer,
    text: &mut TextEngine,
    theme: &ThemeConfig,
    base_tex: &GlesTexture,
    doc: &AnnotateDocument,
    canvas_origin: (f32, f32),
    zoom: f32,
    include_drafts: bool,
    scratch: &mut Vec<[f32; 6]>,
) {
    scratch.clear();
    if !zoom.is_finite() || zoom <= 0.0 {
        return;
    }

    let draft = include_drafts
        .then_some(doc.active_draft.as_ref())
        .flatten();
    for ann in doc.annotations.iter().chain(draft) {
        match ann {
            Annotation::Arrow { start, end, color, width } => {
                tessellate_arrow(*start, *end, *width, *color, canvas_origin, zoom, scratch);
            }
            Annotation::Rect { x, y, w, h, color, width } => {
                tessellate_rect_outline(
                    *x,
                    *y,
                    *w,
                    *h,
                    *width,
                    *color,
                    canvas_origin,
                    zoom,
                    scratch,
                );
            }
            Annotation::Stroke { points, color, width, .. } => {
                tessellate_polyline(points, *width, *color, canvas_origin, zoom, scratch);
            }
            Annotation::Text { x, y, content, color, size } => {
                flush_triangles(renderer, scratch);
                if !content.is_empty() {
                    let font_px = (*size * zoom).max(1.0);
                    let shaped = text.shape_line(content, &theme.font, font_px, false, None);
                    renderer.sync_text_atlas(text);
                    renderer.draw_text(
                        canvas_origin.0 + *x * zoom,
                        canvas_origin.1 + *y * zoom,
                        &shaped,
                        *color,
                    );
                }
            }
            Annotation::Redact { x, y, w, h, mode, strength } => {
                flush_triangles(renderer, scratch);
                let tex_w = base_tex.width() as f32;
                let tex_h = base_tex.height() as f32;
                if tex_w > 0.0 && tex_h > 0.0 && *w > 0.0 && *h > 0.0 {
                    let u0 = (*x / tex_w).clamp(0.0, 1.0);
                    let v0 = (*y / tex_h).clamp(0.0, 1.0);
                    let u1 = ((*x + *w) / tex_w).clamp(0.0, 1.0);
                    let v1 = ((*y + *h) / tex_h).clamp(0.0, 1.0);
                    let dst_rect = RectF {
                        x: canvas_origin.0 + *x * zoom,
                        y: canvas_origin.1 + *y * zoom,
                        width: *w * zoom,
                        height: *h * zoom,
                    };
                    renderer.draw_redacted_texture_region(
                        dst_rect,
                        base_tex,
                        [u0, v0, (u1 - u0).max(0.0), (v1 - v0).max(0.0)],
                        *mode,
                        *strength,
                    );
                }
            }
        }
    }

    flush_triangles(renderer, scratch);

    if include_drafts {
        if let Some((tx, ty, ref content)) = doc.editing_text {
            let sx = canvas_origin.0 + tx * zoom;
            let sy = canvas_origin.1 + ty * zoom;
            let font_px = (ANNOTATE_DEFAULT_TEXT_SIZE * zoom).max(1.0);
            let shaped = text.shape_line(content, &theme.font, font_px, false, None);
            let color = doc.current_color();
            if !content.is_empty() {
                renderer.sync_text_atlas(text);
                renderer.draw_text(sx, sy, &shaped, color);
            }
            let caret_h = shaped.height.max(font_px * 1.25);
            let caret_w = (2.0 * zoom).max(1.5);
            renderer.draw_rounded_rect(
                RectF {
                    x: sx + shaped.width + 1.0,
                    y: sy,
                    width: caret_w,
                    height: caret_h,
                },
                RoundedRectStyle {
                    fill: color,
                    radius: 1.0,
                    border_width: 0.0,
                    border_color: Rgba::new(0, 0, 0, 0),
                    shadow_radius: 0.0,
                    shadow_offset_y: 0.0,
                    shadow_color: Rgba::new(0, 0, 0, 0),
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_tools_undo_redo_and_crop_clamping() {
        let mut doc = AnnotateDocument::new(800, 600);
        assert_eq!(doc.tool, AnnotateTool::Arrow);
        assert_eq!(doc.effective_crop(), CropRect { x: 0, y: 0, width: 800, height: 600 });

        // Arrow drag
        doc.pointer_down(10.0, 20.0);
        doc.pointer_move(110.0, 70.0);
        assert!(matches!(doc.active_draft, Some(Annotation::Arrow { .. })));
        doc.pointer_up(110.0, 70.0);
        assert!(doc.active_draft.is_none());
        assert_eq!(doc.annotations.len(), 1);

        // Rect dragged up-and-left normalizes to non-negative (x, y, w, h) while keeping press anchor.
        doc.set_tool(AnnotateTool::Rect);
        doc.color_idx = 2; // Green
        doc.stroke_idx = 2; // 8.0
        doc.pointer_down(200.0, 150.0);
        doc.pointer_move(120.0, 80.0);
        assert_eq!(
            doc.active_draft,
            Some(Annotation::Rect {
                x: 120.0,
                y: 80.0,
                w: 80.0,
                h: 70.0,
                color: ANNOTATE_PALETTE[2],
                width: 8.0,
            })
        );
        doc.pointer_move(250.0, 210.0);
        doc.pointer_up(250.0, 210.0);
        assert_eq!(
            doc.annotations.last(),
            Some(&Annotation::Rect {
                x: 200.0,
                y: 150.0,
                w: 50.0,
                h: 60.0,
                color: ANNOTATE_PALETTE[2],
                width: 8.0,
            })
        );

        // Highlighter uses reduced alpha & widened stroke.
        doc.set_tool(AnnotateTool::Highlighter);
        doc.stroke_idx = 0; // 2.0 * 4 = 8.0
        doc.pointer_down(10.0, 10.0);
        doc.pointer_move(50.0, 10.0);
        doc.pointer_up(50.0, 10.0);
        match doc.annotations.last() {
            Some(Annotation::Stroke { points, color, width, highlighter }) => {
                assert_eq!(points.len(), 2);
                assert_eq!(color.a, ANNOTATE_HIGHLIGHTER_ALPHA);
                assert_eq!(*width, 2.0 * ANNOTATE_HIGHLIGHTER_WIDTH_MULT);
                assert!(*highlighter);
            }
            other => panic!("expected highlighter stroke, got {other:?}"),
        }

        // Blur & Pixelate clamp to image bounds and normalize up-left drags.
        doc.set_tool(AnnotateTool::Blur);
        doc.pointer_down(50.0, 40.0);
        doc.pointer_move(-20.0, -10.0);
        doc.pointer_up(-20.0, -10.0);
        assert_eq!(
            doc.annotations.last(),
            Some(&Annotation::Redact {
                x: 0.0,
                y: 0.0,
                w: 50.0,
                h: 40.0,
                mode: RedactMode::Blur,
                strength: ANNOTATE_DEFAULT_BLUR_STRENGTH,
            })
        );

        doc.set_tool(AnnotateTool::Pixelate);
        doc.pointer_down(750.0, 560.0);
        doc.pointer_up(900.0, 700.0);
        assert_eq!(
            doc.annotations.last(),
            Some(&Annotation::Redact {
                x: 750.0,
                y: 560.0,
                w: 50.0,
                h: 40.0,
                mode: RedactMode::Pixelate,
                strength: ANNOTATE_DEFAULT_PIXELATE_STRENGTH,
            })
        );

        // Text editing, backspace, and commit on tool switch.
        doc.set_tool(AnnotateTool::Text);
        doc.pointer_down(30.0, 40.0);
        doc.push_text_char('H');
        doc.push_text_char('i');
        doc.push_text_char('!');
        doc.backspace_text();
        assert_eq!(doc.editing_text, Some((30.0, 40.0, "Hi".to_string())));
        doc.set_tool(AnnotateTool::Pen);
        assert!(doc.editing_text.is_none());
        assert_eq!(
            doc.annotations.last(),
            Some(&Annotation::Text {
                x: 30.0,
                y: 40.0,
                content: "Hi".to_string(),
                color: ANNOTATE_PALETTE[2],
                size: ANNOTATE_DEFAULT_TEXT_SIZE,
            })
        );

        // Cancel active text without committing.
        doc.set_tool(AnnotateTool::Text);
        doc.pointer_down(10.0, 10.0);
        doc.push_text_char('X');
        assert!(doc.cancel_active());
        assert!(!doc.cancel_active());
        assert_eq!(doc.annotations.len(), 6);

        // Undo / Redo + clearing redo_stack on new edit.
        assert!(doc.undo());
        assert_eq!(doc.annotations.len(), 5);
        assert_eq!(doc.redo_stack.len(), 1);
        assert!(doc.redo());
        assert_eq!(doc.annotations.len(), 6);
        assert!(doc.redo_stack.is_empty());
        assert!(!doc.redo());

        assert!(doc.undo());
        doc.set_tool(AnnotateTool::Arrow);
        doc.pointer_down(0.0, 0.0);
        doc.pointer_up(50.0, 0.0);
        assert!(doc.redo_stack.is_empty());

        // Crop drag and out-of-bounds crop clamping.
        doc.set_tool(AnnotateTool::Crop);
        doc.pointer_down(100.0, 50.0);
        doc.pointer_move(300.0, 250.0);
        doc.pointer_up(300.0, 250.0);
        assert_eq!(doc.effective_crop(), CropRect { x: 100, y: 50, width: 200, height: 200 });

        doc.crop = Some(CropRect { x: 700, y: 500, width: 300, height: 300 });
        assert_eq!(doc.effective_crop(), CropRect { x: 700, y: 500, width: 100, height: 100 });

        doc.crop = Some(CropRect { x: 900, y: 700, width: 50, height: 50 });
        assert_eq!(doc.effective_crop(), CropRect { x: 0, y: 0, width: 800, height: 600 });
    }

    #[test]
    fn tessellators_emit_valid_triangles_and_reuse_scratch() {
        let mut scratch = Vec::with_capacity(128);
        let initial_cap = scratch.capacity();
        let color = Rgba::new(200, 100, 50, 128);

        tessellate_polyline(
            &[(0.0, 0.0), (50.0, 0.0), (50.0, 50.0)],
            4.0,
            color,
            (10.0, 20.0),
            2.0,
            &mut scratch,
        );
        assert!(!scratch.is_empty());
        assert_eq!(scratch.len() % 3, 0);
        // 2 segments (12 verts) + 1 exterior bevel wedge (3 verts) = 15 verts
        assert_eq!(scratch.len(), 15);
        for v in &scratch {
            assert!(v.iter().all(|f| f.is_finite()));
            // Premultiplied alpha invariant: r,g,b <= a
            assert!(v[2] <= v[5] + 1e-6);
            assert!(v[3] <= v[5] + 1e-6);
            assert!(v[4] <= v[5] + 1e-6);
        }

        // Single-point stroke emits a dot quad (6 vertices).
        scratch.clear();
        tessellate_polyline(&[(10.0, 15.0)], 4.0, color, (0.0, 0.0), 1.0, &mut scratch);
        assert_eq!(scratch.len(), 6);

        // Arrow emits shaft + arrowhead (9 vertices).
        scratch.clear();
        tessellate_arrow((0.0, 0.0), (100.0, 0.0), 4.0, color, (5.0, 5.0), 1.0, &mut scratch);
        assert_eq!(scratch.len(), 9);
        for v in &scratch {
            assert!(v.iter().all(|f| f.is_finite()));
        }

        // Hollow rectangle emits 4 non-overlapping bars = 24 vertices.
        scratch.clear();
        tessellate_rect_outline(10.0, 10.0, 100.0, 80.0, 4.0, color, (0.0, 0.0), 1.0, &mut scratch);
        assert_eq!(scratch.len(), 24);
        for v in &scratch {
            assert!(v.iter().all(|f| f.is_finite()));
        }

        // Verify scratch buffer capacity was reused without reallocating.
        assert_eq!(scratch.capacity(), initial_cap);
    }
}
