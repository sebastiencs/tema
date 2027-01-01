use std::path::{Path, PathBuf};

use image::ImageReader;

use crate::{
    config::{Rgba, WallpaperMode},
    render::{GlesRenderer, GlesTexture, GradientKind, RectF},
};

const CLEAR_NAVY_INNER: Rgba = Rgba::rgb(0x16, 0x3D, 0x57);
const CLEAR_NAVY_OUTER: Rgba = Rgba::rgb(0x0A, 0x14, 0x1E);

#[derive(Clone, Debug)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug)]
pub enum WallpaperSource {
    Gradient {
        inner: Rgba,
        outer: Rgba,
    },
    Texture(GlesTexture),
    /// Image path is retained for lazy decode/upload on next `draw()`.
    Unloaded,
}

#[derive(Debug)]
pub struct WallpaperRenderer {
    resolved_path: Option<PathBuf>,
    max_dims: Option<(u32, u32)>,
    source: WallpaperSource,
}

/// Largest `(width, height)` across valid (`> 0`) `OutputInfo` entries.
pub fn max_output_physical_dims(
    outputs: &[crate::wayland::client::OutputInfo],
) -> Option<(u32, u32)> {
    outputs
        .iter()
        .filter(|o| o.width > 0 && o.height > 0)
        .fold(None, |acc, o| {
            let (w, h) = (o.width as u32, o.height as u32);
            Some(match acc {
                Some((aw, ah)) => (aw.max(w), ah.max(h)),
                None => (w, h),
            })
        })
}

/// Compute cover-fit downscaled dimensions so neither axis is smaller than
/// `max_dims` (preserving aspect ratio for `cover_fit_rect`). Returns `None`
/// if any input dimension is `0`, or if `scale >= 1.0`, or if rounded
/// `dst_w >= src_w && dst_h >= src_h`.
pub fn cover_downscale_dims(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> Option<(u32, u32)> {
    if src_w == 0 || src_h == 0 || max_w == 0 || max_h == 0 {
        return None;
    }
    let scale = (max_w as f64 / src_w as f64).max(max_h as f64 / src_h as f64);
    if scale >= 1.0 {
        return None;
    }
    let dst_w = ((src_w as f64) * scale).round().max(1.0) as u32;
    let dst_h = ((src_h as f64) * scale).round().max(1.0) as u32;
    if dst_w >= src_w && dst_h >= src_h {
        return None;
    }
    Some((dst_w, dst_h))
}

pub fn pick_directory_image(dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if matches!(ext.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg" | "webp") {
            candidates.push(path);
        }
    }
    candidates.sort();
    candidates.into_iter().next()
}

/// Decode an image file, downscaling with `image.resize_exact(dst_w, dst_h, image::imageops::FilterType::Triangle)`
/// when `cover_downscale_dims` returns `Some((dst_w, dst_h))` (using `resize_exact` avoids 1 px aspect-ratio rounding drift).
pub fn decode_image_file_bounded(
    path: &Path,
    max_dims: Option<(u32, u32)>,
) -> Result<DecodedImage, String> {
    let reader = ImageReader::open(path)
        .map_err(|err| format!("failed to open {}: {err}", path.display()))?
        .with_guessed_format()
        .map_err(|err| format!("failed to guess image format for {}: {err}", path.display()))?;
    let image = reader
        .decode()
        .map_err(|err| format!("failed to decode {}: {err}", path.display()))?;
    let image = if let Some((max_w, max_h)) = max_dims {
        let (src_w, src_h) = (image.width(), image.height());
        if let Some((dst_w, dst_h)) = cover_downscale_dims(src_w, src_h, max_w, max_h) {
            image.resize_exact(dst_w, dst_h, image::imageops::FilterType::Triangle)
        } else {
            image
        }
    } else {
        image
    };
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 {
        return Err(format!("decoded empty image from {}", path.display()));
    }
    Ok(DecodedImage { width, height, rgba: rgba.into_raw() })
}

pub fn decode_image_file(path: &Path) -> Result<DecodedImage, String> {
    decode_image_file_bounded(path, None)
}

pub fn cover_fit_rect(img_w: f32, img_h: f32, dst_w: f32, dst_h: f32) -> RectF {
    if img_w <= 0.0 || img_h <= 0.0 || dst_w <= 0.0 || dst_h <= 0.0 {
        return RectF {
            x: 0.0,
            y: 0.0,
            width: dst_w.max(0.0),
            height: dst_h.max(0.0),
        };
    }
    let scale = (dst_w / img_w).max(dst_h / img_h);
    let width = img_w * scale;
    let height = img_h * scale;
    let x = (dst_w - width) * 0.5;
    let y = (dst_h - height) * 0.5;
    RectF { x, y, width, height }
}

impl WallpaperRenderer {
    pub fn from_config(mode: &WallpaperMode, renderer: &mut GlesRenderer) -> Self {
        Self::from_config_bounded(mode, None, renderer)
    }

    pub fn from_config_bounded(
        mode: &WallpaperMode,
        max_dims: Option<(u32, u32)>,
        renderer: &mut GlesRenderer,
    ) -> Self {
        let (resolved_path, source) = match mode {
            WallpaperMode::Gradient(colors) => {
                let source = if let (Some(&inner), Some(&outer)) = (colors.first(), colors.last()) {
                    WallpaperSource::Gradient { inner, outer }
                } else {
                    WallpaperSource::Gradient { inner: CLEAR_NAVY_INNER, outer: CLEAR_NAVY_OUTER }
                };
                (None, source)
            }
            WallpaperMode::Image(path) => {
                let source = load_image_texture(path, max_dims, renderer);
                let resolved = matches!(source, WallpaperSource::Texture(_)).then(|| path.clone());
                (resolved, source)
            }
            WallpaperMode::Directory(dir) => match pick_directory_image(dir) {
                Some(path) => {
                    let source = load_image_texture(&path, max_dims, renderer);
                    let resolved = matches!(source, WallpaperSource::Texture(_)).then_some(path);
                    (resolved, source)
                }
                None => {
                    log::warn!(
                        "no supported wallpaper image found in {}; using Clear Navy gradient",
                        dir.display()
                    );
                    (
                        None,
                        WallpaperSource::Gradient {
                            inner: CLEAR_NAVY_INNER,
                            outer: CLEAR_NAVY_OUTER,
                        },
                    )
                }
            },
        };
        Self { resolved_path, max_dims, source }
    }

    pub fn set_max_dims(&mut self, max_dims: Option<(u32, u32)>) {
        if matches!(self.source, WallpaperSource::Unloaded) {
            self.max_dims = max_dims;
            return;
        }
        let grew = match (self.max_dims, max_dims) {
            (Some((ow, oh)), Some((nw, nh))) => nw > ow || nh > oh,
            (Some(_), None) => true,
            _ => false,
        };
        if grew {
            self.max_dims = max_dims;
            if matches!(self.source, WallpaperSource::Texture(_)) {
                self.source = WallpaperSource::Unloaded;
            }
        }
    }

    pub fn release_texture(&mut self) {
        if matches!(self.source, WallpaperSource::Texture(_)) {
            self.source = WallpaperSource::Unloaded;
        }
    }

    pub fn draw(&mut self, renderer: &mut GlesRenderer, width: f32, height: f32) {
        if width <= 0.0 || height <= 0.0 {
            return;
        }
        if matches!(self.source, WallpaperSource::Unloaded) {
            if let Some(path) = self.resolved_path.as_deref() {
                let next = load_image_texture(path, self.max_dims, renderer);
                if !matches!(next, WallpaperSource::Texture(_)) {
                    self.resolved_path = None;
                }
                self.source = next;
            } else {
                self.source =
                    WallpaperSource::Gradient { inner: CLEAR_NAVY_INNER, outer: CLEAR_NAVY_OUTER };
            }
        }
        match &self.source {
            WallpaperSource::Gradient { inner, outer } => {
                renderer.draw_gradient(
                    RectF { x: 0.0, y: 0.0, width, height },
                    0.0,
                    GradientKind::Radial {
                        center_x: 0.5,
                        center_y: 0.5,
                        inner: *inner,
                        outer: *outer,
                    },
                );
            }
            WallpaperSource::Texture(tex) => {
                let rect = cover_fit_rect(tex.width() as f32, tex.height() as f32, width, height);
                renderer.draw_texture(rect, 0.0, tex, Rgba::rgb(0xFF, 0xFF, 0xFF));
            }
            WallpaperSource::Unloaded => {}
        }
    }
}

fn load_image_texture(
    path: &Path,
    max_dims: Option<(u32, u32)>,
    renderer: &mut GlesRenderer,
) -> WallpaperSource {
    match decode_image_file_bounded(path, max_dims) {
        Ok(decoded) => {
            match renderer.upload_rgba_texture(decoded.width, decoded.height, &decoded.rgba) {
                Ok(tex) => WallpaperSource::Texture(tex),
                Err(err) => {
                    log::warn!(
                        "failed to upload wallpaper texture {}: {err}; using Clear Navy gradient",
                        path.display()
                    );
                    WallpaperSource::Gradient { inner: CLEAR_NAVY_INNER, outer: CLEAR_NAVY_OUTER }
                }
            }
        }
        Err(err) => {
            log::warn!("{err}; using Clear Navy gradient");
            WallpaperSource::Gradient { inner: CLEAR_NAVY_INNER, outer: CLEAR_NAVY_OUTER }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use image::{ImageFormat, RgbaImage};

    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("tema-shell-{label}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn wallpaper_cover_fit_rect_preserves_aspect_ratio_for_wide_and_tall_images() {
        // Wide 2:1 image into 100x100 viewport -> 200x100 centered horizontally.
        let wide = cover_fit_rect(200.0, 100.0, 100.0, 100.0);
        assert!((wide.width / wide.height - 2.0).abs() < 1e-5);
        assert!((wide.width - 200.0).abs() < 1e-5);
        assert!((wide.height - 100.0).abs() < 1e-5);
        assert!((wide.x - (-50.0)).abs() < 1e-5);
        assert!(wide.y.abs() < 1e-5);

        // Tall 1:2 image into 200x100 viewport -> 200x400 centered vertically.
        let tall = cover_fit_rect(100.0, 200.0, 200.0, 100.0);
        assert!((tall.width / tall.height - 0.5).abs() < 1e-5);
        assert!((tall.width - 200.0).abs() < 1e-5);
        assert!((tall.height - 400.0).abs() < 1e-5);
        assert!(tall.x.abs() < 1e-5);
        assert!((tall.y - (-150.0)).abs() < 1e-5);
    }

    #[test]
    fn wallpaper_pick_directory_image_selects_first_supported_image() {
        let dir = unique_temp_dir("wp-dir");
        std::fs::write(dir.join("00-notes.txt"), b"not an image").expect("write txt");
        std::fs::write(dir.join("b-second.WEBP"), b"webp").expect("write webp");
        std::fs::write(dir.join("a-first.PNG"), b"png").expect("write png");

        let picked = pick_directory_image(&dir);
        assert_eq!(picked, Some(dir.join("a-first.PNG")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wallpaper_decode_image_file_decodes_in_memory_png() {
        let dir = unique_temp_dir("wp-decode");
        let path = dir.join("tiny.png");

        let pixels = vec![
            10, 20, 30, 255, // (0,0)
            40, 50, 60, 255, // (1,0)
            70, 80, 90, 255, // (0,1)
            100, 110, 120, 255, // (1,1)
        ];
        let img = RgbaImage::from_raw(2, 2, pixels.clone()).expect("build 2x2 image");
        img.save_with_format(&path, ImageFormat::Png)
            .expect("save png");

        let decoded = decode_image_file(&path).expect("decode png");
        assert_eq!(decoded.width, 2);
        assert_eq!(decoded.height, 2);
        assert_eq!(decoded.rgba, pixels);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cover_downscale_dims_preserves_aspect_ratio_and_skips_smaller_images() {
        assert_eq!(cover_downscale_dims(0, 1000, 1920, 1080), None);
        assert_eq!(cover_downscale_dims(1000, 0, 1920, 1080), None);
        assert_eq!(cover_downscale_dims(6000, 4000, 0, 1080), None);
        assert_eq!(cover_downscale_dims(6000, 4000, 1920, 0), None);

        assert_eq!(cover_downscale_dims(6000, 4000, 3840, 2160), Some((3840, 2560)));
        assert_eq!(cover_downscale_dims(4000, 6000, 1920, 1080), Some((1920, 2880)));
        assert_eq!(cover_downscale_dims(1280, 720, 1920, 1080), None);
        assert_eq!(cover_downscale_dims(1920, 1080, 1920, 1080), None);
    }

    #[test]
    fn decode_image_file_bounded_downscales_oversized_in_memory_png() {
        let dir = unique_temp_dir("wp-decode-bounded");
        let path = dir.join("oversized.png");

        let img = RgbaImage::from_pixel(600, 400, image::Rgba([30, 60, 90, 255]));
        img.save_with_format(&path, ImageFormat::Png)
            .expect("save png");

        let decoded =
            decode_image_file_bounded(&path, Some((300, 150))).expect("decode bounded png");
        assert_eq!(decoded.width, 300);
        assert_eq!(decoded.height, 200);
        assert_eq!(decoded.rgba.len(), 300 * 200 * 4);

        let unscaled =
            decode_image_file_bounded(&path, Some((1920, 1080))).expect("decode unscaled png");
        assert_eq!(unscaled.width, 600);
        assert_eq!(unscaled.height, 400);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn max_output_physical_dims_ignores_non_positive_and_picks_max() {
        use crate::wayland::client::OutputInfo;

        let make = |width, height| OutputInfo {
            global_name: 1,
            wl_output_id: 1,
            name: None,
            width,
            height,
            scale: 1,
            logical_width: None,
            logical_height: None,
        };

        assert_eq!(max_output_physical_dims(&[]), None);
        assert_eq!(max_output_physical_dims(&[make(0, 1080), make(1920, -1)]), None);
        assert_eq!(
            max_output_physical_dims(&[make(2560, 1440), make(1080, 1920), make(-1, 5000)]),
            Some((2560, 1920))
        );
    }
}
