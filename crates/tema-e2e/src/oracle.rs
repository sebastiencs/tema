use std::{
    fs::File,
    io::BufWriter,
    path::{Path, PathBuf},
};

use anyhow::{bail, Context};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    /// Tightly-packed RGBA8 (`width * height * 4` bytes).
    pub rgba: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RectU {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct PixelDiff {
    pub max_channel_diff: u8,
    pub diff_pixels: u64,
    pub total_pixels: u64,
    pub first_diff: Option<(u32, u32, [u8; 4], [u8; 4])>,
}

fn validate_frame(frame: &CapturedFrame, label: &str) -> anyhow::Result<()> {
    let expected = (frame.width as usize)
        .checked_mul(frame.height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| anyhow::anyhow!("{label} frame dimensions overflow"))?;
    if frame.rgba.len() != expected {
        bail!(
            "{label} frame buffer length {} does not match {}x{}x4 ({expected})",
            frame.rgba.len(),
            frame.width,
            frame.height
        );
    }
    Ok(())
}

#[allow(dead_code)]
pub fn diff_frames(
    actual: &CapturedFrame,
    reference: &CapturedFrame,
    region: Option<RectU>,
) -> anyhow::Result<PixelDiff> {
    validate_frame(actual, "actual")?;
    validate_frame(reference, "reference")?;
    if actual.width != reference.width || actual.height != reference.height {
        bail!(
            "frame dimensions differ: actual {}x{} vs reference {}x{}",
            actual.width,
            actual.height,
            reference.width,
            reference.height
        );
    }

    let (x0, y0, x1, y1) = match region {
        None => (0, 0, actual.width, actual.height),
        Some(r) => {
            let x_end =
                r.x.checked_add(r.width)
                    .ok_or_else(|| anyhow::anyhow!("region x+width overflows"))?;
            let y_end =
                r.y.checked_add(r.height)
                    .ok_or_else(|| anyhow::anyhow!("region y+height overflows"))?;
            if x_end > actual.width || y_end > actual.height {
                bail!(
                    "diff region ({}, {} {}x{}) exceeds frame bounds {}x{}",
                    r.x,
                    r.y,
                    r.width,
                    r.height,
                    actual.width,
                    actual.height
                );
            }
            (r.x, r.y, x_end, y_end)
        }
    };

    let width = actual.width as usize;
    let mut max_channel_diff: u8 = 0;
    let mut diff_pixels: u64 = 0;
    let mut first_diff: Option<(u32, u32, [u8; 4], [u8; 4])> = None;

    for y in y0..y1 {
        let row_base = (y as usize) * width;
        for x in x0..x1 {
            let idx = (row_base + (x as usize)) * 4;
            let a = [
                actual.rgba[idx],
                actual.rgba[idx + 1],
                actual.rgba[idx + 2],
                actual.rgba[idx + 3],
            ];
            let b = [
                reference.rgba[idx],
                reference.rgba[idx + 1],
                reference.rgba[idx + 2],
                reference.rgba[idx + 3],
            ];
            let px_max = a[0]
                .abs_diff(b[0])
                .max(a[1].abs_diff(b[1]))
                .max(a[2].abs_diff(b[2]))
                .max(a[3].abs_diff(b[3]));
            if px_max > 0 {
                diff_pixels += 1;
                if px_max > max_channel_diff {
                    max_channel_diff = px_max;
                }
                if first_diff.is_none() {
                    first_diff = Some((x, y, a, b));
                }
            }
        }
    }

    let total_pixels = ((x1 - x0) as u64) * ((y1 - y0) as u64);
    Ok(PixelDiff { max_channel_diff, diff_pixels, total_pixels, first_diff })
}

fn write_rgba_png(path: &Path, frame: &CapturedFrame) -> anyhow::Result<()> {
    let file = File::create(path)
        .with_context(|| format!("failed to create PNG file {}", path.display()))?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), frame.width, frame.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .with_context(|| format!("failed to write PNG header {}", path.display()))?;
    writer
        .write_image_data(&frame.rgba)
        .with_context(|| format!("failed to write PNG image data {}", path.display()))?;
    writer
        .finish()
        .with_context(|| format!("failed to finish PNG stream {}", path.display()))?;
    Ok(())
}

pub fn save_png(path: &Path, frame: &CapturedFrame) -> anyhow::Result<()> {
    validate_frame(frame, "frame")?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create PNG directory {}", parent.display()))?;
        }
    }
    write_rgba_png(path, frame)
}

fn sanitize_test_dir_name(test_name: &str) -> String {
    test_name
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '.' => c,
            _ => '_',
        })
        .collect()
}

#[allow(dead_code)]
pub fn save_failure_artifacts(
    dir: &Path,
    test_name: &str,
    actual: &CapturedFrame,
    reference: &CapturedFrame,
    metrics: &serde_json::Value,
) -> anyhow::Result<Vec<PathBuf>> {
    validate_frame(actual, "actual")?;
    validate_frame(reference, "reference")?;

    let test_dir = dir.join(sanitize_test_dir_name(test_name));
    std::fs::create_dir_all(&test_dir)
        .with_context(|| format!("failed to create artifact dir {}", test_dir.display()))?;

    let actual_path = test_dir.join("actual.png");
    let reference_path = test_dir.join("reference.png");
    let diff_path = test_dir.join("diff.png");
    let metrics_path = test_dir.join("metrics.json");

    write_rgba_png(&actual_path, actual)?;
    write_rgba_png(&reference_path, reference)?;

    let mut written = vec![actual_path, reference_path];

    if actual.width == reference.width && actual.height == reference.height {
        let mut diff_rgba = vec![0u8; actual.rgba.len()];
        for (dst, (a, r)) in diff_rgba.chunks_exact_mut(4).zip(
            actual
                .rgba
                .chunks_exact(4)
                .zip(reference.rgba.chunks_exact(4)),
        ) {
            dst[0] = a[0].abs_diff(r[0]).saturating_mul(16);
            dst[1] = a[1].abs_diff(r[1]).saturating_mul(16);
            dst[2] = a[2].abs_diff(r[2]).saturating_mul(16);
            dst[3] = 255;
        }
        let diff_frame =
            CapturedFrame { width: actual.width, height: actual.height, rgba: diff_rgba };
        write_rgba_png(&diff_path, &diff_frame)?;
        written.push(diff_path);
    }

    let mut json_bytes = serde_json::to_vec_pretty(metrics)?;
    json_bytes.push(b'\n');
    std::fs::write(&metrics_path, &json_bytes)
        .with_context(|| format!("failed to write metrics {}", metrics_path.display()))?;
    written.push(metrics_path);

    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_frame(width: u32, height: u32, px: [u8; 4]) -> CapturedFrame {
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..(width * height) {
            rgba.extend_from_slice(&px);
        }
        CapturedFrame { width, height, rgba }
    }

    fn set_pixel(frame: &mut CapturedFrame, x: u32, y: u32, px: [u8; 4]) {
        let idx = ((y * frame.width + x) * 4) as usize;
        frame.rgba[idx..idx + 4].copy_from_slice(&px);
    }

    fn decode_png(path: &Path) -> (u32, u32, Vec<u8>) {
        let decoder = png::Decoder::new(std::io::BufReader::new(File::open(path).unwrap()));
        let mut reader = decoder.read_info().unwrap();
        let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).unwrap();
        buf.truncate(info.buffer_size());
        (info.width, info.height, buf)
    }

    #[test]
    fn diff_frames_reports_zero_for_identical_and_exact_diff_for_changed_pixel_and_region() {
        let base = solid_frame(4, 4, [10, 20, 30, 255]);
        let identical = base.clone();

        let zero = diff_frames(&base, &identical, None).unwrap();
        assert_eq!(
            zero,
            PixelDiff {
                max_channel_diff: 0,
                diff_pixels: 0,
                total_pixels: 16,
                first_diff: None,
            }
        );

        let mut modified = base.clone();
        set_pixel(&mut modified, 2, 1, [15, 20, 30, 255]);
        set_pixel(&mut modified, 3, 3, [10, 20, 42, 255]);

        let full = diff_frames(&modified, &base, None).unwrap();
        assert_eq!(
            full,
            PixelDiff {
                max_channel_diff: 12,
                diff_pixels: 2,
                total_pixels: 16,
                first_diff: Some((2, 1, [15, 20, 30, 255], [10, 20, 30, 255])),
            }
        );

        let top_left =
            diff_frames(&modified, &base, Some(RectU { x: 0, y: 0, width: 2, height: 2 })).unwrap();
        assert_eq!(top_left.diff_pixels, 0);
        assert_eq!(top_left.total_pixels, 4);

        let sub =
            diff_frames(&modified, &base, Some(RectU { x: 2, y: 1, width: 2, height: 2 })).unwrap();
        assert_eq!(
            sub,
            PixelDiff {
                max_channel_diff: 5,
                diff_pixels: 1,
                total_pixels: 4,
                first_diff: Some((2, 1, [15, 20, 30, 255], [10, 20, 30, 255])),
            }
        );
    }

    #[test]
    fn save_failure_artifacts_writes_valid_pngs_and_metrics_json() {
        let root =
            std::env::temp_dir().join(format!("tema-e2e-oracle-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        let reference = solid_frame(3, 2, [10, 20, 30, 255]);
        let mut actual = reference.clone();
        set_pixel(&mut actual, 1, 1, [15, 20, 50, 255]);

        let metrics = serde_json::json!({
            "max_channel_diff": 20,
            "diff_pixels": 1,
        });

        let paths =
            save_failure_artifacts(&root, "damage_16x16", &actual, &reference, &metrics).unwrap();
        assert_eq!(paths.len(), 4);

        let test_dir = root.join("damage_16x16");
        let (aw, ah, apx) = decode_png(&test_dir.join("actual.png"));
        assert_eq!((aw, ah), (3, 2));
        assert_eq!(apx, actual.rgba);

        let (rw, rh, rpx) = decode_png(&test_dir.join("reference.png"));
        assert_eq!((rw, rh), (3, 2));
        assert_eq!(rpx, reference.rgba);

        let (dw, dh, dpx) = decode_png(&test_dir.join("diff.png"));
        assert_eq!((dw, dh), (3, 2));
        // Pixel (1, 1) is index 4: R diff 5*16=80, G diff 0, B diff 20*16=320->255, A=255
        assert_eq!(&dpx[0..4], &[0, 0, 0, 255]);
        assert_eq!(&dpx[16..20], &[80, 0, 255, 255]);

        let read_metrics: serde_json::Value =
            serde_json::from_slice(&std::fs::read(test_dir.join("metrics.json")).unwrap()).unwrap();
        assert_eq!(read_metrics, metrics);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn save_png_creates_parent_dir_and_writes_valid_png() {
        let root =
            std::env::temp_dir().join(format!("tema-e2e-save-png-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        let frame = solid_frame(2, 2, [12, 34, 56, 255]);
        let path = root.join("nested").join("frame.png");
        save_png(&path, &frame).unwrap();

        let (w, h, px) = decode_png(&path);
        assert_eq!((w, h), (2, 2));
        assert_eq!(px, frame.rgba);

        let _ = std::fs::remove_dir_all(&root);
    }
}
