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
    Gradient { inner: Rgba, outer: Rgba },
    Texture(GlesTexture),
}

#[derive(Debug)]
pub struct WallpaperRenderer {
    source: WallpaperSource,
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

pub fn decode_image_file(path: &Path) -> Result<DecodedImage, String> {
    let reader = ImageReader::open(path)
        .map_err(|err| format!("failed to open {}: {err}", path.display()))?
        .with_guessed_format()
        .map_err(|err| format!("failed to guess image format for {}: {err}", path.display()))?;
    let image = reader
        .decode()
        .map_err(|err| format!("failed to decode {}: {err}", path.display()))?;
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 {
        return Err(format!("decoded empty image from {}", path.display()));
    }
    Ok(DecodedImage { width, height, rgba: rgba.into_raw() })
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
        let source = match mode {
            WallpaperMode::Gradient(colors) => {
                if let (Some(&inner), Some(&outer)) = (colors.first(), colors.last()) {
                    WallpaperSource::Gradient { inner, outer }
                } else {
                    WallpaperSource::Gradient { inner: CLEAR_NAVY_INNER, outer: CLEAR_NAVY_OUTER }
                }
            }
            WallpaperMode::Image(path) => load_image_texture(path, renderer),
            WallpaperMode::Directory(dir) => match pick_directory_image(dir) {
                Some(path) => load_image_texture(&path, renderer),
                None => {
                    log::warn!(
                        "no supported wallpaper image found in {}; using Clear Navy gradient",
                        dir.display()
                    );
                    WallpaperSource::Gradient { inner: CLEAR_NAVY_INNER, outer: CLEAR_NAVY_OUTER }
                }
            },
        };
        Self { source }
    }

    pub fn draw(&self, renderer: &mut GlesRenderer, width: f32, height: f32) {
        if width <= 0.0 || height <= 0.0 {
            return;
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
        }
    }
}

fn load_image_texture(path: &Path, renderer: &mut GlesRenderer) -> WallpaperSource {
    match decode_image_file(path) {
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
}
