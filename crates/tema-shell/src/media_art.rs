use std::{
    collections::{HashMap, VecDeque},
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    path::PathBuf,
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    thread::{self, JoinHandle},
};

use crate::ui::DecodedImage;

pub const MEDIA_ART_MAX_DIM: u32 = 256;
pub const MEDIA_ART_MAX_BYTES: usize = 8 * 1024 * 1024;
pub const MEDIA_ART_CACHE_CAPACITY: usize = 8;

#[derive(Clone, Debug)]
pub enum ArtEntry {
    Loading,
    Ready(DecodedImage),
    Failed,
}

#[derive(Default)]
struct CacheState {
    order: VecDeque<String>,
    entries: HashMap<String, ArtEntry>,
}

impl CacheState {
    fn touch(&mut self, url: &str) {
        if let Some(pos) = self.order.iter().position(|entry| entry == url) {
            self.order.remove(pos);
            self.order.push_back(url.to_string());
        }
    }

    fn insert(&mut self, url: String, entry: ArtEntry) {
        if self.entries.contains_key(&url) {
            self.entries.insert(url.clone(), entry);
            self.touch(&url);
            return;
        }
        while self.entries.len() >= MEDIA_ART_CACHE_CAPACITY {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
        self.order.push_back(url.clone());
        self.entries.insert(url, entry);
    }
}

struct MediaArtWorker {
    req_tx: mpsc::Sender<Option<String>>,
    thread: Option<JoinHandle<()>>,
}

pub struct MediaArtLoader {
    cache: Arc<Mutex<CacheState>>,
    worker: Mutex<Option<MediaArtWorker>>,
    wakeup_read_fd: OnceLock<OwnedFd>,
    wakeup_closed: AtomicBool,
}

impl MediaArtLoader {
    /// Create an idle album-art loader without spawning any pipes or worker threads until needed.
    pub fn start() -> Self {
        Self {
            cache: Arc::new(Mutex::new(CacheState::default())),
            worker: Mutex::new(None),
            wakeup_read_fd: OnceLock::new(),
            wakeup_closed: AtomicBool::new(false),
        }
    }

    fn ensure_worker_locked<'a>(
        &self,
        guard: &'a mut Option<MediaArtWorker>,
    ) -> Option<&'a MediaArtWorker> {
        if guard.is_none() {
            let (wakeup_read_fd, wakeup_write_fd) = match create_wakeup_pipe() {
                Ok((read_fd, write_fd)) => (Some(read_fd), Some(write_fd)),
                Err(err) => {
                    log::warn!("failed to create media art wakeup pipe: {err}");
                    (None, None)
                }
            };

            let (req_tx, req_rx) = mpsc::channel::<Option<String>>();
            let cache_bg = Arc::clone(&self.cache);
            let handle = match thread::Builder::new()
                .name("tema-media-art".to_string())
                .spawn(move || run_worker(cache_bg, wakeup_write_fd, req_rx))
            {
                Ok(handle) => handle,
                Err(err) => {
                    log::warn!("failed to spawn tema-media-art thread: {err}");
                    return None;
                }
            };

            if let Some(read_fd) = wakeup_read_fd {
                let _ = self.wakeup_read_fd.set(read_fd);
            }
            *guard = Some(MediaArtWorker { req_tx, thread: Some(handle) });
        }
        guard.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn is_started(&self) -> bool {
        self.worker
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
    }

    /// Return the read end of the wakeup pipe for registration with `poll()`.
    pub fn wakeup_fd(&self) -> Option<RawFd> {
        if self.wakeup_closed.load(Ordering::Acquire) {
            return None;
        }
        self.wakeup_read_fd.get().map(AsRawFd::as_raw_fd)
    }

    /// Drain all pending bytes from the wakeup pipe, returning `true` if any were read
    /// (matching `DbusRuntime::drain_wakeup` and `AudioRuntime::drain_wakeup`).
    pub fn drain_wakeup(&self) -> bool {
        if self.wakeup_closed.load(Ordering::Acquire) {
            return false;
        }
        let Some(fd) = self.wakeup_read_fd.get() else {
            return false;
        };
        let mut buf = [0u8; 64];
        let mut drained = false;
        loop {
            let rc = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if rc > 0 {
                drained = true;
                continue;
            }
            if rc == 0 {
                self.wakeup_closed.store(true, Ordering::Release);
                break;
            }
            let err = std::io::Error::last_os_error();
            match err.kind() {
                std::io::ErrorKind::Interrupted => continue,
                std::io::ErrorKind::WouldBlock => break,
                _ => break,
            }
        }
        drained
    }

    /// Request `url` if not already cached or in flight. Returns current cached state.
    pub fn request_and_get(&self, url: &str) -> ArtEntry {
        {
            let mut guard = match self.cache.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some(entry) = guard.entries.get(url).cloned() {
                guard.touch(url);
                return entry;
            }
            guard.insert(url.to_string(), ArtEntry::Loading);
        }

        let sent = {
            let mut guard = self.worker.lock().unwrap_or_else(|p| p.into_inner());
            self.ensure_worker_locked(&mut guard)
                .is_some_and(|worker| worker.req_tx.send(Some(url.to_string())).is_ok())
        };

        if !sent {
            let mut guard = match self.cache.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.insert(url.to_string(), ArtEntry::Failed);
            return ArtEntry::Failed;
        }

        ArtEntry::Loading
    }

    /// Return a cloned `DecodedImage` if `url` is currently cached as `Ready`.
    pub fn get_ready(&self, url: &str) -> Option<DecodedImage> {
        let mut guard = match self.cache.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        match guard.entries.get(url).cloned() {
            Some(ArtEntry::Ready(img)) => {
                guard.touch(url);
                Some(img)
            }
            _ => None,
        }
    }

    /// Stop the worker thread and wait for it to finish.
    pub fn shutdown(&mut self) {
        let mut guard = self.worker.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(mut worker) = guard.take() {
            let _ = worker.req_tx.send(None);
            if let Some(handle) = worker.thread.take() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for MediaArtLoader {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn create_wakeup_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1 as RawFd; 2];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((read_fd, write_fd))
}

fn notify_wakeup(write_fd: Option<&OwnedFd>) {
    let Some(fd) = write_fd else {
        return;
    };
    let byte = [1u8; 1];
    loop {
        let rc = unsafe { libc::write(fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
        if rc >= 0 {
            break;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        break;
    }
}

fn run_worker(
    cache: Arc<Mutex<CacheState>>,
    wakeup_write_fd: Option<OwnedFd>,
    req_rx: mpsc::Receiver<Option<String>>,
) {
    while let Ok(Some(url)) = req_rx.recv() {
        let entry =
            match fetch_art_bytes(&url).and_then(|b| decode_art_bytes(&b, MEDIA_ART_MAX_DIM)) {
                Some(img) => ArtEntry::Ready(img),
                None => ArtEntry::Failed,
            };
        {
            let mut guard = match cache.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.insert(url, entry);
        }
        notify_wakeup(wakeup_write_fd.as_ref());
    }
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Decode a `file://` URI to a local filesystem path (percent-decoding `%XX` escapes).
pub fn parse_file_url(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file://")?;
    let path_part = if rest.starts_with("localhost/") {
        // Keep the leading `/` so the resulting path remains absolute.
        &rest["localhost".len()..]
    } else if rest.starts_with('/') {
        rest
    } else {
        return None;
    };

    let raw = path_part.as_bytes();
    let mut decoded = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' {
            if i + 2 >= raw.len() {
                return None;
            }
            let hi = hex_nibble(raw[i + 1])?;
            let lo = hex_nibble(raw[i + 2])?;
            let byte = (hi << 4) | lo;
            if byte == 0 {
                return None;
            }
            decoded.push(byte);
            i += 3;
        } else {
            if raw[i] == 0 {
                return None;
            }
            decoded.push(raw[i]);
            i += 1;
        }
    }

    let path_str = String::from_utf8(decoded).ok()?;
    if path_str.is_empty() {
        return None;
    }
    Some(PathBuf::from(path_str))
}

/// Decode raw image bytes (PNG/JPEG/WebP) into a square, center-cropped **straight** RGBA8
/// [`DecodedImage`] with `width == height == min(min(src_w, src_h), max_dim)` so non-square
/// thumbnails (e.g. 16:9 YouTube art) fill square badges without stretching.
/// (`GlesRenderer::upload_rgba_texture` handles premultiplication during GPU upload.)
pub fn decode_art_bytes(bytes: &[u8], max_dim: u32) -> Option<DecodedImage> {
    if bytes.is_empty() || bytes.len() > MEDIA_ART_MAX_BYTES {
        return None;
    }

    let img = image::load_from_memory(bytes).ok()?;
    let (src_w, src_h) = (img.width(), img.height());
    if src_w == 0 || src_h == 0 {
        return None;
    }

    let target = src_w.min(src_h).min(max_dim).max(1);
    let square = if src_w == target && src_h == target {
        img
    } else {
        img.resize_to_fill(target, target, image::imageops::FilterType::Triangle)
    };

    let rgba = square.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 {
        return None;
    }

    Some(DecodedImage { width, height, rgba: rgba.into_raw() })
}

fn fetch_art_bytes(url: &str) -> Option<Vec<u8>> {
    if url.starts_with("file://") {
        let path = parse_file_url(url)?;
        let meta = std::fs::metadata(&path).ok()?;
        if !meta.is_file() || meta.len() > MEDIA_ART_MAX_BYTES as u64 {
            return None;
        }
        let bytes = std::fs::read(&path).ok()?;
        if bytes.len() > MEDIA_ART_MAX_BYTES {
            return None;
        }
        return Some(bytes);
    }

    if url.starts_with("http://") || url.starts_with("https://") {
        let output = Command::new("curl")
            .args(["-fsSL", "--max-time", "5", "--max-filesize", "8388608", "--", url])
            .output()
            .ok()?;
        if !output.status.success() || output.stdout.len() > MEDIA_ART_MAX_BYTES {
            return None;
        }
        return Some(output.stdout);
    }

    None
}

#[cfg(test)]
mod tests {
    use std::{
        io::Cursor,
        os::fd::BorrowedFd,
        time::{SystemTime, UNIX_EPOCH},
    };

    use {
        image::{ImageFormat, RgbaImage},
        nix::poll::{poll, PollFd, PollFlags, PollTimeout},
    };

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

    fn encode_png(width: u32, height: u32, pixel: [u8; 4]) -> Vec<u8> {
        let img = RgbaImage::from_pixel(width, height, image::Rgba(pixel));
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .expect("encode png");
        out
    }

    fn wait_for_wakeup(loader: &MediaArtLoader) -> bool {
        let fd = loader.wakeup_fd().expect("wakeup fd");
        let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
        let mut fds = [PollFd::new(borrowed, PollFlags::POLLIN)];
        let n = poll(&mut fds, PollTimeout::from(2000u16)).expect("poll wakeup fd");
        n > 0 && loader.drain_wakeup()
    }

    #[test]
    fn media_art_parse_file_url_decodes_percent_escapes_and_rejects_non_file() {
        assert_eq!(parse_file_url("file:///tmp/cover.png"), Some(PathBuf::from("/tmp/cover.png")));
        assert_eq!(
            parse_file_url("file://localhost/tmp/cover.png"),
            Some(PathBuf::from("/tmp/cover.png"))
        );
        assert_eq!(
            parse_file_url("file:///tmp/My%20Album%20%231/caf%C3%A9.jpg"),
            Some(PathBuf::from("/tmp/My Album #1/café.jpg"))
        );

        assert_eq!(parse_file_url("https://example.com/cover.png"), None);
        assert_eq!(parse_file_url("http://example.com/cover.png"), None);
        assert_eq!(parse_file_url("data:image/png;base64,AAAA"), None);
        assert_eq!(parse_file_url("file://remote-host/tmp/cover.png"), None);
        assert_eq!(parse_file_url("file://localhost"), None);
        assert_eq!(parse_file_url("file:///tmp/bad%ZZ.png"), None);
        assert_eq!(parse_file_url("file:///tmp/bad%2"), None);
    }

    #[test]
    fn media_art_decode_art_bytes_decodes_png_and_downscales_large_images() {
        assert!(decode_art_bytes(&[], MEDIA_ART_MAX_DIM).is_none());
        let oversized = vec![0u8; MEDIA_ART_MAX_BYTES + 1];
        assert!(decode_art_bytes(&oversized, MEDIA_ART_MAX_DIM).is_none());
        assert!(decode_art_bytes(b"not an image", MEDIA_ART_MAX_DIM).is_none());

        // Small non-square image: center-cropped to min(src_w, src_h) = 20x20.
        let small_png = encode_png(40, 20, [10, 20, 30, 128]);
        let small = decode_art_bytes(&small_png, MEDIA_ART_MAX_DIM).expect("decode small png");
        assert_eq!(small.width, 20);
        assert_eq!(small.height, 20);
        assert_eq!(small.rgba.len(), 20 * 20 * 4);
        // Straight RGBA8 preserved (alpha not premultiplied).
        assert_eq!(&small.rgba[0..4], &[10, 20, 30, 128]);

        // Large non-square image: downscaled and center-cropped to max_dim x max_dim.
        let large_png = encode_png(600, 400, [200, 100, 50, 255]);
        let large = decode_art_bytes(&large_png, MEDIA_ART_MAX_DIM).expect("decode large png");
        assert_eq!(large.width, MEDIA_ART_MAX_DIM);
        assert_eq!(large.height, MEDIA_ART_MAX_DIM);
        assert_eq!(large.rgba.len(), (MEDIA_ART_MAX_DIM * MEDIA_ART_MAX_DIM * 4) as usize);
    }

    #[test]
    fn media_art_loader_loads_file_url_async_and_memoizes_failures() {
        let dir = unique_temp_dir("media-art");
        let file_path = dir.join("cover art.png");
        let png = encode_png(32, 32, [12, 34, 56, 255]);
        std::fs::write(&file_path, png).expect("write test png");

        let encoded_path = file_path.to_string_lossy().replace(' ', "%20");
        let ok_url = format!("file://{encoded_path}");
        let missing_url = format!("file://{}/missing.png", dir.display());

        let mut loader = MediaArtLoader::start();
        assert!(!loader.drain_wakeup());
        assert!(loader.get_ready(&ok_url).is_none());

        assert!(matches!(loader.request_and_get(&ok_url), ArtEntry::Loading));
        assert!(wait_for_wakeup(&loader));
        let ready = loader.get_ready(&ok_url).expect("art should be ready");
        assert_eq!(ready.width, 32);
        assert_eq!(ready.height, 32);
        assert!(matches!(loader.request_and_get(&ok_url), ArtEntry::Ready(_)));

        // Missing file transitions to Failed and memoizes the failure.
        assert!(matches!(loader.request_and_get(&missing_url), ArtEntry::Loading));
        assert!(wait_for_wakeup(&loader));
        assert!(matches!(loader.request_and_get(&missing_url), ArtEntry::Failed));
        assert!(loader.get_ready(&missing_url).is_none());
        assert!(!loader.drain_wakeup());

        loader.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn media_art_loader_stays_unstarted_until_first_request() {
        let mut loader = MediaArtLoader::start();
        assert!(!loader.is_started());
        assert!(loader.wakeup_fd().is_none());
        assert!(!loader.drain_wakeup());
        assert!(loader.get_ready("file:///nonexistent.png").is_none());
        assert!(!loader.is_started());

        // Shutdown on an unstarted loader is a clean no-op.
        loader.shutdown();
        assert!(!loader.is_started());

        // First request lazily starts the worker and wakeup pipe.
        assert!(matches!(loader.request_and_get("unsupported://scheme"), ArtEntry::Loading));
        assert!(loader.is_started());
        assert!(loader.wakeup_fd().is_some());
        assert!(wait_for_wakeup(&loader));
        assert!(matches!(loader.request_and_get("unsupported://scheme"), ArtEntry::Failed));

        loader.shutdown();
        assert!(!loader.is_started());
    }
}
