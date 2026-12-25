use std::collections::HashMap;

use cosmic_text::{
    Attrs, Buffer, CacheKey, Family, FontSystem, Metrics, Shaping, SwashCache, SwashContent,
    SwashImage, Weight,
};

const ATLAS_GUTTER_PX: u32 = 1;
const DEFAULT_ATLAS_WIDTH: u32 = 1024;
const DEFAULT_ATLAS_HEIGHT: u32 = 1024;
const LINE_HEIGHT_FACTOR: f32 = 1.25;
const MAX_SHAPE_CACHE_ENTRIES: usize = 2048;
const FALLBACK_FONT_FAMILIES: &[&str] = &[
    "JetBrainsMono Nerd Font",
    "JetBrains Mono",
    "Adwaita Mono",
    "DejaVu Sans Mono",
    "Adwaita Sans",
    "Cantarell",
];
const SANS_FALLBACK_FONT_FAMILIES: &[&str] =
    &["Adwaita Sans", "Inter", "Cantarell", "Noto Sans", "DejaVu Sans", "Liberation Sans"];

/// Bounding rectangle of atlas pixels modified since the last upload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AtlasDirtyRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Positioned glyph quad ready for GPU textured rendering.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlyphQuad {
    /// Pixel position relative to the text origin (top-left, y-down).
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    /// Normalized UV coordinates in `[0.0, 1.0]` inside the atlas texture.
    pub u0: f32,
    pub v0: f32,
    pub u1: f32,
    pub v1: f32,
    /// `true` for full-color emoji glyphs (premultiplied RGBA); `false` for alpha mask glyphs
    /// stored as premultiplied white `(cov, cov, cov, cov)` so `tex * premul_color` is exact
    /// under `GL_ONE, GL_ONE_MINUS_SRC_ALPHA`.
    pub is_color: bool,
}

/// Shaped text dimensions and glyph quads in physical pixels.
#[derive(Clone, Debug)]
pub struct ShapedText {
    pub width: f32,
    pub height: f32,
    pub quads: Vec<GlyphQuad>,
}

impl ShapedText {
    /// Shift glyph quads so their tight ink bounding box starts at `(0, 0)` and
    /// update `width`/`height` to match the ink extent. Ideal for centering
    /// Nerd Font icon glyphs whose advance width differs from their visual ink box.
    pub fn normalize_to_ink_bounds(&mut self) {
        if self.quads.is_empty() {
            return;
        }
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for q in &self.quads {
            min_x = min_x.min(q.x);
            min_y = min_y.min(q.y);
            max_x = max_x.max(q.x + q.width);
            max_y = max_y.max(q.y + q.height);
        }
        for q in &mut self.quads {
            q.x -= min_x;
            q.y -= min_y;
        }
        self.width = (max_x - min_x).max(0.0);
        self.height = (max_y - min_y).max(0.0);
    }
}

#[derive(Clone, Copy, Debug)]
struct AtlasEntry {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    is_color: bool,
    placement_left: i32,
    placement_top: i32,
}

/// CPU-side shelf-packed RGBA8 glyph atlas with 1 px glyph gutters and dirty-rect tracking.
pub struct GlyphAtlas {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    generation: u64,
    cursor_x: u32,
    cursor_y: u32,
    shelf_height: u32,
    dirty: Option<AtlasDirtyRect>,
    entries: HashMap<CacheKey, AtlasEntry>,
}

impl GlyphAtlas {
    /// Create a zeroed RGBA8 atlas of `width x height` pixels.
    pub fn new(width: u32, height: u32) -> Self {
        let byte_len = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4);
        Self {
            width,
            height,
            pixels: vec![0; byte_len],
            generation: 1,
            cursor_x: 0,
            cursor_y: 0,
            shelf_height: 0,
            dirty: None,
            entries: HashMap::new(),
        }
    }

    /// Return `(width, height)` in pixels.
    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Return the backing premultiplied RGBA8 pixel buffer.
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// Return the atlas generation (starts at `1`, increments on reset).
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Return the bounding dirty rect since the last call and clear it.
    pub fn take_dirty(&mut self) -> Option<AtlasDirtyRect> {
        self.dirty.take()
    }

    fn get(&self, key: &CacheKey) -> Option<AtlasEntry> {
        self.entries.get(key).copied()
    }

    fn reset(&mut self) {
        self.pixels.fill(0);
        self.entries.clear();
        self.cursor_x = 0;
        self.cursor_y = 0;
        self.shelf_height = 0;
        self.dirty = None;
        self.generation = self.generation.saturating_add(1);
    }

    fn fits_at(&self, x: u32, y: u32, width: u32, height: u32) -> bool {
        x.checked_add(width)
            .is_some_and(|end_x| end_x <= self.width)
            && y.checked_add(height)
                .is_some_and(|end_y| end_y <= self.height)
    }

    fn allocate(&mut self, width: u32, height: u32) -> Option<(u32, u32)> {
        if width == 0 || height == 0 || width > self.width || height > self.height {
            return None;
        }

        if !self.fits_at(self.cursor_x, self.cursor_y, width, height) {
            if self.shelf_height > 0 {
                self.cursor_y = self
                    .cursor_y
                    .saturating_add(self.shelf_height)
                    .saturating_add(ATLAS_GUTTER_PX);
                self.cursor_x = 0;
                self.shelf_height = 0;
            }
            if !self.fits_at(self.cursor_x, self.cursor_y, width, height) {
                self.reset();
            }
        }

        let x = self.cursor_x;
        let y = self.cursor_y;
        self.cursor_x = self
            .cursor_x
            .saturating_add(width)
            .saturating_add(ATLAS_GUTTER_PX);
        self.shelf_height = self.shelf_height.max(height);
        Some((x, y))
    }

    fn mark_dirty(&mut self, x: u32, y: u32, width: u32, height: u32) {
        let rect = AtlasDirtyRect { x, y, width, height };
        self.dirty = Some(match self.dirty {
            None => rect,
            Some(prev) => {
                let min_x = prev.x.min(rect.x);
                let min_y = prev.y.min(rect.y);
                let max_x = (prev.x + prev.width).max(rect.x + rect.width);
                let max_y = (prev.y + prev.height).max(rect.y + rect.height);
                AtlasDirtyRect {
                    x: min_x,
                    y: min_y,
                    width: max_x - min_x,
                    height: max_y - min_y,
                }
            }
        });
    }

    fn write_rgba_rows(
        &mut self,
        dst_x: u32,
        dst_y: u32,
        width: u32,
        height: u32,
        mut pixel_at: impl FnMut(usize) -> [u8; 4],
    ) {
        let atlas_w = self.width as usize;
        let w = width as usize;
        let h = height as usize;

        for row in 0..h {
            let row_start = ((dst_y as usize + row) * atlas_w + dst_x as usize) * 4;
            for col in 0..w {
                let rgba = pixel_at(row * w + col);
                let offset = row_start + col * 4;
                self.pixels[offset..offset + 4].copy_from_slice(&rgba);
            }
        }
        self.mark_dirty(dst_x, dst_y, width, height);
    }

    fn insert_raw(
        &mut self,
        key: Option<CacheKey>,
        width: u32,
        height: u32,
        content: SwashContent,
        data: &[u8],
        placement_left: i32,
        placement_top: i32,
    ) -> Option<AtlasEntry> {
        let pixel_count = (width as usize).checked_mul(height as usize)?;
        let expected_len = match content {
            SwashContent::Mask => pixel_count,
            SwashContent::SubpixelMask | SwashContent::Color => pixel_count.checked_mul(4)?,
        };
        if data.len() < expected_len {
            return None;
        }

        let (dst_x, dst_y) = self.allocate(width, height)?;
        let is_color = matches!(content, SwashContent::Color);

        self.write_rgba_rows(dst_x, dst_y, width, height, |idx| match content {
            SwashContent::Mask => {
                let cov = data[idx];
                [cov, cov, cov, cov]
            }
            SwashContent::SubpixelMask => {
                let base = idx * 4;
                let cov = ((u16::from(data[base])
                    + u16::from(data[base + 1])
                    + u16::from(data[base + 2]))
                    / 3) as u8;
                [cov, cov, cov, cov]
            }
            SwashContent::Color => {
                let base = idx * 4;
                premultiply_rgba([data[base], data[base + 1], data[base + 2], data[base + 3]])
            }
        });

        let entry = AtlasEntry {
            x: dst_x,
            y: dst_y,
            width,
            height,
            is_color,
            placement_left,
            placement_top,
        };
        if let Some(cache_key) = key {
            self.entries.insert(cache_key, entry);
        }
        Some(entry)
    }

    fn insert_swash_image(&mut self, key: CacheKey, image: &SwashImage) -> Option<AtlasEntry> {
        self.insert_raw(
            Some(key),
            image.placement.width,
            image.placement.height,
            image.content,
            &image.data,
            image.placement.left,
            image.placement.top,
        )
    }

    fn uvs(&self, entry: &AtlasEntry) -> (f32, f32, f32, f32) {
        let aw = self.width as f32;
        let ah = self.height as f32;
        (
            entry.x as f32 / aw,
            entry.y as f32 / ah,
            (entry.x + entry.width) as f32 / aw,
            (entry.y + entry.height) as f32 / ah,
        )
    }
}

fn premultiply_rgba([r, g, b, a]: [u8; 4]) -> [u8; 4] {
    let a16 = u16::from(a);
    let pr = ((u16::from(r) * a16 + 127) / 255) as u8;
    let pg = ((u16::from(g) * a16 + 127) / 255) as u8;
    let pb = ((u16::from(b) * a16 + 127) / 255) as u8;
    [pr, pg, pb, a]
}

fn is_generic_family(trimmed: &str) -> bool {
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("sans-serif")
        || trimmed.eq_ignore_ascii_case("serif")
        || trimmed.eq_ignore_ascii_case("monospace")
        || trimmed.eq_ignore_ascii_case("cursive")
        || trimmed.eq_ignore_ascii_case("fantasy")
}

fn strip_ascii_whitespace(s: &str) -> String {
    s.chars().filter(|c| !c.is_ascii_whitespace()).collect()
}

fn resolve_family_from_iter<'a>(requested: &str, faces: impl Iterator<Item = &'a str>) -> String {
    let trimmed = requested.trim();
    if is_generic_family(trimmed) {
        return trimmed.to_string();
    }

    let normalized = strip_ascii_whitespace(trimmed);
    let mut space_match: Option<String> = None;
    let mut fallback_matches: [Option<String>; 6] = Default::default();

    for name in faces {
        if name.eq_ignore_ascii_case(trimmed) {
            return name.to_string();
        }
        if space_match.is_none()
            && !normalized.is_empty()
            && strip_ascii_whitespace(name).eq_ignore_ascii_case(&normalized)
        {
            space_match = Some(name.to_string());
        }
        for (idx, candidate) in FALLBACK_FONT_FAMILIES.iter().enumerate() {
            if fallback_matches[idx].is_none() && name.eq_ignore_ascii_case(candidate) {
                fallback_matches[idx] = Some(name.to_string());
            }
        }
    }

    if let Some(matched) = space_match {
        return matched;
    }

    for found in fallback_matches.into_iter().flatten() {
        return found;
    }

    "monospace".to_string()
}

fn select_best_from_candidates<'a>(
    faces: impl Iterator<Item = &'a str>,
    candidates: &[&str],
) -> Option<String> {
    let mut fallback_matches: Vec<Option<String>> = vec![None; candidates.len()];
    for name in faces {
        for (idx, candidate) in candidates.iter().enumerate() {
            if fallback_matches[idx].is_none() && name.eq_ignore_ascii_case(candidate) {
                fallback_matches[idx] = Some(name.to_string());
            }
        }
    }
    fallback_matches.into_iter().flatten().next()
}

fn select_best_fallback_family<'a>(faces: impl Iterator<Item = &'a str>) -> Option<String> {
    select_best_from_candidates(faces, FALLBACK_FONT_FAMILIES)
}

fn select_best_sans_fallback_family<'a>(faces: impl Iterator<Item = &'a str>) -> Option<String> {
    select_best_from_candidates(faces, SANS_FALLBACK_FONT_FAMILIES)
}

fn family_from_name(name: &str) -> Family<'_> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("sans-serif") {
        Family::SansSerif
    } else if trimmed.eq_ignore_ascii_case("serif") {
        Family::Serif
    } else if trimmed.eq_ignore_ascii_case("monospace") {
        Family::Monospace
    } else if trimmed.eq_ignore_ascii_case("cursive") {
        Family::Cursive
    } else if trimmed.eq_ignore_ascii_case("fantasy") {
        Family::Fantasy
    } else {
        Family::Name(trimmed)
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ShapeCacheKey {
    text: String,
    family: String,
    font_size_bits: u32,
    bold: bool,
    max_width_bits: Option<u32>,
}

/// Fontconfig-backed text shaper and glyph rasterizer backed by `cosmic-text 0.19.0`.
pub struct TextEngine {
    font_system: FontSystem,
    swash_cache: SwashCache,
    atlas: GlyphAtlas,
    resolved_families: HashMap<String, String>,
    shape_cache: HashMap<ShapeCacheKey, ShapedText>,
    shape_cache_generation: u64,
}

impl TextEngine {
    /// Initialize font discovery, swash rasterizer, and a 1024x1024 RGBA8 glyph atlas.
    pub fn new() -> Self {
        let mut font_system = FontSystem::new();
        let best = select_best_fallback_family(
            font_system
                .db()
                .faces()
                .flat_map(|face| face.families.iter().map(|(name, _)| name.as_str())),
        );
        let best_sans = select_best_sans_fallback_family(
            font_system
                .db()
                .faces()
                .flat_map(|face| face.families.iter().map(|(name, _)| name.as_str())),
        )
        .or_else(|| best.clone());
        if let Some(best) = best {
            font_system.db_mut().set_monospace_family(&best);
        }
        if let Some(best_sans) = best_sans {
            font_system.db_mut().set_sans_serif_family(&best_sans);
        }
        Self {
            font_system,
            swash_cache: SwashCache::new(),
            atlas: GlyphAtlas::new(DEFAULT_ATLAS_WIDTH, DEFAULT_ATLAS_HEIGHT),
            resolved_families: HashMap::new(),
            shape_cache: HashMap::new(),
            shape_cache_generation: 0,
        }
    }

    fn resolve_family(&mut self, font_family: &str) -> String {
        let trimmed = font_family.trim();
        if is_generic_family(trimmed) {
            return trimmed.to_string();
        }
        if let Some(cached) = self.resolved_families.get(trimmed) {
            return cached.clone();
        }
        let resolved = resolve_family_from_iter(
            trimmed,
            self.font_system
                .db()
                .faces()
                .flat_map(|face| face.families.iter().map(|(name, _)| name.as_str())),
        );
        self.resolved_families
            .insert(trimmed.to_string(), resolved.clone());
        resolved
    }

    /// Shape and rasterize `text` at `font_size_px` into cached atlas quads.
    pub fn shape_line(
        &mut self,
        text: &str,
        font_family: &str,
        font_size_px: f32,
        bold: bool,
        max_width: Option<f32>,
    ) -> ShapedText {
        if font_size_px <= 0.0 || !font_size_px.is_finite() {
            return ShapedText { width: 0.0, height: 0.0, quads: Vec::new() };
        }

        let resolved_family = self.resolve_family(font_family);
        if self.shape_cache_generation != self.atlas.generation() {
            self.shape_cache.clear();
            self.shape_cache_generation = self.atlas.generation();
        }
        let key = ShapeCacheKey {
            text: text.to_string(),
            family: resolved_family.clone(),
            font_size_bits: font_size_px.to_bits(),
            bold,
            max_width_bits: max_width.map(f32::to_bits),
        };
        if let Some(cached) = self.shape_cache.get(&key) {
            return cached.clone();
        }

        let metrics = Metrics::new(font_size_px, font_size_px * LINE_HEIGHT_FACTOR);
        let mut buffer = Buffer::new(&mut self.font_system, metrics);
        buffer.set_size(max_width, None);

        let mut attrs = Attrs::new().family(family_from_name(&resolved_family));
        if bold {
            attrs = attrs.weight(Weight::BOLD);
        }
        buffer.set_text(text, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.font_system, false);

        // Retry once if the atlas resets mid-line so no returned quad references stale UVs.
        let mut retried = false;
        let (width, height, quads) = loop {
            let pass_gen = self.atlas.generation();
            let mut quads = Vec::new();
            let mut max_line_width = 0.0_f32;
            let mut total_height = 0.0_f32;
            let mut reset_occurred = false;

            for run in buffer.layout_runs() {
                max_line_width = max_line_width.max(run.line_w);
                total_height += run.line_height;
                let line_y = run.line_y.round() as i32;

                for glyph in run.glyphs {
                    let physical = glyph.physical((0.0, 0.0), 1.0);
                    let entry = if let Some(cached) = self.atlas.get(&physical.cache_key) {
                        Some(cached)
                    } else if let Some(image) = self
                        .swash_cache
                        .get_image(&mut self.font_system, physical.cache_key)
                    {
                        if image.placement.width == 0 || image.placement.height == 0 {
                            None
                        } else {
                            let inserted = self.atlas.insert_swash_image(physical.cache_key, image);
                            if self.atlas.generation() != pass_gen {
                                reset_occurred = true;
                            }
                            inserted
                        }
                    } else {
                        None
                    };

                    if reset_occurred && !retried {
                        break;
                    }

                    if let Some(entry) = entry {
                        let (u0, v0, u1, v1) = self.atlas.uvs(&entry);
                        quads.push(GlyphQuad {
                            x: (physical.x + entry.placement_left) as f32,
                            y: (line_y + physical.y - entry.placement_top) as f32,
                            width: entry.width as f32,
                            height: entry.height as f32,
                            u0,
                            v0,
                            u1,
                            v1,
                            is_color: entry.is_color,
                        });
                    }
                }

                if reset_occurred && !retried {
                    break;
                }
            }

            if reset_occurred && !retried {
                retried = true;
                continue;
            }

            break (max_line_width, total_height, quads);
        };

        let shaped = ShapedText { width, height, quads };
        if self.shape_cache_generation != self.atlas.generation() {
            self.shape_cache.clear();
            self.shape_cache_generation = self.atlas.generation();
        }
        if self.shape_cache.len() >= MAX_SHAPE_CACHE_ENTRIES {
            self.shape_cache.clear();
        }
        self.shape_cache.insert(key, shaped.clone());
        shaped
    }

    /// Borrow the underlying glyph atlas.
    pub fn atlas(&self) -> &GlyphAtlas {
        &self.atlas
    }

    /// Mutably borrow the underlying glyph atlas (for draining dirty rects on upload).
    pub fn atlas_mut(&mut self) -> &mut GlyphAtlas {
        &mut self.atlas
    }
}

impl Default for TextEngine {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel_at(atlas: &GlyphAtlas, x: u32, y: u32) -> [u8; 4] {
        let (w, _) = atlas.dimensions();
        let idx = ((y * w + x) * 4) as usize;
        let px = &atlas.pixels()[idx..idx + 4];
        [px[0], px[1], px[2], px[3]]
    }

    #[test]
    fn glyph_atlas_packs_multiple_shelves_tracks_dirty_rect_and_stores_premultiplied_white() {
        let mut atlas = GlyphAtlas::new(32, 32);
        assert_eq!(atlas.dimensions(), (32, 32));
        assert_eq!(atlas.generation(), 1);
        assert_eq!(atlas.take_dirty(), None);
        assert_eq!(atlas.pixels().len(), 32 * 32 * 4);

        let mask1 = vec![0x80_u8; 12 * 8];
        let e1 = atlas
            .insert_raw(None, 12, 8, SwashContent::Mask, &mask1, 0, 0)
            .expect("first glyph fits");
        assert_eq!((e1.x, e1.y), (0, 0));
        assert!(!e1.is_color);

        let mask2 = vec![0x40_u8; 12 * 8];
        let e2 = atlas
            .insert_raw(None, 12, 8, SwashContent::Mask, &mask2, 0, 0)
            .expect("second glyph fits on shelf 1 with 1 px gutter");
        assert_eq!((e2.x, e2.y), (13, 0));

        // 13 + 12 + 1 = 26 -> 12 px wide glyph cannot fit on shelf 1, wraps to y = 8 + 1 = 9.
        let mask3 = vec![0xFF_u8; 12 * 6];
        let e3 = atlas
            .insert_raw(None, 12, 6, SwashContent::Mask, &mask3, 0, 0)
            .expect("third glyph wraps to shelf 2");
        assert_eq!((e3.x, e3.y), (0, 9));

        // Verify premultiplied white storage and untouched 1 px gutters.
        assert_eq!(pixel_at(&atlas, 0, 0), [0x80, 0x80, 0x80, 0x80]);
        assert_eq!(pixel_at(&atlas, 12, 0), [0, 0, 0, 0]);
        assert_eq!(pixel_at(&atlas, 13, 0), [0x40, 0x40, 0x40, 0x40]);
        assert_eq!(pixel_at(&atlas, 0, 8), [0, 0, 0, 0]);
        assert_eq!(pixel_at(&atlas, 0, 9), [0xFF, 0xFF, 0xFF, 0xFF]);

        assert_eq!(atlas.take_dirty(), Some(AtlasDirtyRect { x: 0, y: 0, width: 25, height: 15 }));
        assert_eq!(atlas.take_dirty(), None);

        // Next glyph on shelf 2 tracks only its own dirty rect.
        let subpixel = [100_u8, 150, 200, 255].repeat(4 * 5);
        let e4 = atlas
            .insert_raw(None, 4, 5, SwashContent::SubpixelMask, &subpixel, 0, 0)
            .expect("fourth glyph fits on shelf 2");
        assert_eq!((e4.x, e4.y), (13, 9));
        assert!(!e4.is_color);
        assert_eq!(pixel_at(&atlas, 13, 9), [150, 150, 150, 150]);
        assert_eq!(atlas.take_dirty(), Some(AtlasDirtyRect { x: 13, y: 9, width: 4, height: 5 }));
    }

    #[test]
    fn glyph_atlas_resets_and_bumps_generation_when_full() {
        let mut atlas = GlyphAtlas::new(16, 16);
        assert_eq!(atlas.generation(), 1);

        let full_row = vec![200_u8; 16 * 8];
        let e1 = atlas
            .insert_raw(None, 16, 8, SwashContent::Mask, &full_row, 0, 0)
            .expect("first glyph fits");
        assert_eq!((e1.x, e1.y), (0, 0));
        assert_eq!(atlas.generation(), 1);

        // Oversized glyphs are skipped without resetting the atlas.
        let too_wide = vec![255_u8; 17 * 4];
        assert!(atlas
            .insert_raw(None, 17, 4, SwashContent::Mask, &too_wide, 0, 0)
            .is_none());
        assert_eq!(atlas.generation(), 1);

        // Next shelf starts at y = 9; an 8x9 glyph exceeds height 16 and forces an atlas reset.
        let color_glyph = [200_u8, 100, 50, 128].repeat(8 * 9);
        let e2 = atlas
            .insert_raw(None, 8, 9, SwashContent::Color, &color_glyph, 0, 0)
            .expect("reset makes room for glyph");
        assert_eq!(atlas.generation(), 2);
        assert_eq!((e2.x, e2.y), (0, 0));
        assert!(e2.is_color);

        // Premultiplied color check + old pixels outside new glyph cleared.
        assert_eq!(pixel_at(&atlas, 0, 0), [100, 50, 25, 128]);
        assert_eq!(pixel_at(&atlas, 15, 0), [0, 0, 0, 0]);
        assert_eq!(atlas.take_dirty(), Some(AtlasDirtyRect { x: 0, y: 0, width: 8, height: 9 }));
    }

    #[test]
    fn text_engine_shapes_ascii_and_returns_nonzero_bounds_and_quads() {
        let mut engine = TextEngine::new();
        let shaped = engine.shape_line("Hello, tema!", "", 16.0, false, None);

        assert!(shaped.width > 0.0, "expected positive width, got {}", shaped.width);
        assert!(shaped.height > 0.0, "expected positive height, got {}", shaped.height);
        assert!(!shaped.quads.is_empty(), "expected non-empty glyph quads");

        for quad in &shaped.quads {
            assert!(quad.width > 0.0);
            assert!(quad.height > 0.0);
            assert!((0.0..=1.0).contains(&quad.u0));
            assert!((0.0..=1.0).contains(&quad.v0));
            assert!((0.0..=1.0).contains(&quad.u1));
            assert!((0.0..=1.0).contains(&quad.v1));
            assert!(quad.u0 < quad.u1);
            assert!(quad.v0 < quad.v1);
        }

        assert!(engine.atlas_mut().take_dirty().is_some());
    }

    #[test]
    fn text_engine_normalizes_spaced_font_family_names() {
        let faces = ["JetBrainsMono Nerd Font", "Adwaita Mono", "Cantarell"];
        assert_eq!(
            resolve_family_from_iter("JetBrains Mono Nerd Font", faces.iter().copied()),
            "JetBrainsMono Nerd Font"
        );
        assert_eq!(
            resolve_family_from_iter("jetbrainsmono nerd font", faces.iter().copied()),
            "JetBrainsMono Nerd Font"
        );
        assert_eq!(resolve_family_from_iter("sans-serif", faces.iter().copied()), "sans-serif");
        assert_eq!(
            resolve_family_from_iter("Unknown Font", faces.iter().copied()),
            "JetBrainsMono Nerd Font"
        );
        assert_eq!(
            resolve_family_from_iter("Unknown Font", ["Adwaita Mono"].into_iter()),
            "Adwaita Mono"
        );
        assert_eq!(resolve_family_from_iter("Unknown Font", std::iter::empty()), "monospace");

        let mut engine = TextEngine::new();
        assert_eq!(engine.resolve_family("monospace"), "monospace");
        assert!(engine.resolved_families.is_empty());

        let spaced_family = engine
            .font_system
            .db()
            .faces()
            .flat_map(|face| face.families.iter().map(|(name, _)| name.clone()))
            .find(|name| name.contains(' '));
        if let Some(expected) = spaced_family {
            let collapsed = strip_ascii_whitespace(&expected);
            let resolved = engine.resolve_family(&collapsed);
            assert_eq!(strip_ascii_whitespace(&resolved), collapsed);
            assert_eq!(engine.resolved_families.get(&collapsed), Some(&resolved));
        }

        let shaped = engine.shape_line("Hello", "NonExistentTemaFont", 14.0, false, None);
        assert!(shaped.width > 0.0);
        assert!(engine.resolved_families.contains_key("NonExistentTemaFont"));
    }

    #[test]
    fn select_best_sans_fallback_prefers_proportional_fonts() {
        assert_eq!(
            select_best_sans_fallback_family(
                ["JetBrainsMono Nerd Font", "Inter", "Adwaita Sans"].into_iter(),
            ),
            Some("Adwaita Sans".to_string())
        );
        assert_eq!(
            select_best_sans_fallback_family(["JetBrainsMono Nerd Font", "Inter"].into_iter()),
            Some("Inter".to_string())
        );
        assert_eq!(select_best_sans_fallback_family(["JetBrainsMono Nerd Font"].into_iter()), None);
    }

    #[test]
    fn shape_line_cache_returns_identical_quads_and_invalidates_on_atlas_reset() {
        let mut engine = TextEngine::new();
        let first = engine.shape_line("Cached line", "sans-serif", 16.0, false, None);
        assert!(first.width > 0.0);
        assert!(first.height > 0.0);
        assert!(!first.quads.is_empty());
        assert_eq!(engine.shape_cache.len(), 1);
        assert_eq!(engine.shape_cache_generation, 1);
        assert!(engine.atlas_mut().take_dirty().is_some());

        // Second call with identical parameters hits the cache without touching the atlas.
        let second = engine.shape_line("Cached line", "sans-serif", 16.0, false, None);
        assert_eq!(second.width, first.width);
        assert_eq!(second.height, first.height);
        assert_eq!(second.quads, first.quads);
        assert_eq!(engine.atlas_mut().take_dirty(), None);
        assert_eq!(engine.shape_cache.len(), 1);

        // Populate a second entry so we can verify stale entries are cleared on atlas reset.
        let _other = engine.shape_line("Other line", "sans-serif", 16.0, true, Some(200.0));
        assert_eq!(engine.shape_cache.len(), 2);
        let _ = engine.atlas_mut().take_dirty();

        // Resetting the atlas bumps its generation and invalidates cached entries.
        engine.atlas_mut().reset();
        assert_eq!(engine.atlas().generation(), 2);

        let reshapen = engine.shape_line("Cached line", "sans-serif", 16.0, false, None);
        assert_eq!(engine.shape_cache_generation, 2);
        assert_eq!(engine.shape_cache.len(), 1);
        assert_eq!(reshapen.width, first.width);
        assert_eq!(reshapen.height, first.height);
        assert_eq!(reshapen.quads, first.quads);
        assert!(engine.atlas_mut().take_dirty().is_some());
    }
}
