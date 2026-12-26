use std::{
    collections::HashMap,
    ffi::OsStr,
    fmt::Write as _,
    fs::{DirBuilder, OpenOptions},
    io::{ErrorKind, Write as _},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
    sync::Arc,
};

use zbus::OwnedVariant;

use {
    super::{
        request::{CloseCallback, PortalRegistry},
        PortalResponse, RESPONSE_CANCELLED, RESPONSE_OTHER, RESPONSE_SUCCESS,
    },
    crate::{screenshot, wayland::proto},
};

pub const DRM_FORMAT_ABGR8888: u32 = 0x3432_4241;
pub const DRM_FORMAT_XBGR8888: u32 = 0x3432_4258;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScreenshotKind {
    Fullscreen,
    Interactive,
    PickColor,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ScreenshotReply {
    Uri(String),
    Color((f64, f64, f64)),
    Cancelled,
    Error(String),
}

#[derive(Debug)]
pub enum ScreenshotWork {
    Start {
        handle: zbus::OwnedObjectPath,
        kind: ScreenshotKind,
        reply_tx: async_channel::Sender<ScreenshotReply>,
    },
    Cancel {
        handle: zbus::OwnedObjectPath,
    },
}

#[derive(Clone, Copy)]
enum ShmPixelFormat {
    Argb8888,
    Xrgb8888,
    Abgr8888,
    Xbgr8888,
}

impl ShmPixelFormat {
    fn from_u32(format: u32) -> Option<Self> {
        match format {
            proto::wl_shm::FORMAT_ARGB8888 => Some(Self::Argb8888),
            proto::wl_shm::FORMAT_XRGB8888 => Some(Self::Xrgb8888),
            DRM_FORMAT_ABGR8888 => Some(Self::Abgr8888),
            DRM_FORMAT_XBGR8888 => Some(Self::Xbgr8888),
            _ => None,
        }
    }

    #[inline]
    fn decode_rgba(self, px: &[u8; 4]) -> [u8; 4] {
        match self {
            Self::Argb8888 => {
                let b = px[0];
                let g = px[1];
                let r = px[2];
                let a = px[3];
                if a == 0 {
                    [0, 0, 0, 0]
                } else if a == 255 {
                    [r, g, b, 255]
                } else {
                    let a32 = a as u32;
                    let unpremul =
                        |c: u8| -> u8 { ((c as u32 * 255 + (a32 / 2)) / a32).min(255) as u8 };
                    [unpremul(r), unpremul(g), unpremul(b), a]
                }
            }
            Self::Xrgb8888 => [px[2], px[1], px[0], 255],
            Self::Abgr8888 => [px[0], px[1], px[2], px[3]],
            Self::Xbgr8888 => [px[0], px[1], px[2], 255],
        }
    }
}

fn validate_shm_layout(
    data: &[u8],
    stride: u32,
    width: u32,
    height: u32,
    format: u32,
) -> Option<(ShmPixelFormat, usize, usize)> {
    let fmt = ShmPixelFormat::from_u32(format)?;
    if width == 0 || height == 0 {
        return None;
    }
    let min_stride = width.checked_mul(4)?;
    if stride < min_stride {
        return None;
    }
    let stride_usize = usize::try_from(stride).ok()?;
    let row_bytes = usize::try_from(min_stride).ok()?;
    let last_row = usize::try_from(height - 1)
        .ok()?
        .checked_mul(stride_usize)?;
    let required_len = last_row.checked_add(row_bytes)?;
    if data.len() < required_len {
        return None;
    }
    Some((fmt, stride_usize, row_bytes))
}

/// Sample a single pixel `(r, g, b)` (`0..=255` sRGB, un-premultiplied for `FORMAT_ARGB8888`)
/// directly from an SHM capture buffer (`wl_shm::FORMAT_ARGB8888 = 0`, `wl_shm::FORMAT_XRGB8888 = 1`,
/// or DRM fourcc `ABGR8888`/`XBGR8888`) without copying or converting the full frame.
pub fn sample_shm_pixel_srgb(
    data: &[u8],
    stride: u32,
    width: u32,
    height: u32,
    format: u32,
    x: u32,
    y: u32,
) -> Option<(u8, u8, u8)> {
    let (fmt, stride_usize, _) = validate_shm_layout(data, stride, width, height, format)?;
    let cx = x.min(width - 1) as usize;
    let cy = y.min(height - 1) as usize;
    let off = cy
        .checked_mul(stride_usize)?
        .checked_add(cx.checked_mul(4)?)?;
    let px: &[u8; 4] = data.get(off..off + 4)?.try_into().ok()?;
    let [r, g, b, _] = fmt.decode_rgba(px);
    Some((r, g, b))
}

/// Convert an SHM capture buffer (`ARGB8888`/`XRGB8888`/`ABGR8888`/`XBGR8888`) into tight RGBA8 bytes
/// (un-premultiplying `ARGB8888` and forcing opaque alpha for `XRGB8888`/`XBGR8888`).
pub fn shm_buffer_to_rgba(
    data: &[u8],
    stride: u32,
    width: u32,
    height: u32,
    format: u32,
) -> Option<Vec<u8>> {
    let (fmt, stride_usize, row_bytes) = validate_shm_layout(data, stride, width, height, format)?;
    let out_len = usize::try_from(height).ok()?.checked_mul(row_bytes)?;
    let mut out = Vec::with_capacity(out_len);
    for y in 0..(height as usize) {
        let row_start = y * stride_usize;
        let row = &data[row_start..row_start + row_bytes];
        for px in row.as_chunks::<4>().0 {
            out.extend_from_slice(&fmt.decode_rgba(px));
        }
    }
    Some(out)
}

/// Encode a local filesystem path as a percent-encoded `file://` URI.
pub fn path_to_file_uri(path: &Path) -> String {
    let bytes = path.as_os_str().as_bytes();
    let mut uri = String::from("file://");
    if !bytes.starts_with(b"/") {
        uri.push('/');
    }
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            uri.push(b as char);
        } else {
            let _ = write!(uri, "%{b:02X}");
        }
    }
    uri
}

fn resolve_portal_screenshot_dir(
    xdg_pictures_dir: Option<&OsStr>,
    home: Option<&OsStr>,
) -> (PathBuf, bool) {
    if let Some(pictures) = xdg_pictures_dir.filter(|v| Path::new(v).is_absolute()) {
        return (PathBuf::from(pictures).join("Screenshots"), false);
    }
    if let Some(home_dir) = home.filter(|v| Path::new(v).is_absolute()) {
        return (PathBuf::from(home_dir).join("Pictures").join("Screenshots"), false);
    }
    (PathBuf::from("/tmp/tema-portal-screens"), true)
}

fn ensure_user_screenshot_dir(dir: &Path) -> Result<(), String> {
    match DirBuilder::new().recursive(true).mode(0o755).create(dir) {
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
    if perms & 0o002 != 0 {
        return Err(format!(
            "screenshot directory {} is world-writable ({:04o})",
            dir.display(),
            perms
        ));
    }
    Ok(())
}

fn write_unique_portal_png(base_path: PathBuf, png_bytes: &[u8]) -> Result<PathBuf, String> {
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
                file.write_all(png_bytes).map_err(|e| {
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

/// Resolve portal screenshot directory (`$XDG_PICTURES_DIR/Screenshots`, else `$HOME/Pictures/Screenshots`,
/// else `/tmp/tema-portal-screens` validated with `ensure_private_screenshot_dir`), create directory if missing
/// (accepting existing `0755` user directories for Pictures/`dir_override`), write `png_bytes` to a unique
/// `0600` file (`OpenOptions::create_new(true).mode(0o600)`), and return the saved path.
pub fn save_portal_screenshot_png(
    png_bytes: &[u8],
    dir_override: Option<&Path>,
) -> Result<PathBuf, String> {
    let (dir, require_private) = match dir_override {
        Some(dir) => (dir.to_path_buf(), false),
        None => resolve_portal_screenshot_dir(
            std::env::var_os("XDG_PICTURES_DIR").as_deref(),
            std::env::var_os("HOME").as_deref(),
        ),
    };

    if require_private {
        screenshot::ensure_private_screenshot_dir(&dir)?;
    } else {
        ensure_user_screenshot_dir(&dir)?;
    }

    let base_path = screenshot::build_screenshot_path(&dir);
    write_unique_portal_png(base_path, png_bytes)
}

/// Parse `interactive` boolean from `Screenshot` options vardict (defaults to `false`).
pub fn parse_interactive_option(options: &HashMap<String, OwnedVariant>) -> bool {
    options
        .get("interactive")
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false)
}

fn write_wakeup_byte(write_fd: &OwnedFd) {
    let byte = [1u8; 1];
    loop {
        let n = unsafe { libc::write(write_fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
        if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break;
    }
}

fn map_screenshot_reply(
    reply: Result<ScreenshotReply, async_channel::RecvError>,
) -> PortalResponse {
    match reply {
        Ok(ScreenshotReply::Uri(uri)) => (
            RESPONSE_SUCCESS,
            HashMap::from([("uri".to_string(), OwnedVariant::from(zbus::Str::from(uri)))]),
        ),
        Ok(ScreenshotReply::Color(rgb)) => (
            RESPONSE_SUCCESS,
            HashMap::from([(
                "color".to_string(),
                OwnedVariant::try_from(zbus::Structure::from(rgb)).expect("valid color"),
            )]),
        ),
        Ok(ScreenshotReply::Cancelled) => (RESPONSE_CANCELLED, HashMap::new()),
        Ok(ScreenshotReply::Error(err)) => {
            log::warn!("portal screenshot failed: {err}");
            (RESPONSE_OTHER, HashMap::new())
        }
        Err(_) => (RESPONSE_OTHER, HashMap::new()),
    }
}

#[derive(Clone)]
pub struct ScreenshotPortal {
    registry: PortalRegistry,
    work_tx: async_channel::Sender<ScreenshotWork>,
    wakeup_fd: Arc<OwnedFd>,
}

impl ScreenshotPortal {
    pub fn new(
        registry: PortalRegistry,
        work_tx: async_channel::Sender<ScreenshotWork>,
        wakeup_fd: Arc<OwnedFd>,
    ) -> Self {
        Self { registry, work_tx, wakeup_fd }
    }

    async fn dispatch_request(
        &self,
        conn: &zbus::Connection,
        handle: zbus::OwnedObjectPath,
        kind: ScreenshotKind,
    ) -> PortalResponse {
        let (reply_tx, reply_rx) = async_channel::bounded::<ScreenshotReply>(1);

        let cancel_tx = self.work_tx.clone();
        let cancel_wakeup = Arc::clone(&self.wakeup_fd);
        let cancel_handle = handle.clone();
        let on_close: CloseCallback = Box::new(move || {
            let _ = cancel_tx.try_send(ScreenshotWork::Cancel { handle: cancel_handle });
            write_wakeup_byte(&cancel_wakeup);
        });

        if self
            .registry
            .export_request(conn, handle.clone(), on_close)
            .await
            .is_err()
        {
            return (RESPONSE_OTHER, HashMap::new());
        }

        if self
            .work_tx
            .send(ScreenshotWork::Start { handle: handle.clone(), kind, reply_tx })
            .await
            .is_err()
        {
            self.registry.remove_request(conn, &handle).await;
            return (RESPONSE_OTHER, HashMap::new());
        }
        write_wakeup_byte(&self.wakeup_fd);

        let reply = reply_rx.recv().await;
        self.registry.remove_request(conn, &handle).await;
        map_screenshot_reply(reply)
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Screenshot")]
impl ScreenshotPortal {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        2
    }

    async fn screenshot(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        handle: zbus::OwnedObjectPath,
        _app_id: String,
        _parent_window: String,
        options: HashMap<String, OwnedVariant>,
    ) -> PortalResponse {
        let kind = if parse_interactive_option(&options) {
            ScreenshotKind::Interactive
        } else {
            ScreenshotKind::Fullscreen
        };
        self.dispatch_request(conn, handle, kind).await
    }

    async fn pick_color(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        handle: zbus::OwnedObjectPath,
        _app_id: String,
        _parent_window: String,
        _options: HashMap<String, OwnedVariant>,
    ) -> PortalResponse {
        self.dispatch_request(conn, handle, ScreenshotKind::PickColor)
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::{
        os::unix::fs::PermissionsExt,
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::*;

    #[test]
    fn sample_shm_pixel_reads_bgra_and_rgba_formats_without_copy() {
        // 2x2 with stride = 12 (4 bytes of row padding)
        // Row 0: pixel(0,0) and pixel(1,0), plus 4 padding bytes
        // Row 1: pixel(0,1) and pixel(1,1), plus 4 padding bytes
        let argb = vec![
            // (0,0): a=255, B=0x11, G=0x22, R=0x33
            0x11, 0x22, 0x33, 0xFF,
            // (1,0): premultiplied Rgba(0xFF, 0x80, 0x40, 0x80) -> BGRA [0x20, 0x40, 0x80, 0x80]
            0x20, 0x40, 0x80, 0x80, // row 0 padding
            0xDE, 0xAD, 0xBE, 0xEF, // (0,1): a=0 -> (0, 0, 0)
            0x55, 0x66, 0x77, 0x00, // (1,1): a=255, B=0x01, G=0x02, R=0x03
            0x01, 0x02, 0x03, 0xFF, // row 1 padding
            0xCA, 0xFE, 0xBA, 0xBE,
        ];

        assert_eq!(
            sample_shm_pixel_srgb(&argb, 12, 2, 2, proto::wl_shm::FORMAT_ARGB8888, 0, 0),
            Some((0x33, 0x22, 0x11))
        );
        assert_eq!(
            sample_shm_pixel_srgb(&argb, 12, 2, 2, proto::wl_shm::FORMAT_ARGB8888, 1, 0),
            Some((0xFF, 0x80, 0x40))
        );
        assert_eq!(
            sample_shm_pixel_srgb(&argb, 12, 2, 2, proto::wl_shm::FORMAT_ARGB8888, 0, 1),
            Some((0, 0, 0))
        );
        // Out-of-bounds x/y clamp to width-1 / height-1.
        assert_eq!(
            sample_shm_pixel_srgb(&argb, 12, 2, 2, proto::wl_shm::FORMAT_ARGB8888, 99, 99),
            Some((0x03, 0x02, 0x01))
        );

        // XRGB8888 reads [B, G, R, X] ignoring X.
        let xrgb = vec![0xAA, 0xBB, 0xCC, 0x00, 0x10, 0x20, 0x30, 0x77];
        assert_eq!(
            sample_shm_pixel_srgb(&xrgb, 8, 2, 1, proto::wl_shm::FORMAT_XRGB8888, 0, 0),
            Some((0xCC, 0xBB, 0xAA))
        );
        assert_eq!(
            sample_shm_pixel_srgb(&xrgb, 8, 2, 1, proto::wl_shm::FORMAT_XRGB8888, 1, 0),
            Some((0x30, 0x20, 0x10))
        );

        // ABGR8888 & XBGR8888 store [R, G, B, A/X].
        let rgba_like = vec![0x12, 0x34, 0x56, 0x78];
        assert_eq!(
            sample_shm_pixel_srgb(&rgba_like, 4, 1, 1, DRM_FORMAT_ABGR8888, 0, 0),
            Some((0x12, 0x34, 0x56))
        );
        assert_eq!(
            sample_shm_pixel_srgb(&rgba_like, 4, 1, 1, DRM_FORMAT_XBGR8888, 0, 0),
            Some((0x12, 0x34, 0x56))
        );

        // Validation guards: zero dimensions, insufficient stride, short buffer, overflow, unknown format.
        assert_eq!(sample_shm_pixel_srgb(&rgba_like, 4, 0, 1, DRM_FORMAT_ABGR8888, 0, 0), None);
        assert_eq!(sample_shm_pixel_srgb(&rgba_like, 4, 1, 0, DRM_FORMAT_ABGR8888, 0, 0), None);
        assert_eq!(sample_shm_pixel_srgb(&rgba_like, 4, 2, 1, DRM_FORMAT_ABGR8888, 0, 0), None);
        assert_eq!(
            sample_shm_pixel_srgb(&rgba_like[..3], 4, 1, 1, DRM_FORMAT_ABGR8888, 0, 0),
            None
        );
        assert_eq!(
            sample_shm_pixel_srgb(&rgba_like, u32::MAX, u32::MAX, 2, DRM_FORMAT_ABGR8888, 0, 0),
            None
        );
        assert_eq!(sample_shm_pixel_srgb(&rgba_like, 4, 1, 1, 0xDEAD_BEEF, 0, 0), None);
    }

    #[test]
    fn shm_buffer_to_rgba_converts_xrgb8888_with_opaque_alpha() {
        // 2x2 XRGB8888 with stride = 12 (padding bytes at end of row 0).
        // Last row only needs width*4 bytes (8 bytes).
        let xrgb = vec![
            0x11, 0x22, 0x33, 0x00, 0x44, 0x55, 0x66, 0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0x77, 0x88,
            0x99, 0x10, 0xAA, 0xBB, 0xCC, 0x00,
        ];
        let rgba = shm_buffer_to_rgba(&xrgb, 12, 2, 2, proto::wl_shm::FORMAT_XRGB8888)
            .expect("valid XRGB8888 buffer");
        assert_eq!(
            rgba,
            vec![
                0x33, 0x22, 0x11, 0xFF, 0x66, 0x55, 0x44, 0xFF, 0x99, 0x88, 0x77, 0xFF, 0xCC, 0xBB,
                0xAA, 0xFF,
            ]
        );

        // ARGB8888 un-premultiplication and XBGR8888 opaque alpha forcing.
        let argb = vec![0x20, 0x40, 0x80, 0x80, 0x01, 0x02, 0x03, 0x00];
        assert_eq!(
            shm_buffer_to_rgba(&argb, 8, 2, 1, proto::wl_shm::FORMAT_ARGB8888).unwrap(),
            vec![0xFF, 0x80, 0x40, 0x80, 0x00, 0x00, 0x00, 0x00]
        );
        let xbgr = vec![0x10, 0x20, 0x30, 0x05];
        assert_eq!(
            shm_buffer_to_rgba(&xbgr, 4, 1, 1, DRM_FORMAT_XBGR8888).unwrap(),
            vec![0x10, 0x20, 0x30, 0xFF]
        );
        assert_eq!(
            shm_buffer_to_rgba(&xbgr, 4, 1, 1, DRM_FORMAT_ABGR8888).unwrap(),
            vec![0x10, 0x20, 0x30, 0x05]
        );

        assert!(shm_buffer_to_rgba(&xbgr, 4, 2, 1, DRM_FORMAT_ABGR8888).is_none());
    }

    #[test]
    fn path_to_file_uri_percent_encodes_spaces_and_special_chars() {
        assert_eq!(
            path_to_file_uri(Path::new("/home/user/Pictures/tema-2026.png")),
            "file:///home/user/Pictures/tema-2026.png"
        );
        assert_eq!(
            path_to_file_uri(Path::new("/tmp/my shot #1?%20[v1]~_.png")),
            "file:///tmp/my%20shot%20%231%3F%2520%5Bv1%5D~_.png"
        );
        assert_eq!(path_to_file_uri(Path::new("/tmp/café.png")), "file:///tmp/caf%C3%A9.png");
    }

    #[test]
    fn parse_interactive_option_defaults_false_and_reads_bool() {
        let mut opts = HashMap::new();
        assert!(!parse_interactive_option(&opts));

        opts.insert("interactive".to_string(), OwnedVariant::from(true));
        assert!(parse_interactive_option(&opts));

        opts.insert("interactive".to_string(), OwnedVariant::from(false));
        assert!(!parse_interactive_option(&opts));

        opts.insert("interactive".to_string(), OwnedVariant::from(1u32));
        assert!(!parse_interactive_option(&opts));
    }

    #[test]
    fn save_portal_screenshot_png_writes_valid_file_in_temp_dir() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir()
            .join(format!("tema-portal-screenshot-test-{}-{nanos}", std::process::id()));
        let dir = root.join("Screenshots");

        let png = screenshot::encode_rgba_to_png(&[255, 0, 0, 255], 1, 1).expect("encode 1x1 PNG");
        let saved_1 = save_portal_screenshot_png(&png, Some(&dir)).expect("save first portal PNG");
        assert!(saved_1.starts_with(&dir));
        assert_eq!(std::fs::symlink_metadata(&saved_1).unwrap().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read(&saved_1).unwrap(), png);

        // Existing 0755 user directory is accepted and same-second collision allocates unique name.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let saved_2 = save_portal_screenshot_png(&png, Some(&dir)).expect("save second portal PNG");
        assert_ne!(saved_1, saved_2);
        assert_eq!(std::fs::symlink_metadata(&saved_2).unwrap().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read(&saved_2).unwrap(), png);

        // Verify directory resolution hierarchy.
        assert_eq!(
            resolve_portal_screenshot_dir(
                Some(OsStr::new("/home/u/Images")),
                Some(OsStr::new("/home/u")),
            ),
            (PathBuf::from("/home/u/Images/Screenshots"), false)
        );
        assert_eq!(
            resolve_portal_screenshot_dir(
                Some(OsStr::new("relative")),
                Some(OsStr::new("/home/u"))
            ),
            (PathBuf::from("/home/u/Pictures/Screenshots"), false)
        );
        assert_eq!(
            resolve_portal_screenshot_dir(None, None),
            (PathBuf::from("/tmp/tema-portal-screens"), true)
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn screenshot_portal_reply_mapping_and_version() {
        let (work_tx, _work_rx) = async_channel::unbounded();
        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let read_fd = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fds[0]) };
        let write_fd = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fds[1]) };
        let portal = ScreenshotPortal::new(PortalRegistry::new(), work_tx, Arc::new(write_fd));
        assert_eq!(portal.version(), 2);
        drop(read_fd);

        let (code, res) =
            map_screenshot_reply(Ok(ScreenshotReply::Uri("file:///tmp/shot.png".to_string())));
        assert_eq!(code, RESPONSE_SUCCESS);
        let uri_var: &zbus::Variant<'_> = res.get("uri").unwrap();
        assert_eq!(String::try_from(uri_var).unwrap(), "file:///tmp/shot.png");

        let (code, res) = map_screenshot_reply(Ok(ScreenshotReply::Color((0.25, 0.5, 0.75))));
        assert_eq!(code, RESPONSE_SUCCESS);
        let color_var: &zbus::Variant<'_> = res.get("color").unwrap();
        assert_eq!(color_var.value_signature().to_string(), "(ddd)");
        assert_eq!(<(f64, f64, f64)>::try_from(color_var).unwrap(), (0.25, 0.5, 0.75));

        let (code, res) = map_screenshot_reply(Ok(ScreenshotReply::Cancelled));
        assert_eq!(code, RESPONSE_CANCELLED);
        assert!(res.is_empty());

        let (code, res) = map_screenshot_reply(Ok(ScreenshotReply::Error("boom".to_string())));
        assert_eq!(code, RESPONSE_OTHER);
        assert!(res.is_empty());

        let (code, res) = map_screenshot_reply(Err(async_channel::RecvError));
        assert_eq!(code, RESPONSE_OTHER);
        assert!(res.is_empty());
    }
}
