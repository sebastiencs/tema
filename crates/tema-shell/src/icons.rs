use std::{
    env,
    ffi::OsStr,
    path::{Path, PathBuf},
};

use {
    image::ImageReader,
    resvg::{
        tiny_skia::{Pixmap, Transform},
        usvg::{Options, Resolvers, Tree},
    },
};

const THEME_NAMES: &[&str] = &["hicolor", "Papirus-Dark", "Papirus", "Adwaita", "breeze"];
const ICON_CATEGORIES: &[&str] = &[
    "apps",
    "status",
    "panel",
    "devices",
    "actions",
    "categories",
    "emblems",
    "mimetypes",
    "places",
    "stock",
];
const STANDARD_SIZES: &[u32] = &[16, 22, 24, 32, 48, 64, 96, 128, 256, 512];

/// Decoded straight `RGBA8` icon pixel buffer ready for GPU texture upload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedIcon {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Decode an SNI `IconPixmap` (network-byte-order big-endian ARGB32) into straight `RGBA8`.
pub fn decode_argb32_pixmap(width: i32, height: i32, data: &[u8]) -> Option<DecodedIcon> {
    if width <= 0 || height <= 0 {
        return None;
    }
    let w = width as u32;
    let h = height as u32;
    let expected_len = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    if data.len() != expected_len {
        return None;
    }

    let mut rgba = Vec::with_capacity(expected_len);
    for chunk in data.chunks_exact(4) {
        let [a, r, g, b] = [chunk[0], chunk[1], chunk[2], chunk[3]];
        rgba.extend_from_slice(&[r, g, b, a]);
    }

    Some(DecodedIcon { width: w, height: h, rgba })
}

/// Rasterize raw SVG bytes into a square `target_px × target_px` straight `RGBA8` icon.
pub fn decode_svg_bytes(svg: &[u8], target_px: u32) -> Result<DecodedIcon, String> {
    if target_px == 0 {
        return Err("target_px must be greater than 0".to_string());
    }

    let tree = Tree::from_data(svg, &Options::default(), &Resolvers::default())
        .map_err(|err| format!("failed to parse SVG icon: {err}"))?;

    let svg_size = tree.size();
    let svg_w = svg_size.width();
    let svg_h = svg_size.height();
    if !svg_w.is_finite() || !svg_h.is_finite() || svg_w <= 0.0 || svg_h <= 0.0 {
        return Err(format!("invalid SVG dimensions: {svg_w}x{svg_h}"));
    }

    let mut pixmap = Pixmap::new(target_px, target_px)
        .ok_or_else(|| format!("failed to allocate {target_px}x{target_px} pixmap"))?;

    let target_f = target_px as f32;
    let scale = (target_f / svg_w).min(target_f / svg_h);
    let tx = (target_f - svg_w * scale) * 0.5;
    let ty = (target_f - svg_h * scale) * 0.5;
    let transform = Transform::from_scale(scale, scale).post_translate(tx, ty);

    resvg::render(&tree, transform, &mut pixmap.as_mut());

    let mut rgba = Vec::with_capacity((target_px as usize) * (target_px as usize) * 4);
    for pixel in pixmap.pixels() {
        let straight = pixel.demultiply();
        rgba.extend_from_slice(&[
            straight.red(),
            straight.green(),
            straight.blue(),
            straight.alpha(),
        ]);
    }

    Ok(DecodedIcon { width: target_px, height: target_px, rgba })
}

/// Resolve a freedesktop icon name or absolute path across standard icon theme directories.
pub fn find_icon_path(name: &str, size_px: u32, extra_dir: Option<&Path>) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }

    let name_path = Path::new(name);
    if name_path.is_absolute() {
        return name_path.is_file().then(|| name_path.to_path_buf());
    }

    if let Some(dir) = extra_dir {
        if let Some(found) = check_icon_file(dir, name, &["svg", "png"]) {
            return Some(found);
        }
        if let Some(found) = find_icon_in_theme_dir(dir, name, size_px) {
            return Some(found);
        }
    }

    for base_dir in xdg_icon_base_dirs() {
        for theme in THEME_NAMES {
            if let Some(found) = find_icon_in_theme_dir(&base_dir.join(theme), name, size_px) {
                return Some(found);
            }
        }
    }

    check_icon_file(Path::new("/usr/share/pixmaps"), name, &["svg", "png"])
}

/// Resolve and decode an icon name or file path into straight `RGBA8` pixels.
pub fn load_icon(name: &str, size_px: u32, extra_dir: Option<&Path>) -> Option<DecodedIcon> {
    let path = find_icon_path(name, size_px, extra_dir).or_else(|| {
        let lower = name.to_ascii_lowercase();
        (lower != name)
            .then(|| find_icon_path(&lower, size_px, extra_dir))
            .flatten()
    })?;
    let is_svg = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("svg"));

    if is_svg {
        let bytes = std::fs::read(&path).ok()?;
        return decode_svg_bytes(&bytes, size_px).ok();
    }

    let reader = ImageReader::open(&path).ok()?.with_guessed_format().ok()?;
    let image = reader.decode().ok()?;
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 {
        return None;
    }

    Some(DecodedIcon { width, height, rgba: rgba.into_raw() })
}

fn xdg_icon_base_dirs() -> Vec<PathBuf> {
    xdg_icon_base_dirs_from(
        env::var_os("XDG_DATA_HOME").as_deref(),
        env::var_os("HOME").as_deref(),
        env::var_os("XDG_DATA_DIRS").as_deref(),
    )
}

fn xdg_icon_base_dirs_from(
    xdg_data_home: Option<&OsStr>,
    home: Option<&OsStr>,
    xdg_data_dirs: Option<&OsStr>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_unique = |path: PathBuf| {
        if !dirs.contains(&path) {
            dirs.push(path);
        }
    };

    if let Some(data_home) = xdg_data_home.filter(|v| !v.is_empty()) {
        push_unique(PathBuf::from(data_home).join("icons"));
    } else if let Some(home_dir) = home.filter(|v| !v.is_empty()) {
        push_unique(PathBuf::from(home_dir).join(".local/share/icons"));
    }

    if let Some(data_dirs) = xdg_data_dirs.filter(|v| !v.is_empty()) {
        for dir in env::split_paths(data_dirs) {
            if !dir.as_os_str().is_empty() {
                push_unique(dir.join("icons"));
            }
        }
    } else {
        push_unique(PathBuf::from("/usr/local/share/icons"));
        push_unique(PathBuf::from("/usr/share/icons"));
    }

    push_unique(PathBuf::from("/usr/share/icons"));
    dirs
}

fn check_icon_file(dir: &Path, name: &str, exts: &[&str]) -> Option<PathBuf> {
    if !dir.is_dir() {
        return None;
    }
    if Path::new(name).extension().is_some() {
        let direct = dir.join(name);
        if direct.is_file() {
            return Some(direct);
        }
    }
    for ext in exts {
        let candidate = dir.join(format!("{name}.{ext}"));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn find_icon_in_theme_dir(theme_dir: &Path, name: &str, size_px: u32) -> Option<PathBuf> {
    if !theme_dir.is_dir() {
        return None;
    }

    let exact_tokens = [format!("{size_px}x{size_px}"), size_px.to_string()];
    if let Some(found) = search_size_tokens(theme_dir, &exact_tokens, name, &["svg", "png"]) {
        return Some(found);
    }

    let scalable_tokens = ["scalable".to_string()];
    if let Some(found) = search_size_tokens(theme_dir, &scalable_tokens, name, &["svg"]) {
        return Some(found);
    }

    let mut other_sizes: Vec<u32> = STANDARD_SIZES
        .iter()
        .copied()
        .filter(|&s| s != size_px)
        .collect();
    other_sizes.sort_by_key(|&s| (s.abs_diff(size_px), s < size_px));
    for s in other_sizes {
        let tokens = [format!("{s}x{s}"), s.to_string()];
        if let Some(found) = search_size_tokens(theme_dir, &tokens, name, &["svg", "png"]) {
            return Some(found);
        }
    }

    let symbolic_tokens = ["symbolic".to_string()];
    search_size_tokens(theme_dir, &symbolic_tokens, name, &["svg", "png"])
}

fn search_size_tokens(
    theme_dir: &Path,
    size_tokens: &[String],
    name: &str,
    exts: &[&str],
) -> Option<PathBuf> {
    for size_tok in size_tokens {
        for cat in ICON_CATEGORIES {
            let size_first = theme_dir.join(size_tok).join(cat);
            if let Some(found) = check_icon_file(&size_first, name, exts) {
                return Some(found);
            }
            let cat_first = theme_dir.join(cat).join(size_tok);
            if let Some(found) = check_icon_file(&cat_first, name, exts) {
                return Some(found);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use image::{ImageBuffer, Rgba};

    use super::*;

    #[test]
    fn icons_decodes_argb32_pixmap_and_renders_inline_svg() {
        // ARGB32 big-endian -> straight RGBA8
        let argb = [0x80, 0xFF, 0x22, 0x11, 0xFF, 0x00, 0xAA, 0xBB];
        let decoded = decode_argb32_pixmap(2, 1, &argb).expect("valid ARGB32 pixmap");
        assert_eq!(decoded.width, 2);
        assert_eq!(decoded.height, 1);
        assert_eq!(decoded.rgba, vec![0xFF, 0x22, 0x11, 0x80, 0x00, 0xAA, 0xBB, 0xFF]);

        // Reject invalid dimensions or length mismatches
        assert!(decode_argb32_pixmap(0, 1, &[]).is_none());
        assert!(decode_argb32_pixmap(2, -1, &argb).is_none());
        assert!(decode_argb32_pixmap(2, 2, &argb).is_none());

        // Render an inline non-square translucent SVG and verify demultiplied RGBA8 output
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10">
            <rect x="0" y="0" width="20" height="10" fill="#ff0000" fill-opacity="0.5"/>
        </svg>"##;
        let icon = decode_svg_bytes(svg, 24).expect("inline SVG should render");
        assert_eq!(icon.width, 24);
        assert_eq!(icon.height, 24);
        assert_eq!(icon.rgba.len(), 24 * 24 * 4);

        // Top row (y=0) is letterboxed transparent background -> [0, 0, 0, 0]
        assert_eq!(&icon.rgba[0..4], &[0, 0, 0, 0]);

        // Center pixel (x=12, y=12) lies inside the translucent red rect and should be demultiplied
        let center_idx = (12 * 24 + 12) * 4;
        let center = &icon.rgba[center_idx..center_idx + 4];
        assert!(center[0] >= 250, "expected demultiplied red near 255, got {}", center[0]);
        assert_eq!(center[1], 0);
        assert_eq!(center[2], 0);
        assert!((126..=129).contains(&center[3]), "expected ~50% alpha, got {}", center[3]);

        assert!(decode_svg_bytes(svg, 0).is_err());
        assert!(decode_svg_bytes(b"<not-svg", 24).is_err());

        // Verify find_icon_path + load_icon via temporary extra_dir (SVG and PNG)
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_dir = env::temp_dir().join(format!("tema-icons-test-{nanos}"));
        let themed_dir = tmp_dir.join("24x24").join("apps");
        std::fs::create_dir_all(&themed_dir).unwrap();

        let svg_path = themed_dir.join("demo-svg.svg");
        std::fs::write(&svg_path, svg).unwrap();

        let png_path = tmp_dir.join("demo-png.png");
        let img = ImageBuffer::from_pixel(4, 4, Rgba([10u8, 20, 30, 255]));
        img.save(&png_path).unwrap();

        assert_eq!(
            find_icon_path("demo-svg", 24, Some(&tmp_dir)).as_deref(),
            Some(svg_path.as_path())
        );
        assert_eq!(
            find_icon_path(png_path.to_str().unwrap(), 24, None).as_deref(),
            Some(png_path.as_path())
        );

        let loaded_svg = load_icon("demo-svg", 24, Some(&tmp_dir)).expect("load svg");
        assert_eq!((loaded_svg.width, loaded_svg.height), (24, 24));

        let loaded_png = load_icon("demo-png", 24, Some(&tmp_dir)).expect("load png");
        assert_eq!((loaded_png.width, loaded_png.height), (4, 4));
        assert_eq!(&loaded_png.rgba[0..4], &[10, 20, 30, 255]);

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn xdg_icon_base_dirs_includes_xdg_data_dirs_and_deduplicates() {
        let default_dirs = xdg_icon_base_dirs_from(None, Some(OsStr::new("/home/alice")), None);
        assert_eq!(
            default_dirs,
            vec![
                PathBuf::from("/home/alice/.local/share/icons"),
                PathBuf::from("/usr/local/share/icons"),
                PathBuf::from("/usr/share/icons"),
            ]
        );

        let custom_dirs = xdg_icon_base_dirs_from(
            Some(OsStr::new("/custom/data")),
            Some(OsStr::new("/home/alice")),
            Some(OsStr::new(
                "/custom/data:/var/lib/flatpak/exports/share::/nix/store/share:/var/lib/flatpak/exports/share",
            )),
        );
        assert_eq!(
            custom_dirs,
            vec![
                PathBuf::from("/custom/data/icons"),
                PathBuf::from("/var/lib/flatpak/exports/share/icons"),
                PathBuf::from("/nix/store/share/icons"),
                PathBuf::from("/usr/share/icons"),
            ]
        );

        // Empty XDG_DATA_DIRS falls back to defaults and empty segments don't drop /usr/share/icons.
        let empty_dirs = xdg_icon_base_dirs_from(
            Some(OsStr::new("")),
            Some(OsStr::new("/home/alice")),
            Some(OsStr::new("")),
        );
        assert_eq!(empty_dirs, default_dirs);

        let colons_only =
            xdg_icon_base_dirs_from(None, Some(OsStr::new("/home/alice")), Some(OsStr::new("::")));
        assert_eq!(
            colons_only,
            vec![
                PathBuf::from("/home/alice/.local/share/icons"),
                PathBuf::from("/usr/share/icons"),
            ]
        );
    }
}
