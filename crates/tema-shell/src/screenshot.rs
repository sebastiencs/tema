use std::{
    ffi::OsStr,
    fs::{DirBuilder, OpenOptions},
    io::{ErrorKind, Write},
    os::unix::fs::{symlink, DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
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

static LATEST_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Supported screenshot delay presets (in seconds) shown in the Control Center drawer.
pub const SCREENSHOT_DELAY_OPTIONS: [u8; 4] = [0, 3, 5, 10];

#[derive(serde::Serialize, serde::Deserialize)]
struct PersistedScreenshotState {
    delay_secs: u8,
}

/// Resolve the persisted screenshot state path (`$XDG_STATE_HOME/tema-shell/screenshot-state.json`).
pub fn default_screenshot_state_path() -> PathBuf {
    default_screenshot_state_path_from(
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

fn default_screenshot_state_path_from(
    xdg_state_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> PathBuf {
    if let Some(state_home) = xdg_state_home.filter(|v| Path::new(v).is_absolute()) {
        return PathBuf::from(state_home)
            .join("tema-shell")
            .join("screenshot-state.json");
    }
    if let Some(home_dir) = home.filter(|v| Path::new(v).is_absolute()) {
        return PathBuf::from(home_dir)
            .join(".local")
            .join("state")
            .join("tema-shell")
            .join("screenshot-state.json");
    }
    default_screenshot_dir().join("screenshot-state.json")
}

/// Normalize `secs` to a supported [`SCREENSHOT_DELAY_OPTIONS`] preset (falling back to `0`).
pub fn normalize_screenshot_delay(secs: u8) -> u8 {
    if SCREENSHOT_DELAY_OPTIONS.contains(&secs) {
        secs
    } else {
        0
    }
}

/// Load the last-used screenshot delay in seconds, falling back to `0` if missing, corrupt, or unsupported.
pub fn load_screenshot_delay(path: &Path) -> u8 {
    if let Some(parent) = path.parent() {
        if parent == default_screenshot_dir() {
            let Ok(dir_meta) = std::fs::symlink_metadata(parent) else {
                return 0;
            };
            // SAFETY: `geteuid` has no preconditions and always succeeds on Unix.
            let euid = unsafe { libc::geteuid() };
            if !dir_meta.file_type().is_dir()
                || dir_meta.uid() != euid
                || (dir_meta.mode() & 0o077) != 0
            {
                log::warn!(
                    "refusing to read screenshot state from insecure dir {}",
                    parent.display()
                );
                return 0;
            }
        }
    }

    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) => {
            log::debug!(
                "screenshot state {} unavailable ({err}); defaulting to 0s",
                path.display()
            );
            return 0;
        }
    };
    if !meta.file_type().is_file() || meta.len() > 4096 {
        log::debug!("ignoring non-regular or oversized screenshot state {}", path.display());
        return 0;
    }

    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) => {
            log::debug!("screenshot state {} unreadable ({err}); defaulting to 0s", path.display());
            return 0;
        }
    };
    match serde_json::from_str::<PersistedScreenshotState>(&content) {
        Ok(state) if SCREENSHOT_DELAY_OPTIONS.contains(&state.delay_secs) => state.delay_secs,
        Ok(state) => {
            log::debug!(
                "ignoring unsupported persisted screenshot delay {}s in {}",
                state.delay_secs,
                path.display()
            );
            0
        }
        Err(err) => {
            log::debug!("ignoring corrupt screenshot state {}: {err}", path.display());
            0
        }
    }
}

/// Atomically persist the selected screenshot delay (in seconds) to `path`.
pub fn save_screenshot_delay(path: &Path, secs: u8) {
    let delay_secs = normalize_screenshot_delay(secs);
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            if parent == default_screenshot_dir() {
                if let Err(err) = ensure_private_screenshot_dir(parent) {
                    log::warn!("{err}");
                    return;
                }
            } else if let Err(err) = DirBuilder::new().recursive(true).mode(0o700).create(parent) {
                if err.kind() != ErrorKind::AlreadyExists {
                    log::warn!("failed to create screenshot state dir {}: {err}", parent.display());
                    return;
                }
            }
        }
    }

    let json = match serde_json::to_vec_pretty(&PersistedScreenshotState { delay_secs }) {
        Ok(bytes) => bytes,
        Err(err) => {
            log::warn!("failed to serialize screenshot state: {err}");
            return;
        }
    };

    let seq = LATEST_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".screenshot-state.{}.{seq}.tmp", std::process::id());
    let tmp_path = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    };

    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp_path)
    {
        Ok(mut file) => {
            if let Err(err) = file.write_all(&json) {
                let _ = std::fs::remove_file(&tmp_path);
                log::warn!(
                    "failed to write screenshot state temp file {}: {err}",
                    tmp_path.display()
                );
                return;
            }
        }
        Err(err) => {
            log::warn!("failed to create screenshot state temp file {}: {err}", tmp_path.display());
            return;
        }
    }

    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        log::warn!("failed to rename screenshot state temp file to {}: {err}", path.display());
    }
}

/// Resolve the default screenshot directory (`/tmp/tema-screens`).
pub fn default_screenshot_dir() -> PathBuf {
    PathBuf::from("/tmp/tema-screens")
}

/// Ensure `dir` exists as a real, user-owned `0700` directory (never following a symlink).
pub fn ensure_private_screenshot_dir(dir: &Path) -> Result<(), String> {
    match DirBuilder::new().recursive(true).mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => {
            return Err(format!("failed to create screenshot directory {}: {e}", dir.display()));
        }
    }

    let meta = std::fs::symlink_metadata(dir)
        .map_err(|e| format!("failed to inspect screenshot directory {}: {e}", dir.display()))?;
    if !meta.file_type().is_dir() {
        return Err(format!(
            "screenshot directory {} is not a real directory (refusing symlinks/files)",
            dir.display()
        ));
    }
    // SAFETY: `geteuid` has no preconditions and always succeeds on Unix.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(format!(
            "screenshot directory {} is owned by uid {}, expected {}",
            dir.display(),
            meta.uid(),
            euid
        ));
    }
    let perms = meta.mode() & 0o777;
    if perms & 0o077 != 0 {
        return Err(format!(
            "screenshot directory {} has insecure permissions {:04o} (expected 0700)",
            dir.display(),
            perms
        ));
    }
    Ok(())
}

/// Write `png` to `base_path` with `O_CREAT | O_EXCL` (`0600`), appending `-1`, `-2`, ... on collision.
fn write_unique_screenshot_png(base_path: PathBuf, png: &[u8]) -> Result<PathBuf, String> {
    let dir = base_path
        .parent()
        .ok_or_else(|| format!("screenshot path has no parent: {}", base_path.display()))?;
    let stem = base_path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("invalid screenshot filename: {}", base_path.display()))?;
    let ext = base_path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("png");

    for attempt in 0..1000_u32 {
        let candidate = if attempt == 0 {
            base_path.clone()
        } else {
            dir.join(format!("{stem}-{attempt}.{ext}"))
        };
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&candidate)
        {
            Ok(mut file) => {
                file.write_all(png).map_err(|e| {
                    let _ = std::fs::remove_file(&candidate);
                    format!("failed to write screenshot {}: {e}", candidate.display())
                })?;
                return Ok(candidate);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!("failed to create screenshot {}: {e}", candidate.display()));
            }
        }
    }

    Err(format!("failed to allocate unique screenshot filename for {}", base_path.display()))
}

/// Atomically point `<dir>/latest.png` at `target`'s filename using a relative symlink.
pub fn update_latest_symlink(dir: &Path, target: &Path) -> Result<(), String> {
    if target.parent() != Some(dir) {
        return Err(format!(
            "screenshot target {} is not directly inside {}",
            target.display(),
            dir.display()
        ));
    }
    let file_name = target
        .file_name()
        .ok_or_else(|| format!("screenshot path has no file name: {}", target.display()))?;
    if file_name == OsStr::new("latest.png") {
        return Err("refusing to point latest.png at itself".to_string());
    }
    let latest_path = dir.join("latest.png");
    let seq = LATEST_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!(".latest.png.tmp.{}.{seq}", std::process::id()));
    symlink(file_name, &tmp_path)
        .map_err(|e| format!("failed to create temporary symlink {}: {e}", tmp_path.display()))?;
    if let Err(e) = std::fs::rename(&tmp_path, &latest_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("failed to update {}: {e}", latest_path.display()));
    }
    Ok(())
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
    ensure_private_screenshot_dir(&dir)?;
    let path = write_unique_screenshot_png(build_screenshot_path(&dir), &png)?;
    if let Err(err) = update_latest_symlink(&dir, &path) {
        log::warn!("{err}");
    }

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

/// Best-effort open a saved screenshot or recording file using `gio open` (falling back to
/// `xdg-open`) on a detached thread.
pub fn open_screenshot_file(path: &Path) {
    let path = path.to_path_buf();
    if let Err(err) = std::thread::Builder::new()
        .name("tema-open-file".into())
        .spawn(move || {
            let mut gio_cmd = Command::new("gio");
            gio_cmd
                .arg("open")
                .arg(&path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped());
            crate::mem_hygiene::scrub_child_env(&mut gio_cmd);
            let try_gio = gio_cmd.output();
            if let Ok(output) = try_gio {
                if output.status.success() {
                    return;
                }
                let stderr = String::from_utf8_lossy(&output.stderr);
                log::warn!(
                    "gio open failed for {} (status {}): {}",
                    path.display(),
                    output.status,
                    stderr.trim()
                );
            }

            let mut xdg_cmd = Command::new("xdg-open");
            xdg_cmd
                .arg(&path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped());
            crate::mem_hygiene::scrub_child_env(&mut xdg_cmd);
            match xdg_cmd.output() {
                Ok(output) if output.status.success() => {}
                Ok(output) => {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    log::warn!(
                        "xdg-open failed for {} (status {}): {}",
                        path.display(),
                        output.status,
                        stderr.trim()
                    );
                }
                Err(err) => {
                    log::warn!("xdg-open unavailable for {}: {err}", path.display());
                }
            }
        })
    {
        log::warn!("failed to spawn open-file helper thread: {err}");
    }
}

/// Best-effort copy an encoded PNG byte buffer to the Wayland clipboard via `wl-copy`.
pub fn spawn_wl_copy_png(png: Vec<u8>) {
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

    #[test]
    fn default_dir_permissions_unique_writes_and_latest_symlink() {
        use std::os::unix::fs::PermissionsExt;

        assert_eq!(default_screenshot_dir(), PathBuf::from("/tmp/tema-screens"));

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir()
            .join(format!("tema-shell-screenshot-test-{}-{nanos}", std::process::id()));
        let dir = root.join("screens");
        ensure_private_screenshot_dir(&dir).expect("create private 0700 dir");
        assert_eq!(std::fs::symlink_metadata(&dir).unwrap().mode() & 0o777, 0o700);
        // Re-running on an existing own 0700 dir succeeds.
        ensure_private_screenshot_dir(&dir).expect("accept existing own 0700 dir");

        // Symlinked directory is rejected.
        let link_dir = root.join("link-screens");
        symlink(&dir, &link_dir).expect("create symlink dir");
        assert!(ensure_private_screenshot_dir(&link_dir).is_err());

        // Overly permissive directory (0755) is rejected.
        let wide_dir = root.join("wide-screens");
        std::fs::create_dir(&wide_dir).expect("create wide dir");
        std::fs::set_permissions(&wide_dir, std::fs::Permissions::from_mode(0o755))
            .expect("chmod wide dir");
        assert!(ensure_private_screenshot_dir(&wide_dir).is_err());

        // Unique writes create 0600 files and disambiguate same-second collisions.
        let base = dir.join("tema-20261225-080000.png");
        let first = write_unique_screenshot_png(base.clone(), b"first").expect("write first");
        let second = write_unique_screenshot_png(base.clone(), b"second").expect("write second");
        assert_eq!(first, base);
        assert_eq!(second, dir.join("tema-20261225-080000-1.png"));
        assert_eq!(std::fs::symlink_metadata(&first).unwrap().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read(&first).unwrap(), b"first");
        assert_eq!(std::fs::read(&second).unwrap(), b"second");

        // Replacing an existing regular file at latest.png succeeds atomically.
        let latest = dir.join("latest.png");
        std::fs::write(&latest, b"stale").expect("write regular latest.png");
        update_latest_symlink(&dir, &first).expect("replace regular file with symlink");
        assert_eq!(
            std::fs::read_link(&latest).expect("read first link"),
            PathBuf::from("tema-20261225-080000.png")
        );
        assert_eq!(std::fs::read(&latest).expect("read first target"), b"first");

        // Updating symlink atomically replaces prior symlink.
        update_latest_symlink(&dir, &second).expect("second symlink update");
        assert_eq!(
            std::fs::read_link(&latest).expect("read second link"),
            PathBuf::from("tema-20261225-080000-1.png")
        );
        assert_eq!(std::fs::read(&latest).expect("read second target"), b"second");

        // Replacing a dangling symlink succeeds.
        std::fs::remove_file(&latest).unwrap();
        symlink("nonexistent.png", &latest).expect("create dangling latest.png");
        update_latest_symlink(&dir, &second).expect("replace dangling symlink");
        assert_eq!(
            std::fs::read_link(&latest).unwrap(),
            PathBuf::from("tema-20261225-080000-1.png")
        );

        // Edge-case rejections: self-target, target outside dir, missing dir.
        assert!(update_latest_symlink(&dir, &latest).is_err());
        assert!(update_latest_symlink(&dir, &root.join("other.png")).is_err());
        assert!(update_latest_symlink(&root.join("missing"), &root.join("missing/a.png")).is_err());

        // No leftover temp symlink files remain in `dir`.
        for entry in std::fs::read_dir(&dir).unwrap() {
            let name = entry.unwrap().file_name();
            assert!(
                !name.to_string_lossy().starts_with(".latest.png.tmp."),
                "unexpected temp file left behind: {name:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn screenshot_delay_state_persists_validates_and_resolves_xdg_paths() {
        assert_eq!(
            default_screenshot_state_path_from(
                Some(OsStr::new("/xdg/state")),
                Some(OsStr::new("/home/u"))
            ),
            PathBuf::from("/xdg/state/tema-shell/screenshot-state.json")
        );
        assert_eq!(
            default_screenshot_state_path_from(Some(OsStr::new("")), Some(OsStr::new("/home/u"))),
            PathBuf::from("/home/u/.local/state/tema-shell/screenshot-state.json")
        );
        assert_eq!(
            default_screenshot_state_path_from(
                Some(OsStr::new("relative/state")),
                Some(OsStr::new("/home/u"))
            ),
            PathBuf::from("/home/u/.local/state/tema-shell/screenshot-state.json")
        );
        assert_eq!(
            default_screenshot_state_path_from(None, Some(OsStr::new("/home/u"))),
            PathBuf::from("/home/u/.local/state/tema-shell/screenshot-state.json")
        );
        assert_eq!(
            default_screenshot_state_path_from(Some(OsStr::new("")), None),
            PathBuf::from("/tmp/tema-screens/screenshot-state.json")
        );

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir()
            .join(format!("tema-shell-delay-state-test-{}-{nanos}", std::process::id()));
        let state_path = root.join("nested").join("screenshot-state.json");

        // Missing file falls back to 0.
        assert_eq!(load_screenshot_delay(&state_path), 0);

        // Saving and loading each supported preset round-trips cleanly with 0600 permissions.
        for secs in SCREENSHOT_DELAY_OPTIONS {
            save_screenshot_delay(&state_path, secs);
            assert_eq!(std::fs::symlink_metadata(&state_path).unwrap().mode() & 0o777, 0o600);
            assert_eq!(load_screenshot_delay(&state_path), secs);
        }

        // Symlinked state file is ignored and falls back to 0.
        let link_path = root.join("nested").join("link-state.json");
        symlink(&state_path, &link_path).unwrap();
        assert_eq!(load_screenshot_delay(&link_path), 0);

        // Unsupported delay on disk falls back to 0.
        std::fs::write(&state_path, r#"{"delay_secs": 7}"#).unwrap();
        assert_eq!(load_screenshot_delay(&state_path), 0);

        // Corrupt JSON falls back to 0.
        std::fs::write(&state_path, "not json").unwrap();
        assert_eq!(load_screenshot_delay(&state_path), 0);

        // Saving an unsupported value normalizes to 0.
        save_screenshot_delay(&state_path, 42);
        assert_eq!(load_screenshot_delay(&state_path), 0);

        // No leftover temp files remain.
        for entry in std::fs::read_dir(state_path.parent().unwrap()).unwrap() {
            let name = entry.unwrap().file_name();
            assert!(
                !name.to_string_lossy().starts_with(".screenshot-state."),
                "unexpected temp file left behind: {name:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
