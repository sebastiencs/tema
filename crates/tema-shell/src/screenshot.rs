use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

use image::{codecs::png::PngEncoder, ExtendedColorType, ImageEncoder, RgbaImage};

/// Target mode for a native Wayland screenshot capture.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScreenshotMode {
    Full,
    Zone,
    Window,
}

/// Physical pixel rectangle for cropping a captured RGBA buffer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CropRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Crop a tightly-packed RGBA8 buffer (`src_w × src_h`) to `rect`, clamping bounds to the source.
pub fn crop_rgba(
    rgba: &[u8],
    src_w: u32,
    src_h: u32,
    rect: CropRect,
) -> Result<(Vec<u8>, u32, u32), String> {
    if src_w == 0 || src_h == 0 {
        return Err("source image dimensions must be non-zero".to_string());
    }
    let expected_len = (src_w as usize)
        .checked_mul(src_h as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "source RGBA dimensions overflow".to_string())?;
    if rgba.len() != expected_len {
        return Err(format!(
            "source RGBA length {} does not match {}x{} ({} bytes)",
            rgba.len(),
            src_w,
            src_h,
            expected_len
        ));
    }

    let x0 = rect.x.min(src_w);
    let y0 = rect.y.min(src_h);
    let x1 = rect.x.saturating_add(rect.width).min(src_w);
    let y1 = rect.y.saturating_add(rect.height).min(src_h);
    let out_w = x1.saturating_sub(x0);
    let out_h = y1.saturating_sub(y0);
    if out_w == 0 || out_h == 0 {
        return Err("crop rectangle has zero area".to_string());
    }

    let src_stride = (src_w as usize) * 4;
    let dst_stride = (out_w as usize) * 4;
    let x_byte = (x0 as usize) * 4;
    let mut out = Vec::with_capacity(dst_stride * (out_h as usize));
    for row in y0..y1 {
        let start = (row as usize) * src_stride + x_byte;
        out.extend_from_slice(&rgba[start..start + dst_stride]);
    }

    Ok((out, out_w, out_h))
}

/// Resolve the default screenshot directory: `$XDG_PICTURES_DIR/Screenshots` → `$HOME/Pictures/Screenshots` → `/tmp`.
pub fn default_screenshot_dir() -> PathBuf {
    if let Some(pictures) = std::env::var_os("XDG_PICTURES_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(pictures).join("Screenshots");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join("Pictures").join("Screenshots");
    }
    PathBuf::from("/tmp")
}

/// Build a timestamped screenshot file path (`tema-YYYYMMDD-HHMMSS.png`) inside `dir`.
pub fn build_screenshot_path(dir: &Path) -> PathBuf {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;

    // SAFETY: `tm` is a C POD struct initialized to zero before `localtime_r` fills it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `secs` and `tm` are valid pointers for the duration of the call.
    let tm_ptr = unsafe { libc::localtime_r(&secs, &mut tm) };

    let filename = if tm_ptr.is_null() {
        format!("tema-{secs}.png")
    } else {
        format!(
            "tema-{:04}{:02}{:02}-{:02}{:02}{:02}.png",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec,
        )
    };
    dir.join(filename)
}

/// Encode tightly-packed RGBA8 pixels into an in-memory PNG byte vector.
pub fn encode_rgba_to_png(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 {
        return Err("image dimensions must be non-zero".to_string());
    }
    let expected_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "PNG RGBA dimensions overflow".to_string())?;
    if rgba.len() != expected_len {
        return Err(format!(
            "RGBA length {} does not match {}x{} ({} bytes)",
            rgba.len(),
            width,
            height,
            expected_len
        ));
    }

    let img = RgbaImage::from_raw(width, height, rgba.to_vec())
        .ok_or_else(|| "failed to construct RgbaImage from raw pixels".to_string())?;
    let mut png = Vec::new();
    let encoder = PngEncoder::new(&mut png);
    encoder
        .write_image(img.as_raw(), width, height, ExtendedColorType::Rgba8)
        .map_err(|e| format!("failed to encode PNG: {e}"))?;
    Ok(png)
}

/// Optionally crop RGBA pixels, encode once to PNG, save to disk, and best-effort copy via `wl-copy`.
pub fn save_and_copy_screenshot(
    rgba: &[u8],
    width: u32,
    height: u32,
    crop: Option<CropRect>,
) -> Result<PathBuf, String> {
    let png = match crop {
        Some(rect) => {
            let (cropped, cw, ch) = crop_rgba(rgba, width, height, rect)?;
            encode_rgba_to_png(&cropped, cw, ch)?
        }
        None => encode_rgba_to_png(rgba, width, height)?,
    };

    let dir = default_screenshot_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("failed to create screenshot directory {}: {e}", dir.display()))?;
    let path = build_screenshot_path(&dir);
    std::fs::write(&path, &png)
        .map_err(|e| format!("failed to write screenshot {}: {e}", path.display()))?;

    spawn_wl_copy_png(png);
    Ok(path)
}

/// Downsample a tightly-packed RGBA8 buffer so it fits within `max_w × max_h`
/// while preserving aspect ratio. Returns a copy unchanged if already within bounds.
pub fn resize_rgba_thumbnail(
    rgba: &[u8],
    src_w: u32,
    src_h: u32,
    max_w: u32,
    max_h: u32,
) -> Result<(Vec<u8>, u32, u32), String> {
    if src_w == 0 || src_h == 0 {
        return Err("source image dimensions must be non-zero".to_string());
    }
    if max_w == 0 || max_h == 0 {
        return Err("thumbnail max dimensions must be non-zero".to_string());
    }
    let expected_len = (src_w as usize)
        .checked_mul(src_h as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "source RGBA dimensions overflow".to_string())?;
    if rgba.len() != expected_len {
        return Err(format!(
            "source RGBA length {} does not match {}x{} ({} bytes)",
            rgba.len(),
            src_w,
            src_h,
            expected_len
        ));
    }

    if src_w <= max_w && src_h <= max_h {
        return Ok((rgba.to_vec(), src_w, src_h));
    }

    let scale = (max_w as f64 / src_w as f64).min(max_h as f64 / src_h as f64);
    let dst_w = ((src_w as f64 * scale).round() as u32).clamp(1, max_w);
    let dst_h = ((src_h as f64 * scale).round() as u32).clamp(1, max_h);

    let img = RgbaImage::from_raw(src_w, src_h, rgba.to_vec())
        .ok_or_else(|| "failed to construct RgbaImage from raw pixels".to_string())?;
    let resized =
        image::imageops::resize(&img, dst_w, dst_h, image::imageops::FilterType::Triangle);
    Ok((resized.into_raw(), dst_w, dst_h))
}

/// Best-effort open a saved screenshot file with `xdg-open` on a detached thread.
pub fn open_screenshot_file(path: &Path) {
    let path = path.to_path_buf();
    if let Err(err) = std::thread::Builder::new()
        .name("tema-xdg-open".into())
        .spawn(move || {
            let mut child = match Command::new("xdg-open")
                .arg(&path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(child) => child,
                Err(err) => {
                    log::debug!("xdg-open unavailable for {}: {err}", path.display());
                    return;
                }
            };

            if let Err(err) = child.wait() {
                log::debug!("failed to wait on xdg-open process: {err}");
            }
        })
    {
        log::debug!("failed to spawn xdg-open helper thread: {err}");
    }
}

fn spawn_wl_copy_png(png: Vec<u8>) {
    if let Err(err) = std::thread::Builder::new()
        .name("tema-wl-copy".into())
        .spawn(move || {
            let mut child = match Command::new("wl-copy")
                .args(["--type", "image/png"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(child) => child,
                Err(err) => {
                    log::debug!("wl-copy unavailable: {err}");
                    return;
                }
            };

            if let Some(mut stdin) = child.stdin.take() {
                if let Err(err) = stdin.write_all(&png) {
                    log::debug!("failed to write PNG to wl-copy stdin: {err}");
                }
                drop(stdin);
            }

            if let Err(err) = child.wait() {
                log::debug!("failed to wait on wl-copy process: {err}");
            }
        })
    {
        log::debug!("failed to spawn wl-copy helper thread: {err}");
    }
}

#[cfg(test)]
mod tests {
    use image::ImageReader;

    use super::*;

    #[test]
    fn screenshot_crops_rgba_and_encodes_valid_png() {
        // 4x3 image with distinct per-pixel RGBA values.
        let mut src = Vec::with_capacity(4 * 3 * 4);
        for y in 0..3_u8 {
            for x in 0..4_u8 {
                src.extend_from_slice(&[x * 40 + 10, y * 60 + 20, x + y * 10, 255]);
            }
        }

        // Crop (x=1, y=1, w=5, h=4) clamps to (1,1)..(4,3) -> 3x2.
        let (cropped, cw, ch) = crop_rgba(&src, 4, 3, CropRect { x: 1, y: 1, width: 5, height: 4 })
            .expect("clamped crop should succeed");
        assert_eq!((cw, ch), (3, 2));
        assert_eq!(cropped.len(), 3 * 2 * 4);

        let png = encode_rgba_to_png(&cropped, cw, ch).expect("PNG encoding should succeed");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));

        let decoded = ImageReader::new(std::io::Cursor::new(&png))
            .with_guessed_format()
            .expect("format guess")
            .decode()
            .expect("decode PNG")
            .to_rgba8();
        assert_eq!(decoded.dimensions(), (3, 2));
        assert_eq!(decoded.get_pixel(0, 0).0, [50, 80, 11, 255]);
        assert_eq!(decoded.get_pixel(2, 1).0, [130, 140, 23, 255]);

        // Zero-area or out-of-bounds crops are rejected.
        assert!(crop_rgba(&src, 4, 3, CropRect { x: 4, y: 0, width: 2, height: 2 }).is_err());
        assert!(crop_rgba(&src, 4, 3, CropRect { x: 0, y: 0, width: 0, height: 2 }).is_err());

        // ScreenshotMode serializes in kebab-case and path matches expected pattern.
        assert_eq!(serde_json::to_string(&ScreenshotMode::Full).unwrap(), "\"full\"");
        assert_eq!(serde_json::to_string(&ScreenshotMode::Zone).unwrap(), "\"zone\"");
        assert_eq!(serde_json::to_string(&ScreenshotMode::Window).unwrap(), "\"window\"");

        let path = build_screenshot_path(Path::new("/tmp/shots"));
        assert_eq!(path.parent(), Some(Path::new("/tmp/shots")));
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("tema-"));
        assert!(name.ends_with(".png"));
        assert_eq!(name.len(), "tema-YYYYMMDD-HHMMSS.png".len());
    }

    #[test]
    fn resize_rgba_thumbnail_preserves_aspect_and_skips_small_images() {
        // Landscape 1600x900 -> 480x270 within 480x300.
        let landscape = vec![42_u8; 1600 * 900 * 4];
        let (out, w, h) = resize_rgba_thumbnail(&landscape, 1600, 900, 480, 300)
            .expect("landscape downscale should succeed");
        assert_eq!((w, h), (480, 270));
        assert_eq!(out.len(), 480 * 270 * 4);

        // Portrait 600x1200 -> 150x300 within 480x300.
        let portrait = vec![99_u8; 600 * 1200 * 4];
        let (out, w, h) = resize_rgba_thumbnail(&portrait, 600, 1200, 480, 300)
            .expect("portrait downscale should succeed");
        assert_eq!((w, h), (150, 300));
        assert_eq!(out.len(), 150 * 300 * 4);

        // Already within bounds (200x100 <= 480x300) -> returned unchanged.
        let small: Vec<u8> = (0..(200 * 100 * 4)).map(|i| (i % 251) as u8).collect();
        let (out, w, h) =
            resize_rgba_thumbnail(&small, 200, 100, 480, 300).expect("no-op copy should succeed");
        assert_eq!((w, h), (200, 100));
        assert_eq!(out, small);

        // Error paths: zero dimensions and mismatched byte length.
        assert!(resize_rgba_thumbnail(&[], 0, 10, 480, 300).is_err());
        assert!(resize_rgba_thumbnail(&[], 10, 0, 480, 300).is_err());
        assert!(resize_rgba_thumbnail(&small, 200, 100, 0, 300).is_err());
        assert!(resize_rgba_thumbnail(&small, 200, 100, 480, 0).is_err());
        assert!(resize_rgba_thumbnail(&[0_u8; 12], 2, 2, 480, 300).is_err());
    }
}
