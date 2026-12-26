use {
    cosmic_text::{SwashContent, SwashImage},
    skrifa::{
        color::{Brush, ColorGlyph, ColorPainter, ColorStop, CompositeMode, Extend},
        outline::{DrawSettings, OutlineGlyphCollection, OutlinePen},
        prelude::{LocationRef, Size},
        raw::{types::BoundingBox, TableProvider},
        FontRef, GlyphId, MetadataProvider,
    },
    swash::{scale::Source, zeno::Placement},
    tiny_skia::{
        BlendMode, Color, FillRule, FilterQuality, GradientStop, LinearGradient, Mask, Paint, Path,
        PathBuilder, Pixmap, PixmapPaint, Point, PremultipliedColorU8, RadialGradient, Rect,
        SpreadMode, Transform,
    },
};

const MAX_GLYPH_DIM: i32 = 256;

/// Returns `true` iff the font face at `(font_data, face_index)` contains an OpenType `COLR` table.
/// Used by `TextEngine` to cache per-`fontdb::ID` eligibility in O(1) without poisoning the cache on non-COLR glyphs.
pub fn font_has_colr(font_data: &[u8], face_index: u32) -> bool {
    FontRef::from_index(font_data, face_index)
        .ok()
        .is_some_and(|f| TableProvider::colr(&f).is_ok())
}

/// Rasterizes a COLRv0/v1 color glyph from raw font bytes at `font_size_px`.
/// Returns `None` if the font has no `COLR` entry for `glyph_id`, or if the glyph
/// has an empty bounding box or invalid dimensions.
/// Returned `SwashImage` has `content: SwashContent::Color`, `source: swash::scale::Source::ColorOutline(0)`,
/// straight (unpremultiplied) RGBA8 pixels, and baseline-relative `Placement { left, top, width, height }` matching `swash`.
pub fn rasterize_colr_glyph(
    font_data: &[u8],
    face_index: u32,
    glyph_id: u16,
    font_size_px: f32,
    foreground: [u8; 4],
) -> Option<SwashImage> {
    if !font_size_px.is_finite() || font_size_px <= 0.0 {
        return None;
    }

    let font = FontRef::from_index(font_data, face_index).ok()?;
    let gid = GlyphId::from(glyph_id);
    let color_glyph = font.color_glyphs().get(gid)?;

    let upem = font
        .metrics(Size::unscaled(), LocationRef::default())
        .units_per_em;
    if upem == 0 {
        return None;
    }
    let scale = font_size_px / f32::from(upem);

    let bbox = compute_glyph_bounds(&font, &color_glyph, gid, font_size_px, upem, scale)?;
    if !bbox.x_min.is_finite()
        || !bbox.y_min.is_finite()
        || !bbox.x_max.is_finite()
        || !bbox.y_max.is_finite()
        || bbox.x_max <= bbox.x_min
        || bbox.y_max <= bbox.y_min
    {
        return None;
    }

    // Clamp interior bounds to leave room for 1 px anti-aliasing padding within MAX_GLYPH_DIM.
    let min_x = (bbox.x_min.floor() as i32).saturating_sub(1);
    let max_x = (bbox.x_max.ceil() as i32).saturating_add(1);
    let min_y = (bbox.y_min.floor() as i32).saturating_sub(1);
    let max_y = (bbox.y_max.ceil() as i32).saturating_add(1);
    let width = max_x.saturating_sub(min_x).clamp(0, MAX_GLYPH_DIM) as u32;
    let height = max_y.saturating_sub(min_y).clamp(0, MAX_GLYPH_DIM) as u32;
    if width == 0 || height == 0 {
        return None;
    }

    let pixmap = Pixmap::new(width, height)?;
    let palettes = font.color_palettes();
    let palette = palettes.get(0);
    let palette_colors = palette.as_ref().map_or(&[][..], |p| p.colors());

    // ColorGlyph::paint emits unscaled Y-up font units; map into Y-down pixmap coordinates
    // where placement.left = min_x and placement.top = max_y.
    let root_transform =
        Transform::from_scale(scale, -scale).post_translate(-min_x as f32, max_y as f32);

    let mut painter = TinySkiaColorPainter {
        width,
        height,
        base: pixmap,
        layers: Vec::new(),
        transforms: vec![root_transform],
        clip_stack: Vec::new(),
        outlines: font.outline_glyphs(),
        palette: palette_colors,
        foreground,
    };

    color_glyph
        .paint(LocationRef::default(), &mut painter)
        .ok()?;

    if !painter.base.pixels().iter().any(|p| p.alpha() > 0) {
        return None;
    }

    let data = painter.base.take_demultiplied();
    Some(SwashImage {
        source: Source::ColorOutline(0),
        content: SwashContent::Color,
        placement: Placement { left: min_x, top: max_y, width, height },
        data,
    })
}

fn compute_glyph_bounds(
    font: &FontRef<'_>,
    color_glyph: &ColorGlyph<'_>,
    gid: GlyphId,
    font_size_px: f32,
    upem: u16,
    scale: f32,
) -> Option<BoundingBox<f32>> {
    if let Some(bb) = color_glyph.bounding_box(LocationRef::default(), Size::new(font_size_px)) {
        return Some(bb);
    }

    // COLRv0 has no ClipBox table; fall back to advance width and hhea vertical metrics.
    let advance_px = font
        .glyph_metrics(Size::unscaled(), LocationRef::default())
        .advance_width(gid)
        .unwrap_or(f32::from(upem))
        * scale;
    let (ascender, descender) = if let Ok(hhea) = font.hhea() {
        (f32::from(hhea.ascender().to_i16()), f32::from(hhea.descender().to_i16()))
    } else {
        let metrics = font.metrics(Size::unscaled(), LocationRef::default());
        (metrics.ascent, metrics.descent)
    };

    Some(BoundingBox {
        x_min: 0.0,
        y_min: descender * scale,
        x_max: advance_px.max(font_size_px).ceil(),
        y_max: ascender * scale,
    })
}

struct PathPen(PathBuilder);

impl OutlinePen for PathPen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.move_to(x, y);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.0.line_to(x, y);
    }

    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        self.0.quad_to(cx0, cy0, x, y);
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.0.cubic_to(cx0, cy0, cx1, cy1, x, y);
    }

    fn close(&mut self) {
        self.0.close();
    }
}

struct TinySkiaColorPainter<'a> {
    width: u32,
    height: u32,
    base: Pixmap,
    layers: Vec<(Pixmap, BlendMode)>,
    transforms: Vec<Transform>,
    clip_stack: Vec<Option<Mask>>,
    outlines: OutlineGlyphCollection<'a>,
    palette: &'a [skrifa::color::Color],
    foreground: [u8; 4],
}

impl<'a> TinySkiaColorPainter<'a> {
    fn current_transform(&self) -> Transform {
        self.transforms
            .last()
            .copied()
            .unwrap_or_else(Transform::identity)
    }

    fn active_mask(&self) -> Option<&Mask> {
        self.clip_stack.last().and_then(|m| m.as_ref())
    }

    fn outline_path(&self, glyph_id: GlyphId) -> Option<Path> {
        let outline = self.outlines.get(glyph_id)?;
        let mut pen = PathPen(PathBuilder::new());
        outline
            .draw(DrawSettings::unhinted(Size::unscaled(), LocationRef::default()), &mut pen)
            .ok()?;
        pen.0.finish()
    }

    fn push_clip_path(&mut self, path: Option<Path>) {
        let transform = self.current_transform();
        let parent_mask = self.active_mask();
        let new_mask = match (parent_mask, path) {
            (_, None) => Mask::new(self.width, self.height),
            (Some(parent), Some(path)) => {
                let mut mask = parent.clone();
                mask.intersect_path(&path, FillRule::Winding, true, transform);
                Some(mask)
            }
            (None, Some(path)) => {
                let mut mask = Mask::new(self.width, self.height);
                if let Some(m) = mask.as_mut() {
                    m.fill_path(&path, FillRule::Winding, true, transform);
                }
                mask
            }
        };
        self.clip_stack.push(new_mask);
    }

    fn fill_canvas(&mut self, paint: &Paint<'_>) {
        let Some(rect) = Rect::from_xywh(0.0, 0.0, self.width as f32, self.height as f32) else {
            return;
        };
        let mask = self.clip_stack.last().and_then(|m| m.as_ref());
        let pixmap = self.layers.last_mut().map_or(&mut self.base, |(p, _)| p);
        pixmap.fill_rect(rect, paint, Transform::identity(), mask);
    }

    fn fill_solid(&mut self, palette_index: u16, alpha: f32) {
        let color = resolve_color(self.palette, self.foreground, palette_index, alpha);
        let mut paint = Paint::default();
        paint.set_color(color);
        self.fill_canvas(&paint);
    }

    fn fill_sweep_gradient(
        &mut self,
        c0: skrifa::raw::types::Point<f32>,
        start_angle: f32,
        end_angle: f32,
        color_stops: &[ColorStop],
        extend: Extend,
    ) {
        if color_stops.is_empty() {
            return;
        }
        if color_stops.len() == 1 {
            let stop = color_stops[0];
            self.fill_solid(stop.palette_index, stop.alpha);
            return;
        }

        let span = end_angle - start_angle;
        if !span.is_finite() || span.abs() <= 1e-6 {
            if matches!(extend, Extend::Pad) {
                let stop = color_stops[0];
                self.fill_solid(stop.palette_index, stop.alpha);
            }
            return;
        }

        let Some(inv_transform) = self.current_transform().invert() else {
            return;
        };
        let Some(mut tmp) = Pixmap::new(self.width, self.height) else {
            return;
        };

        let stops: Vec<(f32, [f32; 4])> = color_stops
            .iter()
            .map(|s| {
                let c = resolve_color(self.palette, self.foreground, s.palette_index, s.alpha);
                let premul = c.premultiply();
                (s.offset, [premul.red(), premul.green(), premul.blue(), premul.alpha()])
            })
            .collect();

        let width = self.width;
        let height = self.height;
        let mask_data = self.active_mask().map(|m| m.data());
        let pixels = tmp.pixels_mut();

        for py in 0..height {
            for px in 0..width {
                let idx = (py as usize) * (width as usize) + (px as usize);
                if let Some(m) = mask_data {
                    if m[idx] == 0 {
                        continue;
                    }
                }
                let mut pt = Point::from_xy(px as f32 + 0.5, py as f32 + 0.5);
                inv_transform.map_point(&mut pt);
                let dx = pt.x - c0.x;
                let dy = pt.y - c0.y;
                // skrifa normalizes SweepGradient angles to clockwise degrees in Y-down space
                // (360 - font_ccw_angle), which in Y-up brush coordinates is (-dy).atan2(dx).
                let angle_deg = (-dy).atan2(dx).to_degrees().rem_euclid(360.0);
                let t = sweep_gradient_t(angle_deg, start_angle, span, extend);
                pixels[idx] = sample_premultiplied_stops(&stops, t);
            }
        }

        let paint = PixmapPaint {
            opacity: 1.0,
            blend_mode: BlendMode::SourceOver,
            quality: FilterQuality::Nearest,
        };
        let mask = self.clip_stack.last().and_then(|m| m.as_ref());
        let pixmap = self.layers.last_mut().map_or(&mut self.base, |(p, _)| p);
        pixmap.draw_pixmap(0, 0, tmp.as_ref(), &paint, Transform::identity(), mask);
    }
}

impl ColorPainter for TinySkiaColorPainter<'_> {
    fn push_transform(&mut self, transform: skrifa::color::Transform) {
        let ts = Transform::from_row(
            transform.xx,
            transform.yx,
            transform.xy,
            transform.yy,
            transform.dx,
            transform.dy,
        );
        let next = self.current_transform().pre_concat(ts);
        self.transforms.push(next);
    }

    fn pop_transform(&mut self) {
        if self.transforms.len() > 1 {
            self.transforms.pop();
        }
    }

    fn push_clip_glyph(&mut self, glyph_id: GlyphId) {
        let path = self.outline_path(glyph_id);
        self.push_clip_path(path);
    }

    fn push_clip_box(&mut self, clip_box: BoundingBox<f32>) {
        let path = Rect::from_ltrb(clip_box.x_min, clip_box.y_min, clip_box.x_max, clip_box.y_max)
            .map(PathBuilder::from_rect);
        self.push_clip_path(path);
    }

    fn pop_clip(&mut self) {
        self.clip_stack.pop();
    }

    fn fill(&mut self, brush: Brush<'_>) {
        match brush {
            Brush::Solid { palette_index, alpha } => self.fill_solid(palette_index, alpha),
            Brush::LinearGradient { p0, p1, color_stops, extend } => {
                if color_stops.is_empty() {
                    return;
                }
                let stops = build_gradient_stops(self.palette, self.foreground, color_stops);
                let Some(shader) = LinearGradient::new(
                    Point::from_xy(p0.x, p0.y),
                    Point::from_xy(p1.x, p1.y),
                    stops,
                    map_extend(extend),
                    self.current_transform(),
                ) else {
                    return;
                };
                let paint = Paint { shader, ..Paint::default() };
                self.fill_canvas(&paint);
            }
            Brush::RadialGradient { c0, r0, c1, r1, color_stops, extend } => {
                if color_stops.is_empty() {
                    return;
                }
                let stops = build_gradient_stops(self.palette, self.foreground, color_stops);
                let Some(shader) = RadialGradient::new(
                    Point::from_xy(c0.x, c0.y),
                    r0.max(0.0),
                    Point::from_xy(c1.x, c1.y),
                    r1.max(0.0),
                    stops,
                    map_extend(extend),
                    self.current_transform(),
                ) else {
                    return;
                };
                let paint = Paint { shader, ..Paint::default() };
                self.fill_canvas(&paint);
            }
            Brush::SweepGradient { c0, start_angle, end_angle, color_stops, extend } => {
                self.fill_sweep_gradient(c0, start_angle, end_angle, color_stops, extend)
            }
        }
    }

    fn fill_glyph(
        &mut self,
        glyph_id: GlyphId,
        brush_transform: Option<skrifa::color::Transform>,
        brush: Brush<'_>,
    ) {
        // Fast path for un-transformed solid fills (all COLRv0 layers and most COLRv1 solid paints):
        // fill the glyph path directly without allocating an intermediate clip mask.
        if brush_transform.is_none() {
            if let Brush::Solid { palette_index, alpha } = brush {
                let Some(path) = self.outline_path(glyph_id) else {
                    return;
                };
                let color = resolve_color(self.palette, self.foreground, palette_index, alpha);
                let mut paint = Paint::default();
                paint.set_color(color);
                let transform = self.current_transform();
                let mask = self.clip_stack.last().and_then(|m| m.as_ref());
                let pixmap = self.layers.last_mut().map_or(&mut self.base, |(p, _)| p);
                pixmap.fill_path(&path, &paint, FillRule::Winding, transform, mask);
                return;
            }
        }

        self.push_clip_glyph(glyph_id);
        if let Some(wrap_in_transform) = brush_transform {
            self.push_transform(wrap_in_transform);
            self.fill(brush);
            self.pop_transform();
        } else {
            self.fill(brush);
        }
        self.pop_clip();
    }

    fn push_layer(&mut self, composite_mode: CompositeMode) {
        if let Some(layer) = Pixmap::new(self.width, self.height) {
            self.layers
                .push((layer, map_composite_mode(composite_mode)));
        }
    }

    fn pop_layer(&mut self) {
        let Some((layer, blend_mode)) = self.layers.pop() else {
            return;
        };
        let paint = PixmapPaint { opacity: 1.0, blend_mode, quality: FilterQuality::Nearest };
        let mask = self.clip_stack.last().and_then(|m| m.as_ref());
        let parent = self.layers.last_mut().map_or(&mut self.base, |(p, _)| p);
        parent.draw_pixmap(0, 0, layer.as_ref(), &paint, Transform::identity(), mask);
    }
}

fn resolve_color(
    palette: &[skrifa::color::Color],
    foreground: [u8; 4],
    palette_index: u16,
    alpha: f32,
) -> Color {
    let (r, g, b, a) = if palette_index == 0xFFFF {
        (foreground[0], foreground[1], foreground[2], foreground[3])
    } else if let Some(entry) = palette.get(usize::from(palette_index)) {
        (entry.red, entry.green, entry.blue, entry.alpha)
    } else {
        return Color::TRANSPARENT;
    };
    let final_alpha = ((f32::from(a) / 255.0) * alpha).clamp(0.0, 1.0);
    Color::from_rgba(f32::from(r) / 255.0, f32::from(g) / 255.0, f32::from(b) / 255.0, final_alpha)
        .unwrap_or(Color::TRANSPARENT)
}

fn build_gradient_stops(
    palette: &[skrifa::color::Color],
    foreground: [u8; 4],
    color_stops: &[ColorStop],
) -> Vec<GradientStop> {
    color_stops
        .iter()
        .map(|s| {
            let color = resolve_color(palette, foreground, s.palette_index, s.alpha);
            GradientStop::new(s.offset, color)
        })
        .collect()
}

fn sample_premultiplied_stops(stops: &[(f32, [f32; 4])], t: f32) -> PremultipliedColorU8 {
    let first = stops[0];
    if t <= first.0 {
        return premul_f32_to_u8(first.1);
    }
    let last = stops[stops.len() - 1];
    if t >= last.0 {
        return premul_f32_to_u8(last.1);
    }
    for window in stops.windows(2) {
        let (t0, c0) = window[0];
        let (t1, c1) = window[1];
        if t <= t1 {
            let span = t1 - t0;
            if span <= 1e-6 {
                return premul_f32_to_u8(c1);
            }
            let frac = ((t - t0) / span).clamp(0.0, 1.0);
            let interp = [
                c0[0] + (c1[0] - c0[0]) * frac,
                c0[1] + (c1[1] - c0[1]) * frac,
                c0[2] + (c1[2] - c0[2]) * frac,
                c0[3] + (c1[3] - c0[3]) * frac,
            ];
            return premul_f32_to_u8(interp);
        }
    }
    premul_f32_to_u8(last.1)
}

fn premul_f32_to_u8(c: [f32; 4]) -> PremultipliedColorU8 {
    let a = (c[3].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    let r = ((c[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8).min(a);
    let g = ((c[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8).min(a);
    let b = ((c[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8).min(a);
    PremultipliedColorU8::from_rgba(r, g, b, a).unwrap_or(PremultipliedColorU8::TRANSPARENT)
}

fn sweep_gradient_t(angle_deg: f32, start_angle: f32, span: f32, extend: Extend) -> f32 {
    match extend {
        Extend::Repeat => ((angle_deg - start_angle) / span).rem_euclid(1.0),
        Extend::Reflect => {
            let m = ((angle_deg - start_angle) / span).rem_euclid(2.0);
            if m > 1.0 {
                2.0 - m
            } else {
                m
            }
        }
        _ => {
            if span <= 360.0 {
                let delta = (angle_deg - start_angle).rem_euclid(360.0);
                if delta <= span {
                    delta / span
                } else if delta < 0.5 * (360.0 + span) {
                    1.0
                } else {
                    0.0
                }
            } else {
                ((angle_deg - start_angle) / span).clamp(0.0, 1.0)
            }
        }
    }
}

fn map_extend(extend: Extend) -> SpreadMode {
    match extend {
        Extend::Pad => SpreadMode::Pad,
        Extend::Repeat => SpreadMode::Repeat,
        Extend::Reflect => SpreadMode::Reflect,
        _ => SpreadMode::Pad,
    }
}

fn map_composite_mode(mode: CompositeMode) -> BlendMode {
    match mode {
        CompositeMode::Clear => BlendMode::Clear,
        CompositeMode::Src => BlendMode::Source,
        CompositeMode::Dest => BlendMode::Destination,
        CompositeMode::SrcOver => BlendMode::SourceOver,
        CompositeMode::DestOver => BlendMode::DestinationOver,
        CompositeMode::SrcIn => BlendMode::SourceIn,
        CompositeMode::DestIn => BlendMode::DestinationIn,
        CompositeMode::SrcOut => BlendMode::SourceOut,
        CompositeMode::DestOut => BlendMode::DestinationOut,
        CompositeMode::SrcAtop => BlendMode::SourceAtop,
        CompositeMode::DestAtop => BlendMode::DestinationAtop,
        CompositeMode::Xor => BlendMode::Xor,
        CompositeMode::Plus => BlendMode::Plus,
        CompositeMode::Screen => BlendMode::Screen,
        CompositeMode::Overlay => BlendMode::Overlay,
        CompositeMode::Darken => BlendMode::Darken,
        CompositeMode::Lighten => BlendMode::Lighten,
        CompositeMode::ColorDodge => BlendMode::ColorDodge,
        CompositeMode::ColorBurn => BlendMode::ColorBurn,
        CompositeMode::HardLight => BlendMode::HardLight,
        CompositeMode::SoftLight => BlendMode::SoftLight,
        CompositeMode::Difference => BlendMode::Difference,
        CompositeMode::Exclusion => BlendMode::Exclusion,
        CompositeMode::Multiply => BlendMode::Multiply,
        CompositeMode::HslHue => BlendMode::Hue,
        CompositeMode::HslSaturation => BlendMode::Saturation,
        CompositeMode::HslColor => BlendMode::Color,
        CompositeMode::HslLuminosity => BlendMode::Luminosity,
        _ => BlendMode::SourceOver,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_inputs_cleanly() {
        assert!(!font_has_colr(&[], 0));
        assert!(!font_has_colr(b"not a font", 0));
        assert!(rasterize_colr_glyph(&[], 0, 1, 24.0, [255; 4]).is_none());
        assert!(rasterize_colr_glyph(b"not a font", 0, 1, 0.0, [255; 4]).is_none());
        assert!(rasterize_colr_glyph(b"not a font", 0, 1, f32::NAN, [255; 4]).is_none());
    }

    #[test]
    fn sweep_gradient_pad_handles_wrapped_angles() {
        // start = -45°, end = 45° (span = 90°): 330° is -30°, i.e. 15° past -45°.
        let t_inside = sweep_gradient_t(330.0, -45.0, 90.0, Extend::Pad);
        assert!((t_inside - (15.0 / 90.0)).abs() < 1e-5);

        // 100° is in the outside gap closer to end (45°) than start (315°).
        assert_eq!(sweep_gradient_t(100.0, -45.0, 90.0, Extend::Pad), 1.0);
        // 270° is in the outside gap closer to start (315°) than end (45°).
        assert_eq!(sweep_gradient_t(270.0, -45.0, 90.0, Extend::Pad), 0.0);

        // start = 30°, end = 390° (span = 360°): 15° wraps to 345° past 30°.
        let t_full = sweep_gradient_t(15.0, 30.0, 360.0, Extend::Pad);
        assert!((t_full - (345.0 / 360.0)).abs() < 1e-5);
    }

    #[test]
    fn rasterizes_noto_colrv1_emoji_when_installed() {
        let path = "/usr/share/fonts/google-noto-color-emoji-fonts/Noto-COLRv1.ttf";
        let Ok(font_data) = std::fs::read(path) else {
            return;
        };

        assert!(font_has_colr(&font_data, 0));
        let font = FontRef::from_index(&font_data, 0).expect("valid Noto-COLRv1.ttf");

        for ch in ['😀', '🚀'] {
            let gid = font
                .charmap()
                .map(ch)
                .expect("emoji codepoint should map in Noto-COLRv1.ttf");
            let gid_u16 = u16::try_from(gid.to_u32()).expect("glyph id fits in u16");

            let img = rasterize_colr_glyph(&font_data, 0, gid_u16, 32.0, [255, 255, 255, 255])
                .expect("emoji should rasterize");
            assert_eq!(img.content, SwashContent::Color);
            assert!(img.placement.width > 0);
            assert!(img.placement.height > 0);
            assert_eq!(
                img.data.len(),
                img.placement.width as usize * img.placement.height as usize * 4
            );
            assert!(
                img.data
                    .chunks_exact(4)
                    .any(|px| px[3] > 0 && (px[0] != px[1] || px[1] != px[2])),
                "expected colorful non-grayscale pixels for {ch}"
            );
        }
    }
}
