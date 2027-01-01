use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use cosmic_text::{
    Attrs, Buffer, CacheKey, CacheKeyFlags, Family, FontSystem, Metrics, Shaping, SwashCache,
    SwashContent, SwashImage, Weight,
};

pub fn srgb_to_linear(c: f32) -> f32 {
    let c = c.clamp(0.0, 1.0);
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

pub fn linear_to_srgb(y: f32) -> f32 {
    let y = y.clamp(0.0, 1.0);
    if y <= 0.0031308 {
        y * 12.92
    } else {
        1.055 * y.powf(1.0 / 2.4) - 0.055
    }
}

/// Rec. 709 relative luminance encoded back to sRGB [0, 1] (matching Clearstem `ref_luma`).
pub fn foreground_srgb_luma(color: crate::config::Rgba) -> f32 {
    let r = srgb_to_linear(f32::from(color.r) / 255.0);
    let g = srgb_to_linear(f32::from(color.g) / 255.0);
    let b = srgb_to_linear(f32::from(color.b) / 255.0);
    linear_to_srgb(0.2126 * r + 0.7152 * g + 0.0722 * b)
}

/// Pure CPU reference matching `TEXT_FRAG_SHADER` coverage shaping for unit tests.
pub fn shape_glyph_coverage(
    alpha: f32,
    fg_luma: f32,
    mode: crate::config::TextRenderingMode,
) -> f32 {
    let alpha = alpha.clamp(0.0, 1.0);
    let fg_luma = fg_luma.clamp(0.0, 1.0);
    if alpha <= 0.0 {
        return 0.0;
    }
    if alpha >= 1.0 {
        return 1.0;
    }
    match mode {
        crate::config::TextRenderingMode::Stock => alpha,
        crate::config::TextRenderingMode::Oled => {
            let gamma = 1.45 * (1.0 - fg_luma) + 0.90 * fg_luma;
            alpha.powf(1.0 / gamma).clamp(0.0, 1.0)
        }
        crate::config::TextRenderingMode::CoreText => {
            let src = fg_luma;
            let dst = 1.0 - src;
            let lin_src = src.powf(1.8);
            let lin_dst = dst.powf(1.8);
            let srca = alpha + (1.0 - alpha) * (0.25 * lin_dst) * alpha;
            if (src - dst).abs() < 1.0 / 256.0 {
                return srca.clamp(0.0, 1.0);
            }
            let lin_out = lin_src * srca + (1.0 - srca) * lin_dst;
            let out = lin_out.powf(1.0 / 1.8);
            ((out - dst) / (src - dst)).clamp(0.0, 1.0)
        }
        crate::config::TextRenderingMode::Accurate => {
            let src = fg_luma;
            let dst = 1.0 - src;
            let lin_src = srgb_to_linear(src);
            let lin_dst = srgb_to_linear(dst);
            if (src - dst).abs() < 1.0 / 256.0 {
                return alpha;
            }
            let lin_out = lin_src * alpha + (1.0 - alpha) * lin_dst;
            let out = linear_to_srgb(lin_out);
            ((out - dst) / (src - dst)).clamp(0.0, 1.0)
        }
    }
}

/// Clearstem Adobe/FreeType piecewise-linear stem-darkening curve (`500,325, 1000,250, 1667,200, 2333,0`).
/// Returns the scalar `swash::scale::Render::embolden` strength `(sx + sy) * 0.5` in pixels
/// (`sy = sx * 2/3`), tapering cleanly to `0.0` at large/Retina pixel sizes (`scaled_stem >= 2333`).
pub fn clearstem_swash_embolden_strength(ppem: f32, weight_class: f32) -> f32 {
    if !ppem.is_finite() || ppem < 4.0 {
        return 0.0;
    }
    let w = if weight_class.is_finite() { weight_class.clamp(100.0, 900.0) } else { 400.0 };
    let stem_per_1000 = if w <= 400.0 {
        48.0 + (w - 100.0) * 27.0 / 300.0
    } else if w <= 700.0 {
        75.0 + (w - 400.0) * 26.0 / 300.0
    } else {
        101.0 + (w - 700.0) * 17.0 / 200.0
    };
    let scaled_stem = stem_per_1000 * ppem;
    let y_mpx = if scaled_stem < 500.0 {
        325.0
    } else if scaled_stem < 1000.0 {
        325.0 + (250.0 - 325.0) * (scaled_stem - 500.0) / 500.0
    } else if scaled_stem < 1667.0 {
        250.0 + (200.0 - 250.0) * (scaled_stem - 1000.0) / 667.0
    } else if scaled_stem < 2333.0 {
        200.0 + (0.0 - 200.0) * (scaled_stem - 1667.0) / 666.0
    } else {
        0.0
    };
    if y_mpx <= 0.0 {
        return 0.0;
    }
    let sx = (y_mpx / 1000.0).min(1.0);
    let sy = sx * (2.0 / 3.0);
    let strength = 0.5 * (sx + sy);
    if strength <= 1e-4 {
        0.0
    } else {
        strength
    }
}

pub const INITIAL_ATLAS_SIZE: u32 = 512;
pub const COMPACT_ATLAS_SIZE: u32 = 256;
pub const MAX_ATLAS_SIZE: u32 = 1024;
const ATLAS_GUTTER_PX: u32 = 1;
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
    max_width: u32,
    max_height: u32,
    pixels: Vec<u8>,
    generation: u64,
    cursor_x: u32,
    cursor_y: u32,
    shelf_height: u32,
    dirty: Option<AtlasDirtyRect>,
    entries: HashMap<CacheKey, AtlasEntry>,
}

impl GlyphAtlas {
    /// Create a fixed-size zeroed RGBA8 atlas of `width x height` pixels.
    pub fn new(width: u32, height: u32) -> Self {
        Self::new_growable(width, height, width, height)
    }

    /// Create a zeroed RGBA8 atlas starting at `initial_width x initial_height` pixels
    /// that can double up to `max_width x max_height` on overflow.
    pub fn new_growable(
        initial_width: u32,
        initial_height: u32,
        max_width: u32,
        max_height: u32,
    ) -> Self {
        let initial_width = initial_width.max(1);
        let initial_height = initial_height.max(1);
        let max_width = max_width.max(initial_width);
        let max_height = max_height.max(initial_height);
        let byte_len = (initial_width as usize)
            .saturating_mul(initial_height as usize)
            .saturating_mul(4);
        Self {
            width: initial_width,
            height: initial_height,
            max_width,
            max_height,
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

    #[cfg(test)]
    pub(crate) fn reset_for_test(&mut self) {
        self.reset();
    }

    fn try_grow(&mut self, min_width: u32, min_height: u32) -> bool {
        if self.width >= self.max_width && self.height >= self.max_height {
            return false;
        }
        let mut new_w = self.width.max(1);
        let mut new_h = self.height.max(1);
        // Always perform at least one doubling step when growing on shelf overflow,
        // and continue doubling until both axes fit the incoming glyph (up to max).
        loop {
            let next_w = new_w.saturating_mul(2).min(self.max_width);
            let next_h = new_h.saturating_mul(2).min(self.max_height);
            if next_w == new_w && next_h == new_h {
                break;
            }
            new_w = next_w;
            new_h = next_h;
            if new_w >= min_width && new_h >= min_height {
                break;
            }
        }
        if (new_w, new_h) == (self.width, self.height) || new_w < min_width || new_h < min_height {
            return false;
        }
        let byte_len = (new_w as usize)
            .saturating_mul(new_h as usize)
            .saturating_mul(4);
        self.width = new_w;
        self.height = new_h;
        self.pixels = vec![0; byte_len];
        self.entries.clear();
        self.cursor_x = 0;
        self.cursor_y = 0;
        self.shelf_height = 0;
        self.dirty = None;
        self.generation = self.generation.saturating_add(1);
        true
    }

    fn fits_at(&self, x: u32, y: u32, width: u32, height: u32) -> bool {
        x.checked_add(width)
            .is_some_and(|end_x| end_x <= self.width)
            && y.checked_add(height)
                .is_some_and(|end_y| end_y <= self.height)
    }

    fn allocate(&mut self, width: u32, height: u32) -> Option<(u32, u32)> {
        if width == 0 || height == 0 || width > self.max_width || height > self.max_height {
            return None;
        }

        if width > self.width || height > self.height {
            if !self.try_grow(width, height) {
                return None;
            }
        } else if !self.fits_at(self.cursor_x, self.cursor_y, width, height) {
            if self.shelf_height > 0 {
                self.cursor_y = self
                    .cursor_y
                    .saturating_add(self.shelf_height)
                    .saturating_add(ATLAS_GUTTER_PX);
                self.cursor_x = 0;
                self.shelf_height = 0;
            }
            if !self.fits_at(self.cursor_x, self.cursor_y, width, height) {
                if !self.try_grow(width, height) {
                    self.reset();
                }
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

fn normalize_posix_locale(raw: &str) -> Option<String> {
    let base = raw.trim().split(['.', '@']).next().unwrap_or("");
    if base.is_empty() || base == "C" || base == "POSIX" {
        return None;
    }
    Some(base.replace('_', "-"))
}

fn detect_locale() -> String {
    for var in ["LC_ALL", "LC_CTYPE", "LANG"] {
        if let Ok(raw) = std::env::var(var) {
            if let Some(locale) = normalize_posix_locale(&raw) {
                return locale;
            }
        }
    }
    "en-US".to_string()
}

fn initial_fontconfig_patterns(primary_font: &str) -> Vec<String> {
    let mut out = Vec::with_capacity(9);
    let mut push_unique = |p: String| {
        if !out.contains(&p) {
            out.push(p);
        }
    };
    let primary = primary_font.trim();
    if !primary.is_empty() {
        let escaped = super::fontconfig::escape_family_name(primary);
        push_unique(escaped.clone());
        push_unique(format!("{escaped}:bold"));
    }
    for pat in [
        "sans-serif",
        "sans-serif:bold",
        "monospace",
        "monospace:bold",
        "JetBrainsMono Nerd Font",
        "JetBrainsMono Nerd Font:bold",
        "Noto Color Emoji",
    ] {
        push_unique(pat.to_string());
    }
    out
}

fn is_emoji_face(face: &cosmic_text::fontdb::FaceInfo) -> bool {
    face.post_script_name.to_ascii_lowercase().contains("emoji")
        || face
            .families
            .iter()
            .any(|(n, _)| n.to_ascii_lowercase().contains("emoji"))
}

fn configure_default_families(db: &mut cosmic_text::fontdb::Database) {
    let best = select_best_fallback_family(
        db.faces()
            .flat_map(|face| face.families.iter().map(|(name, _)| name.as_str())),
    )
    .or_else(|| {
        db.faces()
            .filter(|face| face.monospaced)
            .flat_map(|face| face.families.iter().map(|(name, _)| name.clone()))
            .next()
    })
    .or_else(|| {
        db.faces()
            .flat_map(|face| face.families.iter().map(|(name, _)| name.clone()))
            .next()
    });

    let best_sans = select_best_sans_fallback_family(
        db.faces()
            .flat_map(|face| face.families.iter().map(|(name, _)| name.as_str())),
    )
    .or_else(|| {
        db.faces()
            .filter(|face| !face.monospaced && !is_emoji_face(face))
            .flat_map(|face| face.families.iter().map(|(name, _)| name.clone()))
            .next()
    })
    .or_else(|| {
        db.faces()
            .filter(|face| !face.monospaced)
            .flat_map(|face| face.families.iter().map(|(name, _)| name.clone()))
            .next()
    })
    .or_else(|| best.clone());

    if let Some(best) = best {
        db.set_monospace_family(&best);
    }
    if let Some(best_sans) = best_sans {
        db.set_sans_serif_family(&best_sans);
    }
}

fn db_has_family(db: &cosmic_text::fontdb::Database, requested: &str) -> bool {
    let trimmed = requested.trim();
    if trimmed.is_empty() {
        return false;
    }
    let normalized = strip_ascii_whitespace(trimmed);
    db.faces()
        .flat_map(|face| face.families.iter().map(|(name, _)| name.as_str()))
        .any(|name| {
            name.eq_ignore_ascii_case(trimmed)
                || (!normalized.is_empty()
                    && strip_ascii_whitespace(name).eq_ignore_ascii_case(&normalized))
        })
}

fn rebuild_font_system_with_db(
    font_system: &mut FontSystem,
    mutate: impl FnOnce(&mut cosmic_text::fontdb::Database),
) {
    let placeholder =
        FontSystem::new_with_locale_and_db(String::new(), cosmic_text::fontdb::Database::new());
    let prev = std::mem::replace(font_system, placeholder);
    let (locale, mut db) = prev.into_locale_and_db();
    mutate(&mut db);
    configure_default_families(&mut db);
    *font_system = FontSystem::new_with_locale_and_db(locale, db);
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
    scale_context: swash::scale::ScaleContext,
    text_rendering: crate::config::TextRenderingMode,
    atlas: GlyphAtlas,
    resolved_families: HashMap<String, String>,
    colr_font_ids: HashMap<cosmic_text::fontdb::ID, bool>,
    shape_cache: HashMap<ShapeCacheKey, ShapedText>,
    shape_cache_generation: u64,
    full_system_fonts_loaded: bool,
    loaded_font_paths: HashSet<PathBuf>,
    configured_primary_font: String,
}

impl TextEngine {
    /// Initialize selective font discovery, swash rasterizer, and a growable RGBA8 glyph atlas.
    pub fn with_config(primary_font: &str, initial_atlas_size: u32) -> Self {
        let mut db = cosmic_text::fontdb::Database::new();
        let mut loaded_font_paths = HashSet::new();
        let mut full_system_fonts_loaded = false;
        let patterns = initial_fontconfig_patterns(primary_font);

        match crate::render::fontconfig::resolve_font_files(&patterns) {
            Some(paths) => {
                for path in paths {
                    if loaded_font_paths.contains(&path) {
                        continue;
                    }
                    if let Err(err) = db.load_font_file(&path) {
                        log::debug!("failed to load font file {}: {err}", path.display());
                    } else {
                        loaded_font_paths.insert(path);
                    }
                }
                if db.is_empty() {
                    db.load_system_fonts();
                    full_system_fonts_loaded = true;
                }
            }
            None => {
                db.load_system_fonts();
                full_system_fonts_loaded = true;
            }
        }

        configure_default_families(&mut db);
        let font_system = FontSystem::new_with_locale_and_db(detect_locale(), db);
        Self {
            font_system,
            swash_cache: SwashCache::new(),
            scale_context: swash::scale::ScaleContext::new(),
            text_rendering: crate::config::TextRenderingMode::default(),
            atlas: GlyphAtlas::new_growable(
                initial_atlas_size,
                initial_atlas_size,
                MAX_ATLAS_SIZE,
                MAX_ATLAS_SIZE,
            ),
            resolved_families: HashMap::new(),
            colr_font_ids: HashMap::new(),
            shape_cache: HashMap::new(),
            shape_cache_generation: 0,
            full_system_fonts_loaded,
            loaded_font_paths,
            configured_primary_font: primary_font.trim().to_string(),
        }
    }

    /// Initialize font discovery, swash rasterizer, and a 512x512 RGBA8 glyph atlas growable to 1024x1024.
    pub fn new() -> Self {
        Self::with_config(crate::config::ThemeConfig::default().font.as_str(), INITIAL_ATLAS_SIZE)
    }

    fn ensure_full_system_fonts(&mut self) {
        if self.full_system_fonts_loaded {
            return;
        }
        rebuild_font_system_with_db(&mut self.font_system, |db| {
            db.load_system_fonts();
        });
        self.full_system_fonts_loaded = true;
        self.resolved_families.clear();
        self.colr_font_ids.clear();
        self.shape_cache.clear();
        self.swash_cache.image_cache.clear();
    }

    /// Ensure `font_family` is loaded into the font database on live config reload.
    pub fn ensure_font_family(&mut self, font_family: &str) {
        let trimmed = font_family.trim();
        if trimmed.is_empty()
            || is_generic_family(trimmed)
            || self.full_system_fonts_loaded
            || trimmed.eq_ignore_ascii_case(&self.configured_primary_font)
            || db_has_family(self.font_system.db(), trimmed)
        {
            return;
        }

        self.configured_primary_font = trimmed.to_string();

        let escaped = super::fontconfig::escape_family_name(trimmed);
        let patterns = [escaped.clone(), format!("{escaped}:bold")];
        let new_paths: Vec<PathBuf> = crate::render::fontconfig::resolve_font_files(&patterns)
            .unwrap_or_default()
            .into_iter()
            .filter(|path| !self.loaded_font_paths.contains(path))
            .collect();

        if !new_paths.is_empty() {
            let loaded_paths = &mut self.loaded_font_paths;
            rebuild_font_system_with_db(&mut self.font_system, |db| {
                for path in new_paths {
                    if let Err(err) = db.load_font_file(&path) {
                        log::debug!("failed to load font file {}: {err}", path.display());
                    } else {
                        loaded_paths.insert(path);
                    }
                }
            });
        }

        if db_has_family(self.font_system.db(), trimmed) {
            self.resolved_families.clear();
            self.colr_font_ids.clear();
            self.shape_cache.clear();
            self.swash_cache.image_cache.clear();
        } else {
            self.ensure_full_system_fonts();
        }
    }

    pub fn set_text_rendering(&mut self, mode: crate::config::TextRenderingMode) {
        let darkening_changed =
            self.text_rendering.uses_stem_darkening() != mode.uses_stem_darkening();
        self.text_rendering = mode;
        if darkening_changed {
            self.atlas.reset();
            self.shape_cache.clear();
            self.shape_cache_generation = self.atlas.generation();
        }
    }

    pub fn text_rendering(&self) -> crate::config::TextRenderingMode {
        self.text_rendering
    }

    fn rasterize_glyph(&mut self, cache_key: CacheKey) -> Option<SwashImage> {
        let cached_has_colr = self.colr_font_ids.get(&cache_key.font_id).copied();
        if cached_has_colr != Some(false) {
            if let Some(font) = self
                .font_system
                .get_font(cache_key.font_id, cache_key.font_weight)
            {
                let face_index = self
                    .font_system
                    .db()
                    .face(cache_key.font_id)
                    .map(|f| f.index)
                    .unwrap_or(0);
                let has_colr = match cached_has_colr {
                    Some(v) => v,
                    None => {
                        let v = super::colrv1::font_has_colr(font.data(), face_index);
                        self.colr_font_ids.insert(cache_key.font_id, v);
                        v
                    }
                };
                if has_colr {
                    if let Some(img) = super::colrv1::rasterize_colr_glyph(
                        font.data(),
                        face_index,
                        cache_key.glyph_id,
                        f32::from_bits(cache_key.font_size_bits),
                        [255, 255, 255, 255],
                    ) {
                        return Some(img);
                    }
                }
            }
        }

        if !self.text_rendering.uses_stem_darkening() {
            return self
                .swash_cache
                .get_image_uncached(&mut self.font_system, cache_key);
        }

        let font_size = f32::from_bits(cache_key.font_size_bits);
        let strength =
            clearstem_swash_embolden_strength(font_size, f32::from(cache_key.font_weight.0));
        let font = self
            .font_system
            .get_font(cache_key.font_id, cache_key.font_weight)?;
        let font_ref = font.as_swash();

        let mut scaler = self
            .scale_context
            .builder(font_ref)
            .size(font_size)
            .hint(false);
        if let Some(var) = font_ref
            .variations()
            .find_by_tag(swash::Tag::from_be_bytes(*b"wght"))
        {
            scaler = scaler.normalized_coords(font_ref.variations().normalized_coords([(
                swash::Tag::from_be_bytes(*b"wght"),
                f32::from(cache_key.font_weight.0).clamp(var.min_value(), var.max_value()),
            )]));
        }
        let mut scaler = scaler.build();

        let offset = if cache_key.flags.contains(CacheKeyFlags::PIXEL_FONT) {
            swash::zeno::Vector::new(
                cache_key.x_bin.as_float().round(),
                cache_key.y_bin.as_float().round(),
            )
        } else {
            swash::zeno::Vector::new(cache_key.x_bin.as_float(), cache_key.y_bin.as_float())
        };
        let transform = if cache_key.flags.contains(CacheKeyFlags::FAKE_ITALIC) {
            Some(swash::zeno::Transform::skew(
                swash::zeno::Angle::from_degrees(14.0),
                swash::zeno::Angle::from_degrees(0.0),
            ))
        } else {
            None
        };

        let mut render = swash::scale::Render::new(&[
            swash::scale::Source::ColorOutline(0),
            swash::scale::Source::ColorBitmap(swash::scale::StrikeWith::BestFit),
            swash::scale::Source::Outline,
        ]);
        render
            .format(swash::zeno::Format::Alpha)
            .offset(offset)
            .transform(transform);
        if strength > 0.0 {
            render.embolden(strength);
        }
        render.render(&mut scaler, cache_key.glyph_id)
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

        let mut resolved_family = self.resolve_family(font_family);
        if self.shape_cache_generation != self.atlas.generation() {
            self.shape_cache.clear();
            self.shape_cache_generation = self.atlas.generation();
        }
        let mut key = ShapeCacheKey {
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

        if !self.full_system_fonts_loaded
            && buffer
                .layout_runs()
                .any(|run| run.glyphs.iter().any(|glyph| glyph.glyph_id == 0))
        {
            self.ensure_full_system_fonts();
            resolved_family = self.resolve_family(font_family);
            key.family = resolved_family.clone();
            let mut attrs = Attrs::new().family(family_from_name(&resolved_family));
            if bold {
                attrs = attrs.weight(Weight::BOLD);
            }
            buffer.set_text(text, &attrs, Shaping::Advanced, None);
            buffer.shape_until_scroll(&mut self.font_system, false);
        }

        // Retry up to 3 times if the atlas grows or resets mid-line so no returned quad
        // references stale UVs.
        let mut retries = 0u8;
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
                    } else if let Some(image) = self.rasterize_glyph(physical.cache_key) {
                        if image.placement.width == 0 || image.placement.height == 0 {
                            None
                        } else {
                            let inserted =
                                self.atlas.insert_swash_image(physical.cache_key, &image);
                            if self.atlas.generation() != pass_gen {
                                reset_occurred = true;
                            }
                            inserted
                        }
                    } else {
                        None
                    };

                    if reset_occurred && retries < 3 {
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

                if reset_occurred && retries < 3 {
                    break;
                }
            }

            if reset_occurred && retries < 3 {
                retries += 1;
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

    #[cfg(test)]
    pub(crate) fn set_atlas_for_test(&mut self, atlas: GlyphAtlas) {
        self.atlas = atlas;
        self.shape_cache.clear();
        self.shape_cache_generation = self.atlas.generation();
    }

    /// Drop transient shaping and swash caches (keeps glyph atlas intact).
    pub fn trim_caches(&mut self) {
        self.swash_cache.image_cache.clear();
        self.swash_cache.image_cache.shrink_to_fit();
        self.shape_cache.clear();
        self.shape_cache.shrink_to_fit();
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

    #[test]
    fn clearstem_coverage_parity_50pct_all_four_modes() {
        use crate::config::TextRenderingMode;

        let alpha = 128.0 / 255.0;
        let bow = |mode| {
            let shaped = shape_glyph_coverage(alpha, 0.0, mode);
            (255.0 * (1.0 - shaped)).round() as i32
        };
        let wob = |mode| {
            let shaped = shape_glyph_coverage(alpha, 1.0, mode);
            (255.0 * shaped).round() as i32
        };

        assert!((bow(TextRenderingMode::Stock) - 128).abs() <= 1);
        assert!((wob(TextRenderingMode::Stock) - 128).abs() <= 1);

        assert!((bow(TextRenderingMode::Accurate) - 188).abs() <= 1);
        assert!((wob(TextRenderingMode::Accurate) - 188).abs() <= 1);

        assert!((bow(TextRenderingMode::CoreText) - 161).abs() <= 1);
        assert!((173..=174).contains(&wob(TextRenderingMode::CoreText)));

        assert!((bow(TextRenderingMode::Oled) - 97).abs() <= 1);
        assert!((wob(TextRenderingMode::Oled) - 118).abs() <= 1);
    }

    #[test]
    fn clearstem_coverage_endpoints_and_midgray_continuity() {
        use crate::config::TextRenderingMode;

        for mode in [
            TextRenderingMode::CoreText,
            TextRenderingMode::Oled,
            TextRenderingMode::Accurate,
            TextRenderingMode::Stock,
        ] {
            for luma in [0.0, 0.5, 1.0] {
                assert_eq!(shape_glyph_coverage(0.0, luma, mode), 0.0);
                assert_eq!(shape_glyph_coverage(1.0, luma, mode), 1.0);
                let mid = shape_glyph_coverage(0.5, luma, mode);
                assert!(mid.is_finite());
                assert!((0.0..=1.0).contains(&mid));
            }
        }
    }

    #[test]
    fn foreground_srgb_luma_matches_rec709() {
        use crate::config::Rgba;

        let black = foreground_srgb_luma(Rgba::rgb(0, 0, 0));
        let white = foreground_srgb_luma(Rgba::rgb(255, 255, 255));
        let red = foreground_srgb_luma(Rgba::rgb(255, 0, 0));
        let green = foreground_srgb_luma(Rgba::rgb(0, 255, 0));
        let blue = foreground_srgb_luma(Rgba::rgb(0, 0, 255));

        assert!((black - 0.0).abs() < 1e-6);
        assert!((white - 1.0).abs() < 1e-6);
        assert!(green > red && red > blue);
    }

    #[test]
    fn clearstem_swash_embolden_strength_tapers_to_zero_at_retina_sizes() {
        let regular_12 = clearstem_swash_embolden_strength(12.0, 400.0);
        let regular_16 = clearstem_swash_embolden_strength(16.0, 400.0);
        let bold_12 = clearstem_swash_embolden_strength(12.0, 700.0);

        assert!(regular_12 > 0.0);
        assert!(regular_16 > 0.0);
        assert!(regular_12 >= regular_16);
        assert!(bold_12 > 0.0 && bold_12 < regular_12);

        // 75.0 * 32.0 = 2400.0 >= 2333.0 -> tapers to exact 0.0
        assert_eq!(clearstem_swash_embolden_strength(32.0, 400.0), 0.0);
        assert_eq!(clearstem_swash_embolden_strength(3.5, 400.0), 0.0);
        assert_eq!(clearstem_swash_embolden_strength(f32::NAN, 400.0), 0.0);
    }

    #[test]
    fn text_engine_set_text_rendering_resets_atlas_only_when_darkening_toggles() {
        use crate::config::TextRenderingMode;

        let mut engine = TextEngine::new();
        assert_eq!(engine.text_rendering(), TextRenderingMode::CoreText);
        assert_eq!(engine.atlas().generation(), 1);

        let shaped = engine.shape_line("Clearstem", "sans-serif", 16.0, false, None);
        assert!(!shaped.quads.is_empty());
        assert!(!engine.shape_cache.is_empty());

        // CoreText -> Oled keeps stem darkening active: no atlas reset or shape cache clear.
        engine.set_text_rendering(TextRenderingMode::Oled);
        assert_eq!(engine.text_rendering(), TextRenderingMode::Oled);
        assert_eq!(engine.atlas().generation(), 1);
        assert!(!engine.shape_cache.is_empty());

        // Oled -> Stock disables stem darkening: atlas resets and shape cache clears.
        engine.set_text_rendering(TextRenderingMode::Stock);
        assert_eq!(engine.text_rendering(), TextRenderingMode::Stock);
        assert_eq!(engine.atlas().generation(), 2);
        assert!(engine.shape_cache.is_empty());
    }

    #[test]
    fn shape_line_produces_color_quads_for_colrv1_emoji_when_installed() {
        let path = "/usr/share/fonts/google-noto-color-emoji-fonts/Noto-COLRv1.ttf";
        if !std::path::Path::new(path).exists() {
            return;
        }

        let mut engine = TextEngine::new();
        let shaped = engine.shape_line("😀 🚀", "sans-serif", 24.0, false, None);
        assert!(shaped.width > 0.0);
        assert!(shaped.height > 0.0);
        assert!(
            shaped.quads.iter().any(|q| q.is_color),
            "expected at least one color emoji quad in default stem-darkening mode, got {:?}",
            shaped.quads
        );
        assert!(engine.colr_font_ids.values().any(|&has_colr| has_colr));

        engine.set_text_rendering(crate::config::TextRenderingMode::Stock);
        let stock_shaped = engine.shape_line("😀 🚀", "sans-serif", 24.0, false, None);
        assert!(
            stock_shaped.quads.iter().any(|q| q.is_color),
            "expected at least one color emoji quad in Stock mode, got {:?}",
            stock_shaped.quads
        );
    }

    #[test]
    fn rasterize_glyph_does_not_grow_swash_image_cache_and_trim_clears_shape_cache() {
        let mut text = TextEngine::new();
        text.set_text_rendering(crate::config::TextRenderingMode::Stock);

        let shaped = text.shape_line("Uncached swash check", "sans-serif", 16.0, false, None);
        assert!(!shaped.quads.is_empty());
        assert!(text.swash_cache.image_cache.is_empty());
        assert!(!text.shape_cache.is_empty());

        text.trim_caches();
        assert!(text.swash_cache.image_cache.is_empty());
        assert!(text.shape_cache.is_empty());
    }

    #[test]
    fn growable_glyph_atlas_doubles_on_overflow_up_to_max_then_resets() {
        let mut atlas = GlyphAtlas::new_growable(16, 16, 32, 32);
        assert_eq!(atlas.dimensions(), (16, 16));
        assert_eq!(atlas.generation(), 1);

        let full_row = vec![200_u8; 16 * 8];
        let e1 = atlas
            .insert_raw(None, 16, 8, SwashContent::Mask, &full_row, 0, 0)
            .expect("first glyph fits in 16x16");
        assert_eq!((e1.x, e1.y), (0, 0));
        assert_eq!(atlas.dimensions(), (16, 16));
        assert_eq!(atlas.generation(), 1);

        // Next shelf starts at y = 9; an 8x9 glyph overflows 16x16 and grows to 32x32.
        let tall = vec![150_u8; 8 * 9];
        let e2 = atlas
            .insert_raw(None, 8, 9, SwashContent::Mask, &tall, 0, 0)
            .expect("grows to 32x32");
        assert_eq!(atlas.dimensions(), (32, 32));
        assert_eq!(atlas.generation(), 2);
        assert_eq!((e2.x, e2.y), (0, 0));

        // Fill remaining space in 32x32: shelf 2 at y = 10 with 32x16 fits.
        let wide = vec![180_u8; 32 * 16];
        let e3 = atlas
            .insert_raw(None, 32, 16, SwashContent::Mask, &wide, 0, 0)
            .expect("wide glyph fits on shelf 2 of 32x32");
        assert_eq!((e3.x, e3.y), (0, 10));
        assert_eq!(atlas.generation(), 2);

        // Next shelf at y = 27; an 8x9 glyph overflows 32x32 at max and resets in place.
        let e4 = atlas
            .insert_raw(None, 8, 9, SwashContent::Mask, &tall, 0, 0)
            .expect("resets at max size 32x32");
        assert_eq!(atlas.dimensions(), (32, 32));
        assert_eq!(atlas.generation(), 3);
        assert_eq!((e4.x, e4.y), (0, 0));

        atlas.reset_for_test();
        assert_eq!(atlas.generation(), 4);

        let too_wide = vec![255_u8; 33 * 4];
        assert!(atlas
            .insert_raw(None, 33, 4, SwashContent::Mask, &too_wide, 0, 0)
            .is_none());
        assert_eq!(atlas.generation(), 4);
    }

    #[test]
    fn growable_glyph_atlas_grows_directly_for_oversized_glyph_within_max() {
        let mut atlas = GlyphAtlas::new_growable(16, 16, 64, 64);
        assert_eq!(atlas.dimensions(), (16, 16));
        assert_eq!(atlas.generation(), 1);

        let glyph = vec![220_u8; 20 * 4];
        let entry = atlas
            .insert_raw(None, 20, 4, SwashContent::Mask, &glyph, 0, 0)
            .expect("20x4 glyph grows 16x16 -> 32x32 directly");
        assert_eq!(atlas.dimensions(), (32, 32));
        assert_eq!(atlas.generation(), 2);
        assert_eq!((entry.x, entry.y), (0, 0));
    }

    #[test]
    fn shape_line_retries_across_multiple_atlas_doublings() {
        let mut engine = TextEngine::new();
        engine.set_atlas_for_test(GlyphAtlas::new_growable(32, 32, MAX_ATLAS_SIZE, MAX_ATLAS_SIZE));
        let sample = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789!@#$%^&*()";
        let first = engine.shape_line(sample, "sans-serif", 24.0, false, None);
        assert!(!first.quads.is_empty());
        assert!(
            engine.atlas().generation() >= 3,
            "expected >= 2 doublings (generation >= 3), got {}",
            engine.atlas().generation()
        );
        assert!(
            engine.atlas().dimensions().0 >= 128,
            "expected atlas width >= 128, got {:?}",
            engine.atlas().dimensions()
        );

        engine.trim_caches();
        let second = engine.shape_line(sample, "sans-serif", 24.0, false, None);
        assert_eq!(first.quads.len(), second.quads.len());
        for (q1, q2) in first.quads.iter().zip(second.quads.iter()) {
            assert_eq!((q1.u0, q1.v0, q1.u1, q1.v1), (q2.u0, q2.v0, q2.u1, q2.v1));
        }
    }

    #[test]
    fn normalize_posix_locale_handles_c_posix_encodings_and_modifiers() {
        assert_eq!(normalize_posix_locale(""), None);
        assert_eq!(normalize_posix_locale("   "), None);
        assert_eq!(normalize_posix_locale("C"), None);
        assert_eq!(normalize_posix_locale("POSIX"), None);
        assert_eq!(normalize_posix_locale("C.UTF-8"), None);
        assert_eq!(normalize_posix_locale("C@euro"), None);
        assert_eq!(normalize_posix_locale(".UTF-8"), None);
        assert_eq!(normalize_posix_locale("fr_FR.UTF-8@euro"), Some("fr-FR".to_string()));
        assert_eq!(normalize_posix_locale("en_US"), Some("en-US".to_string()));
    }

    #[test]
    fn selective_startup_loads_subset_of_faces_and_starts_at_512_atlas() {
        let engine = TextEngine::new();
        assert_eq!(engine.atlas().dimensions(), (INITIAL_ATLAS_SIZE, INITIAL_ATLAS_SIZE));

        if crate::render::fontconfig::resolve_font_files(&["sans-serif".to_string()])
            .is_none_or(|p| p.is_empty())
        {
            return;
        }

        assert!(!engine.full_system_fonts_loaded);
        assert!(!engine.loaded_font_paths.is_empty());
        assert!(engine.font_system.db().faces().count() > 0);
    }

    #[test]
    fn missing_glyph_triggers_lazy_full_system_font_load_once() {
        if crate::render::fontconfig::resolve_font_files(&["sans-serif".to_string()])
            .is_none_or(|p| p.is_empty())
        {
            return;
        }

        let mut engine = TextEngine::new();
        assert!(!engine.full_system_fonts_loaded);

        let _ = engine.shape_line("\u{13000}", "sans-serif", 16.0, false, None);
        assert!(engine.full_system_fonts_loaded);
        let faces_after_first = engine.font_system.db().faces().count();

        let _ = engine.shape_line("\u{13001}", "sans-serif", 16.0, false, None);
        assert!(engine.full_system_fonts_loaded);
        assert_eq!(engine.font_system.db().faces().count(), faces_after_first);
    }

    #[test]
    fn ensure_font_family_handles_generic_existing_and_reloaded_families() {
        if crate::render::fontconfig::resolve_font_files(&["sans-serif".to_string()])
            .is_none_or(|p| p.is_empty())
        {
            return;
        }

        let mut engine = TextEngine::new();
        assert!(!engine.full_system_fonts_loaded);
        let initial_paths = engine.loaded_font_paths.len();

        engine.ensure_font_family("");
        engine.ensure_font_family("sans-serif");
        engine.ensure_font_family(&crate::config::ThemeConfig::default().font);
        assert!(!engine.full_system_fonts_loaded);
        assert_eq!(engine.loaded_font_paths.len(), initial_paths);

        let loaded_family = engine
            .font_system
            .db()
            .faces()
            .flat_map(|f| f.families.iter().map(|(n, _)| n.clone()))
            .find(|n| !n.eq_ignore_ascii_case(&crate::config::ThemeConfig::default().font));
        if let Some(existing) = loaded_family {
            engine.ensure_font_family(&existing);
            assert!(!engine.full_system_fonts_loaded);
            assert_eq!(engine.loaded_font_paths.len(), initial_paths);
        }

        if let Some(serif_paths) =
            crate::render::fontconfig::resolve_font_files(&["serif".to_string()])
        {
            let unseen: Vec<PathBuf> = serif_paths
                .into_iter()
                .filter(|p| !engine.loaded_font_paths.contains(p))
                .collect();
            if !unseen.is_empty() {
                let mut tmp_db = cosmic_text::fontdb::Database::new();
                for path in &unseen {
                    let _ = tmp_db.load_font_file(path);
                }
                let new_family = tmp_db
                    .faces()
                    .flat_map(|f| f.families.iter().map(|(n, _)| n.clone()))
                    .find(|n| !is_generic_family(n) && !db_has_family(engine.font_system.db(), n));
                if let Some(family) = new_family {
                    let before_paths = engine.loaded_font_paths.len();
                    engine.ensure_font_family(&family);
                    assert!(!engine.full_system_fonts_loaded);
                    assert!(engine.loaded_font_paths.len() > before_paths);
                    assert!(db_has_family(engine.font_system.db(), &family));
                }
            }
        }

        engine.ensure_font_family("NonExistentReloadFamily");
        assert!(engine.full_system_fonts_loaded);
    }
}
