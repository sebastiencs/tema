use std::{
    env,
    ffi::OsStr,
    fs::{self, DirBuilder, OpenOptions},
    io::{self, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use {
    image::imageops::FilterType,
    nix::{
        errno::Errno,
        fcntl::{fcntl, FcntlArg, OFlag},
        poll::{poll, PollFd, PollFlags, PollTimeout},
    },
};

pub const PASSWORD_MANAGER_HINT_MIME: &str = "x-kde-passwordManagerHint";
pub const MAX_TEXT_ENTRY_BYTES: usize = 1024 * 1024; // 1 MiB
pub const MAX_IMAGE_ENTRY_BYTES: usize = 8 * 1024 * 1024; // 8 MiB
pub const PIPE_IO_TIMEOUT_MS: u64 = 500;
pub const SECRET_HINT_TIMEOUT_MS: u64 = 250;
pub const THUMBNAIL_MAX_PX: u32 = 48;

const SECRET_HINT_MAX_BYTES: usize = 64;
const PREVIEW_MAX_CHARS: usize = 160;
const DISK_MAGIC: &[u8; 8] = b"TMCLIP01";

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReadFdError {
    Timeout,
    TooLarge,
    Io(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ThumbnailRgba {
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<[u8]>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct DiskBlob {
    path: PathBuf,
    len: usize,
    content_hash: u64,
}

impl DiskBlob {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn content_hash(&self) -> u64 {
        self.content_hash
    }

    pub fn read_bytes(&self) -> io::Result<Vec<u8>> {
        std::fs::read(&self.path)
    }
}

impl Drop for DiskBlob {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ImageBacking {
    Memory(Arc<[u8]>),
    Disk(Arc<DiskBlob>),
}

impl ImageBacking {
    pub fn len(&self) -> usize {
        match self {
            Self::Memory(bytes) => bytes.len(),
            Self::Disk(blob) => blob.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClipboardPayload {
    Text {
        text: Arc<str>,
        preview: String,
    },
    Image {
        mime: String,
        backing: ImageBacking,
        width: u32,
        height: u32,
        thumbnail: Option<ThumbnailRgba>,
    },
}

impl ClipboardPayload {
    pub fn text(text: impl Into<Arc<str>>) -> Self {
        let text = text.into();
        let preview = build_text_preview(&text);
        Self::Text { text, preview }
    }

    pub fn image(
        mime: impl Into<String>,
        bytes: Arc<[u8]>,
        width: u32,
        height: u32,
        thumbnail: Option<ThumbnailRgba>,
    ) -> Self {
        Self::Image {
            mime: mime.into(),
            backing: ImageBacking::Memory(bytes),
            width,
            height,
            thumbnail,
        }
    }

    pub fn image_disk(
        mime: impl Into<String>,
        blob: Arc<DiskBlob>,
        width: u32,
        height: u32,
        thumbnail: Option<ThumbnailRgba>,
    ) -> Self {
        Self::Image {
            mime: mime.into(),
            backing: ImageBacking::Disk(blob),
            width,
            height,
            thumbnail,
        }
    }

    pub fn is_image(&self) -> bool {
        matches!(self, Self::Image { .. })
    }

    pub fn byte_len(&self) -> usize {
        match self {
            Self::Text { text, .. } => text.len(),
            Self::Image { backing, .. } => backing.len(),
        }
    }

    pub fn image_byte_len(&self) -> usize {
        match self {
            Self::Text { .. } => 0,
            Self::Image { backing, .. } => backing.len(),
        }
    }

    pub fn raw_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Text { text, .. } => Some(text.as_bytes()),
            Self::Image { backing: ImageBacking::Memory(bytes), .. } => Some(bytes),
            Self::Image { backing: ImageBacking::Disk(_), .. } => None,
        }
    }

    pub fn read_image_bytes(&self) -> io::Result<Vec<u8>> {
        match self {
            Self::Text { .. } => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "clipboard payload is text, not image",
            )),
            Self::Image { backing: ImageBacking::Memory(bytes), .. } => Ok(bytes.to_vec()),
            Self::Image { backing: ImageBacking::Disk(blob), .. } => blob.read_bytes(),
        }
    }

    pub fn image_backing(&self) -> Option<&ImageBacking> {
        match self {
            Self::Text { .. } => None,
            Self::Image { backing, .. } => Some(backing),
        }
    }

    fn kind_tag(&self) -> u8 {
        match self {
            Self::Text { .. } => 0,
            Self::Image { .. } => 1,
        }
    }
}

#[derive(Clone, Debug)]
pub enum ClipboardWorkerEvent {
    HintResult { offer_id: u32, is_secret: bool },
    PayloadReady { offer_id: u32, payload: ClipboardPayload },
}

#[derive(Clone, Debug)]
pub struct ClipboardEntry {
    pub id: u64,
    pub content_hash: u64, // FNV-1a 64-bit + len
    pub pinned: bool,
    pub copied_at_unix: u64,
    pub payload: ClipboardPayload,
}

pub struct ClipboardHistory {
    entries: Vec<ClipboardEntry>,
    max_items: usize,
    max_image_bytes: usize,
    next_id: u64,
    cache_dir: Option<PathBuf>,
}

impl Default for ClipboardHistory {
    fn default() -> Self {
        Self::new(100, 32 * 1024 * 1024)
    }
}

impl ClipboardHistory {
    pub fn new(max_items: usize, max_image_bytes: usize) -> Self {
        Self {
            entries: Vec::new(),
            max_items: max_items.max(1),
            max_image_bytes,
            next_id: 1,
            cache_dir: None,
        }
    }

    pub fn with_image_cache_dir(mut self, dir: Option<PathBuf>) -> Self {
        if let Some(ref cache_dir) = dir {
            cleanup_stale_cache_files(cache_dir, &self.entries);
        }
        self.cache_dir = dir;
        self
    }

    pub fn entries(&self) -> &[ClipboardEntry] {
        &self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, id: u64) -> Option<&ClipboardEntry> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    pub fn total_image_bytes(&self) -> usize {
        self.entries
            .iter()
            .map(|entry| entry.payload.image_byte_len())
            .sum()
    }

    pub fn set_limits(&mut self, max_items: usize, max_image_bytes: usize) {
        self.max_items = max_items.max(1);
        self.max_image_bytes = max_image_bytes;
        self.enforce_limits(false);
    }

    pub fn replace_entries(&mut self, mut entries: Vec<ClipboardEntry>) {
        if let Some(cache_dir) = self.cache_dir.as_deref() {
            for entry in &mut entries {
                spool_payload_to_cache_in_place(cache_dir, &mut entry.payload);
            }
        }
        let max_existing_id = entries.iter().map(|entry| entry.id).max().unwrap_or(0);
        self.entries = entries;
        self.next_id = max_existing_id.saturating_add(1).max(1);
        self.enforce_limits(false);
    }

    /// Inserts a new entry at the top of history and enforces `max_items` and `max_image_bytes`.
    /// Returns `None` if an image payload cannot fit within `max_image_bytes` alongside pinned images.
    pub fn insert(&mut self, mut payload: ClipboardPayload, copied_at_unix: u64) -> Option<u64> {
        if !self.can_fit_image(&payload) {
            return None;
        }

        if let Some(cache_dir) = self.cache_dir.as_deref() {
            spool_payload_to_cache_in_place(cache_dir, &mut payload);
        }

        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let content_hash = compute_content_hash(&payload);

        self.entries
            .insert(0, ClipboardEntry { id, content_hash, pinned: false, copied_at_unix, payload });
        self.enforce_limits(true);
        Some(id)
    }

    /// Deduplicates by `(content_hash, payload len/kind)` and promotes any existing match to the
    /// top while preserving its `pinned` flag and existing `Arc` payload; otherwise inserts anew.
    pub fn promote_or_insert(
        &mut self,
        payload: ClipboardPayload,
        copied_at_unix: u64,
    ) -> Option<u64> {
        let hash = compute_content_hash(&payload);
        let kind = payload.kind_tag();
        let len = payload.byte_len();

        if let Some(idx) = self.entries.iter().position(|entry| {
            entry.content_hash == hash
                && entry.payload.kind_tag() == kind
                && entry.payload.byte_len() == len
                && payloads_bytes_equal(&entry.payload, &payload)
        }) {
            let mut existing = self.entries.remove(idx);
            existing.copied_at_unix = copied_at_unix;
            let id = existing.id;
            self.entries.insert(0, existing);
            self.enforce_limits(true);
            return Some(id);
        }

        self.insert(payload, copied_at_unix)
    }

    pub fn toggle_pin(&mut self, id: u64) -> Option<bool> {
        let entry = self.entries.iter_mut().find(|entry| entry.id == id)?;
        entry.pinned = !entry.pinned;
        Some(entry.pinned)
    }

    pub fn delete(&mut self, id: u64) -> bool {
        let Some(idx) = self.entries.iter().position(|entry| entry.id == id) else {
            return false;
        };
        self.entries.remove(idx);
        true
    }

    pub fn clear_unpinned(&mut self) {
        self.entries.retain(|entry| entry.pinned);
    }

    pub fn clear_all(&mut self) {
        self.entries.clear();
    }

    pub fn filter(&self, query: &str) -> Vec<&ClipboardEntry> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return self.entries.iter().collect();
        }

        self.entries
            .iter()
            .filter(|entry| match &entry.payload {
                ClipboardPayload::Text { text, .. } => text.to_lowercase().contains(&q),
                ClipboardPayload::Image { mime, width, height, .. } => {
                    mime.to_lowercase().contains(&q) || format!("{width}x{height}").contains(&q)
                }
            })
            .collect()
    }

    fn can_fit_image(&self, payload: &ClipboardPayload) -> bool {
        let new_bytes = payload.image_byte_len();
        if new_bytes == 0 {
            return true;
        }
        if new_bytes > self.max_image_bytes {
            return false;
        }
        let pinned_bytes: usize = self
            .entries
            .iter()
            .filter(|entry| entry.pinned)
            .map(|entry| entry.payload.image_byte_len())
            .sum();
        new_bytes.saturating_add(pinned_bytes) <= self.max_image_bytes
    }

    fn enforce_limits(&mut self, protect_newest: bool) {
        let min_idx = usize::from(protect_newest);

        while self.total_image_bytes() > self.max_image_bytes {
            let candidate = (min_idx..self.entries.len())
                .rev()
                .find(|&idx| !self.entries[idx].pinned && self.entries[idx].payload.is_image())
                .or_else(|| {
                    self.entries
                        .iter()
                        .rposition(|entry| !entry.pinned && entry.payload.is_image())
                });
            let Some(idx) = candidate else {
                break;
            };
            self.entries.remove(idx);
        }

        while self.entries.len() > self.max_items {
            let Some(idx) = (min_idx..self.entries.len())
                .rev()
                .find(|&idx| !self.entries[idx].pinned)
            else {
                break;
            };
            self.entries.remove(idx);
        }
    }
}

pub fn build_text_preview(text: &str) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut prev_space = true;
    let mut truncated = false;

    for ch in text.chars() {
        let normalized = if ch.is_whitespace() { ' ' } else { ch };
        if normalized == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }

        if count >= PREVIEW_MAX_CHARS {
            truncated = true;
            break;
        }
        out.push(normalized);
        count += 1;
    }

    if out.ends_with(' ') {
        out.pop();
    }
    if truncated {
        out.push('…');
    }
    out
}

pub fn default_image_cache_dir() -> Option<PathBuf> {
    default_image_cache_dir_from(
        env::var_os("XDG_CACHE_HOME").as_deref(),
        env::var_os("HOME").as_deref(),
    )
}

fn default_image_cache_dir_from(
    xdg_cache_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(cache_home) = xdg_cache_home.filter(|v| !v.is_empty()) {
        return Some(
            PathBuf::from(cache_home)
                .join("tema-shell")
                .join("clipboard"),
        );
    }
    if let Some(home_dir) = home.filter(|v| !v.is_empty()) {
        return Some(
            PathBuf::from(home_dir)
                .join(".cache")
                .join("tema-shell")
                .join("clipboard"),
        );
    }
    None
}

pub fn spool_bytes_to_cache(cache_dir: &Path, bytes: &[u8]) -> io::Result<Arc<DiskBlob>> {
    let mut dir_builder = DirBuilder::new();
    dir_builder.recursive(true).mode(0o700);
    dir_builder.create(cache_dir)?;
    fs::set_permissions(cache_dir, fs::Permissions::from_mode(0o700))?;

    let content_hash = compute_fnv_hash(1, bytes);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let path = cache_dir.join(format!("img-{pid}-{seq}.bin"));

    let write_res = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(bytes)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&path);
        return Err(err);
    }

    Ok(Arc::new(DiskBlob { path, len: bytes.len(), content_hash }))
}

fn spool_payload_to_cache_in_place(cache_dir: &Path, payload: &mut ClipboardPayload) {
    if let ClipboardPayload::Image { backing, .. } = payload {
        if let ImageBacking::Memory(bytes) = backing {
            match spool_bytes_to_cache(cache_dir, bytes) {
                Ok(blob) => *backing = ImageBacking::Disk(blob),
                Err(err) => log::warn!(
                    "failed to spool clipboard image to {}: {err}; keeping in memory",
                    cache_dir.display()
                ),
            }
        }
    }
}

fn cleanup_stale_cache_files(cache_dir: &Path, active_entries: &[ClipboardEntry]) {
    let Ok(read_dir) = fs::read_dir(cache_dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("img-") || !name_str.ends_with(".bin") {
            continue;
        }
        let path = entry.path();
        let in_use = active_entries.iter().any(|e| {
            matches!(
                e.payload.image_backing(),
                Some(ImageBacking::Disk(blob)) if blob.path() == path
            )
        });
        if !in_use {
            let _ = fs::remove_file(path);
        }
    }
}

fn payloads_bytes_equal(a: &ClipboardPayload, b: &ClipboardPayload) -> bool {
    match (a.raw_bytes(), b.raw_bytes()) {
        (Some(ab), Some(bb)) => ab == bb,
        _ => {
            if let (Some(ImageBacking::Disk(ba)), Some(ImageBacking::Disk(bb))) =
                (a.image_backing(), b.image_backing())
            {
                if Arc::ptr_eq(ba, bb) {
                    return true;
                }
            }
            match (a.raw_bytes(), b.raw_bytes()) {
                (Some(ab), None) => b.read_image_bytes().is_ok_and(|db| db.as_slice() == ab),
                (None, Some(bb)) => a.read_image_bytes().is_ok_and(|da| da.as_slice() == bb),
                (None, None) => matches!(
                    (a.read_image_bytes(), b.read_image_bytes()),
                    (Ok(da), Ok(db)) if da == db
                ),
                (Some(_), Some(_)) => unreachable!(),
            }
        }
    }
}

fn compute_fnv_hash(kind_tag: u8, bytes: &[u8]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

    let mut hash = FNV_OFFSET;
    let mut feed = |slice: &[u8]| {
        for &b in slice {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
    };

    feed(&[kind_tag]);
    feed(&(bytes.len() as u64).to_le_bytes());
    feed(bytes);
    hash
}

pub fn compute_content_hash(payload: &ClipboardPayload) -> u64 {
    match payload {
        ClipboardPayload::Text { text, .. } => compute_fnv_hash(0, text.as_bytes()),
        ClipboardPayload::Image { backing: ImageBacking::Memory(bytes), .. } => {
            compute_fnv_hash(1, bytes)
        }
        ClipboardPayload::Image { backing: ImageBacking::Disk(blob), .. } => blob.content_hash(),
    }
}

fn set_nonblocking(fd: &OwnedFd) -> Result<(), String> {
    let raw = fcntl(fd, FcntlArg::F_GETFL).map_err(|err| err.to_string())?;
    let flags = OFlag::from_bits_truncate(raw) | OFlag::O_NONBLOCK;
    fcntl(fd, FcntlArg::F_SETFL(flags)).map_err(|err| err.to_string())?;
    Ok(())
}

/// Reads all bytes from `fd` with `O_NONBLOCK` + `poll()` bounded by `max_bytes` and `timeout_ms`.
pub fn read_fd_bounded(
    fd: OwnedFd,
    max_bytes: usize,
    timeout_ms: u64,
) -> Result<Vec<u8>, ReadFdError> {
    set_nonblocking(&fd).map_err(ReadFdError::Io)?;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];

    loop {
        loop {
            let remaining_cap = max_bytes.saturating_sub(buf.len()).saturating_add(1);
            let read_len = chunk.len().min(remaining_cap);
            match nix::unistd::read(&fd, &mut chunk[..read_len]) {
                Ok(0) => return Ok(buf),
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.len() > max_bytes {
                        return Err(ReadFdError::TooLarge);
                    }
                }
                Err(Errno::EINTR) => continue,
                Err(Errno::EAGAIN) => break,
                Err(err) => return Err(ReadFdError::Io(err.to_string())),
            }
        }

        let now = Instant::now();
        if now >= deadline {
            return Err(ReadFdError::Timeout);
        }
        let rem_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .min(u16::MAX as u128) as u16;
        let timeout = PollTimeout::from(rem_ms.max(1));
        let mut pfd = [PollFd::new(fd.as_fd(), PollFlags::POLLIN)];
        match poll(&mut pfd, timeout) {
            Ok(0) => return Err(ReadFdError::Timeout),
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(err) => return Err(ReadFdError::Io(err.to_string())),
        }
    }
}

/// Fail-closed `x-kde-passwordManagerHint` reader: returns `true` if content equals `"secret"`
/// OR if reading times out, exceeds bounds, is invalid UTF-8, or fails with an I/O error.
pub fn is_secret_hint_fail_closed(fd: OwnedFd) -> bool {
    match read_fd_bounded(fd, SECRET_HINT_MAX_BYTES, SECRET_HINT_TIMEOUT_MS) {
        Ok(bytes) => match std::str::from_utf8(&bytes) {
            Ok(text) => {
                text.trim_matches(|ch: char| ch == '\0' || ch.is_ascii_whitespace()) == "secret"
            }
            Err(_) => true,
        },
        Err(_) => true,
    }
}

/// Decodes PNG/JPEG/WebP image dimensions and produces an aspect-preserving RGBA thumbnail
/// bounded to `<= THUMBNAIL_MAX_PX` on both axes.
pub fn decode_image_and_thumbnail(bytes: &[u8]) -> Option<(u32, u32, Option<ThumbnailRgba>)> {
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_ENTRY_BYTES {
        return None;
    }

    let img = image::load_from_memory(bytes).ok()?;
    let (src_w, src_h) = (img.width(), img.height());
    if src_w == 0 || src_h == 0 {
        return None;
    }

    let thumb_img = if src_w <= THUMBNAIL_MAX_PX && src_h <= THUMBNAIL_MAX_PX {
        img
    } else {
        img.resize(THUMBNAIL_MAX_PX, THUMBNAIL_MAX_PX, FilterType::Triangle)
    };
    let rgba = thumb_img.to_rgba8();
    let (thumb_w, thumb_h) = rgba.dimensions();
    let thumbnail = if thumb_w > 0 && thumb_h > 0 {
        Some(ThumbnailRgba {
            width: thumb_w,
            height: thumb_h,
            rgba: Arc::from(rgba.into_raw()),
        })
    } else {
        None
    };

    Some((src_w, src_h, thumbnail))
}

/// Writes `bytes` (`Arc<[u8]>`) to `fd` on a background thread with `O_NONBLOCK` + `poll()`
/// timeouts, ignoring `EPIPE` and performing zero payload copies.
pub fn spawn_serve_bytes(fd: OwnedFd, bytes: Arc<[u8]>) {
    spawn_serve_buf(fd, bytes);
}

/// Reads a disk-backed clipboard blob on the background `"clipboard-serve"` thread (keeping the
/// `Arc<DiskBlob>` alive until reading completes so eviction/deletion cannot unlink it out from
/// under an in-flight paste) and streams it to `fd`.
pub fn spawn_serve_file(fd: OwnedFd, blob: Arc<DiskBlob>) {
    let _ = std::thread::Builder::new()
        .name("clipboard-serve".to_string())
        .spawn(move || {
            let Ok(bytes) = blob.read_bytes() else {
                return;
            };
            drop(blob);
            serve_slice_sync(fd, &bytes);
        });
}

/// Serves an image payload from either memory or its spooled cache file on `"clipboard-serve"`.
pub fn spawn_serve_image(fd: OwnedFd, backing: &ImageBacking) {
    match backing {
        ImageBacking::Memory(bytes) => spawn_serve_bytes(fd, Arc::clone(bytes)),
        ImageBacking::Disk(blob) => spawn_serve_file(fd, Arc::clone(blob)),
    }
}

/// Zero-copy background pipe writer for `Arc<str>` text entries.
pub fn spawn_serve_text(fd: OwnedFd, text: Arc<str>) {
    struct ArcStrBytes(Arc<str>);
    impl AsRef<[u8]> for ArcStrBytes {
        fn as_ref(&self) -> &[u8] {
            self.0.as_bytes()
        }
    }
    spawn_serve_buf(fd, ArcStrBytes(text));
}

fn spawn_serve_buf<B: AsRef<[u8]> + Send + Sync + 'static>(fd: OwnedFd, buf: B) {
    let _ = std::thread::Builder::new()
        .name("clipboard-serve".to_string())
        .spawn(move || serve_slice_sync(fd, buf.as_ref()));
}

fn serve_slice_sync(fd: OwnedFd, data: &[u8]) {
    if set_nonblocking(&fd).is_err() {
        return;
    }

    let mut offset = 0usize;
    let mut deadline = Instant::now() + Duration::from_millis(PIPE_IO_TIMEOUT_MS);

    while offset < data.len() {
        match nix::unistd::write(&fd, &data[offset..]) {
            Ok(0) => break,
            Ok(n) => {
                offset += n;
                deadline = Instant::now() + Duration::from_millis(PIPE_IO_TIMEOUT_MS);
                continue;
            }
            Err(Errno::EINTR) => continue,
            Err(Errno::EAGAIN) => {}
            Err(Errno::EPIPE) => break,
            Err(_) => break,
        }

        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let rem_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .min(u16::MAX as u128) as u16;
        let mut pfd = [PollFd::new(fd.as_fd(), PollFlags::POLLOUT)];
        match poll(&mut pfd, PollTimeout::from(rem_ms.max(1))) {
            Ok(0) => break,
            Ok(_) => {
                if let Some(revents) = pfd[0].revents() {
                    if revents
                        .intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL)
                    {
                        break;
                    }
                }
            }
            Err(Errno::EINTR) => continue,
            Err(_) => break,
        }
    }
}

pub fn default_history_path() -> PathBuf {
    default_history_path_from(
        env::var_os("XDG_DATA_HOME").as_deref(),
        env::var_os("HOME").as_deref(),
    )
}

fn default_history_path_from(xdg_data_home: Option<&OsStr>, home: Option<&OsStr>) -> PathBuf {
    if let Some(data_home) = xdg_data_home.filter(|v| !v.is_empty()) {
        return PathBuf::from(data_home)
            .join("tema-shell")
            .join("clipboard.bin");
    }
    if let Some(home_dir) = home.filter(|v| !v.is_empty()) {
        return PathBuf::from(home_dir)
            .join(".local")
            .join("share")
            .join("tema-shell")
            .join("clipboard.bin");
    }
    PathBuf::from("/tmp/tema-shell-clipboard.bin")
}

/// Atomically persists `history` to `path` with `0600` file permissions.
pub fn save_to_disk(path: &Path, history: &ClipboardHistory) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create dir {}: {err}", parent.display()))?;
    }

    let encoded = encode_history(history.entries())?;

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_name = format!(".clipboard.{pid}.{seq}.tmp");
    let tmp_path = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    };

    let write_res = (|| -> Result<(), String> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)
            .map_err(|err| format!("failed to create temp file {}: {err}", tmp_path.display()))?;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| {
                format!("failed to set 0600 permissions on {}: {err}", tmp_path.display())
            })?;
        file.write_all(&encoded)
            .map_err(|err| format!("failed to write {}: {err}", tmp_path.display()))?;
        file.sync_all()
            .map_err(|err| format!("failed to sync {}: {err}", tmp_path.display()))?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed to rename {} to {}: {err}",
            tmp_path.display(),
            path.display()
        ));
    }

    Ok(())
}

pub fn load_from_disk(path: &Path) -> Result<Vec<ClipboardEntry>, String> {
    let bytes =
        fs::read(path).map_err(|err| format!("failed to read {}: {err}", path.display()))?;
    decode_history(&bytes)
}

fn encode_history(entries: &[ClipboardEntry]) -> Result<Vec<u8>, String> {
    let count = u32::try_from(entries.len())
        .map_err(|_| "too many clipboard entries to serialize".to_string())?;
    let mut out = Vec::new();
    out.extend_from_slice(DISK_MAGIC);
    out.extend_from_slice(&count.to_le_bytes());

    for entry in entries {
        out.extend_from_slice(&entry.id.to_le_bytes());
        out.extend_from_slice(&entry.content_hash.to_le_bytes());
        out.push(u8::from(entry.pinned));
        out.extend_from_slice(&entry.copied_at_unix.to_le_bytes());
        match &entry.payload {
            ClipboardPayload::Text { text, .. } => {
                out.push(0);
                let len = u32::try_from(text.len())
                    .map_err(|_| "clipboard text entry exceeds u32 length".to_string())?;
                out.extend_from_slice(&len.to_le_bytes());
                out.extend_from_slice(text.as_bytes());
            }
            ClipboardPayload::Image { mime, backing: _, width, height, thumbnail } => {
                let bytes = entry.payload.read_image_bytes().map_err(|err| {
                    format!("failed to read clipboard image payload for persistence: {err}")
                })?;
                out.push(1);
                let mime_len = u32::try_from(mime.len())
                    .map_err(|_| "clipboard image mime exceeds u32 length".to_string())?;
                out.extend_from_slice(&mime_len.to_le_bytes());
                out.extend_from_slice(mime.as_bytes());
                out.extend_from_slice(&width.to_le_bytes());
                out.extend_from_slice(&height.to_le_bytes());
                let bytes_len = u32::try_from(bytes.len())
                    .map_err(|_| "clipboard image entry exceeds u32 length".to_string())?;
                out.extend_from_slice(&bytes_len.to_le_bytes());
                out.extend_from_slice(&bytes);
                match thumbnail {
                    Some(thumb) => {
                        out.push(1);
                        out.extend_from_slice(&thumb.width.to_le_bytes());
                        out.extend_from_slice(&thumb.height.to_le_bytes());
                        let rgba_len = u32::try_from(thumb.rgba.len())
                            .map_err(|_| "clipboard thumbnail exceeds u32 length".to_string())?;
                        out.extend_from_slice(&rgba_len.to_le_bytes());
                        out.extend_from_slice(&thumb.rgba);
                    }
                    None => out.push(0),
                }
            }
        }
    }

    Ok(out)
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|&e| e <= self.data.len())
            .ok_or_else(|| "unexpected EOF in clipboard history file".to_string())?;
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, String> {
        let bytes: [u8; 4] = self.take(4)?.try_into().expect("4 bytes");
        Ok(u32::from_le_bytes(bytes))
    }

    fn u64(&mut self) -> Result<u64, String> {
        let bytes: [u8; 8] = self.take(8)?.try_into().expect("8 bytes");
        Ok(u64::from_le_bytes(bytes))
    }
}

fn decode_history(bytes: &[u8]) -> Result<Vec<ClipboardEntry>, String> {
    let mut cur = Cursor { data: bytes, pos: 0 };
    let magic = cur.take(DISK_MAGIC.len())?;
    if magic != DISK_MAGIC {
        return Err("invalid clipboard history magic header".to_string());
    }

    let count = cur.u32()? as usize;
    if count > 10_000 {
        return Err(format!("clipboard history entry count {count} exceeds maximum"));
    }

    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let id = cur.u64()?;
        let _stored_hash = cur.u64()?;
        let pinned = cur.u8()? != 0;
        let copied_at_unix = cur.u64()?;
        let kind = cur.u8()?;

        let payload = match kind {
            0 => {
                let len = cur.u32()? as usize;
                if len > MAX_TEXT_ENTRY_BYTES {
                    return Err(format!("persisted text entry length {len} exceeds maximum"));
                }
                let raw = cur.take(len)?;
                let text_str = std::str::from_utf8(raw)
                    .map_err(|_| "invalid UTF-8 in persisted clipboard text".to_string())?;
                ClipboardPayload::text(text_str)
            }
            1 => {
                let mime_len = cur.u32()? as usize;
                if mime_len == 0 || mime_len > 256 {
                    return Err(format!("invalid persisted image MIME length {mime_len}"));
                }
                let mime = std::str::from_utf8(cur.take(mime_len)?)
                    .map_err(|_| "invalid UTF-8 in persisted image MIME".to_string())?
                    .to_string();
                let width = cur.u32()?;
                let height = cur.u32()?;
                let bytes_len = cur.u32()? as usize;
                if bytes_len > MAX_IMAGE_ENTRY_BYTES {
                    return Err(format!(
                        "persisted image entry length {bytes_len} exceeds maximum"
                    ));
                }
                let img_bytes: Arc<[u8]> = Arc::from(cur.take(bytes_len)?);
                let has_thumb = cur.u8()? != 0;
                let thumbnail = if has_thumb {
                    let tw = cur.u32()?;
                    let th = cur.u32()?;
                    let rgba_len = cur.u32()? as usize;
                    let expected_rgba = tw
                        .checked_mul(th)
                        .and_then(|px| px.checked_mul(4))
                        .ok_or_else(|| "thumbnail dimensions overflow".to_string())?
                        as usize;
                    if tw == 0
                        || th == 0
                        || tw > THUMBNAIL_MAX_PX
                        || th > THUMBNAIL_MAX_PX
                        || rgba_len != expected_rgba
                    {
                        return Err("invalid persisted thumbnail dimensions".to_string());
                    }
                    let rgba = Arc::from(cur.take(rgba_len)?);
                    Some(ThumbnailRgba { width: tw, height: th, rgba })
                } else {
                    None
                };
                ClipboardPayload::image(mime, img_bytes, width, height, thumbnail)
            }
            other => return Err(format!("unknown persisted clipboard entry kind {other}")),
        };

        let content_hash = compute_content_hash(&payload);
        entries.push(ClipboardEntry { id, content_hash, pinned, copied_at_unix, payload });
    }

    if cur.pos != cur.data.len() {
        return Err("trailing bytes in clipboard history file".to_string());
    }

    Ok(entries)
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        std::io::{Cursor as IoCursor, Read},
    };

    fn make_pipe() -> (OwnedFd, OwnedFd) {
        let mut fds = [0i32; 2];
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
        assert_eq!(rc, 0, "pipe2 failed");
        use std::os::fd::FromRawFd;
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    fn unique_temp_dir(label: &str) -> PathBuf {
        static TEST_SEQ: AtomicU64 = AtomicU64::new(0);
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir()
            .join(format!("tema-shell-clipboard-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn make_test_png(width: u32, height: u32) -> Vec<u8> {
        let img =
            image::RgbaImage::from_pixel(width, height, image::Rgba([0x33, 0x77, 0xCC, 0xFF]));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut IoCursor::new(&mut out), image::ImageFormat::Png)
            .expect("encode png");
        out
    }

    #[test]
    fn history_deduplicates_promotes_and_evicts_unpinned_only() {
        let mut history = ClipboardHistory::new(3, 1024 * 1024);

        let id_a = history
            .promote_or_insert(ClipboardPayload::text("alpha"), 10)
            .unwrap();
        let id_b = history
            .promote_or_insert(ClipboardPayload::text("beta"), 20)
            .unwrap();
        let id_c = history
            .promote_or_insert(ClipboardPayload::text("gamma"), 30)
            .unwrap();
        assert_eq!(history.len(), 3);
        assert_eq!(
            history.entries().iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![id_c, id_b, id_a]
        );

        // Pin oldest entry (`alpha`).
        assert_eq!(history.toggle_pin(id_a), Some(true));

        // Re-copying `beta` deduplicates and promotes to top without allocating a new ID.
        let promoted_b = history
            .promote_or_insert(ClipboardPayload::text("beta"), 40)
            .unwrap();
        assert_eq!(promoted_b, id_b);
        assert_eq!(history.len(), 3);
        assert_eq!(
            history.entries().iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![id_b, id_c, id_a]
        );

        // Re-copying pinned `alpha` preserves `pinned == true` and promotes it.
        let promoted_a = history
            .promote_or_insert(ClipboardPayload::text("alpha"), 50)
            .unwrap();
        assert_eq!(promoted_a, id_a);
        assert!(history.get(id_a).unwrap().pinned);
        assert_eq!(
            history.entries().iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![id_a, id_b, id_c]
        );

        // Inserting `delta` exceeds max_items=3; oldest unpinned (`gamma`) is evicted, not `alpha`.
        let id_d = history
            .promote_or_insert(ClipboardPayload::text("delta"), 60)
            .unwrap();
        assert_eq!(history.len(), 3);
        assert!(history.get(id_c).is_none());
        assert!(history.get(id_a).is_some());

        // Inserting `epsilon` exceeds max_items=3; oldest unpinned (`beta`) is evicted, `alpha` survives.
        let id_e = history
            .promote_or_insert(ClipboardPayload::text("epsilon"), 70)
            .unwrap();
        assert_eq!(
            history.entries().iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![id_e, id_d, id_a]
        );
        assert!(history.get(id_b).is_none());

        // `clear_unpinned` keeps `alpha` only.
        history.clear_unpinned();
        assert_eq!(history.entries().iter().map(|e| e.id).collect::<Vec<_>>(), vec![id_a]);

        // `delete` removes specific entry, `clear_all` wipes everything.
        assert!(history.delete(id_a));
        assert!(history.is_empty());
        history.promote_or_insert(ClipboardPayload::text("zeta"), 80);
        history.clear_all();
        assert!(history.is_empty());
    }

    #[test]
    fn history_enforces_image_byte_budget_and_filter() {
        let mut history = ClipboardHistory::new(10, 10);
        let img1 = ClipboardPayload::image("image/png", Arc::from(&[1u8; 6][..]), 10, 10, None);
        let img2 = ClipboardPayload::image("image/jpeg", Arc::from(&[2u8; 6][..]), 20, 20, None);

        let id1 = history.promote_or_insert(img1, 1).unwrap();
        assert_eq!(history.toggle_pin(id1), Some(true));

        // 6 + 6 = 12 > 10 with id1 pinned, so img2 cannot fit without evicting pinned id1.
        assert_eq!(history.promote_or_insert(img2.clone(), 2), None);
        assert_eq!(history.len(), 1);

        // Unpin id1: now img2 can evict id1 to stay within 10 bytes.
        assert_eq!(history.toggle_pin(id1), Some(false));
        let id2 = history.promote_or_insert(img2, 3).unwrap();
        assert!(history.get(id1).is_none());
        assert!(history.get(id2).is_some());
        assert_eq!(history.total_image_bytes(), 6);

        history.promote_or_insert(ClipboardPayload::text("Hello World\nLine 2"), 4);
        assert_eq!(history.filter("jpeg").len(), 1);
        assert_eq!(history.filter("20x20").len(), 1);
        assert_eq!(history.filter("hello").len(), 1);
        assert_eq!(history.filter("").len(), 2);
    }

    #[test]
    fn secret_hint_fails_closed_on_secret_and_timeout() {
        // 1. Exact `"secret"` -> true
        let (r, w) = make_pipe();
        let mut wf = fs::File::from(w);
        wf.write_all(b"secret").unwrap();
        drop(wf);
        assert!(is_secret_hint_fail_closed(r));

        // 2. Non-secret hint -> false
        let (r, w) = make_pipe();
        let mut wf = fs::File::from(w);
        wf.write_all(b"public").unwrap();
        drop(wf);
        assert!(!is_secret_hint_fail_closed(r));

        // 3. Stalled pipe (writer never writes or closes) -> timeout -> fails closed (true)
        let (r, _w_keep_open) = make_pipe();
        assert!(is_secret_hint_fail_closed(r));

        // 4. TooLarge hint -> fails closed (true)
        let (r, w) = make_pipe();
        let mut wf = fs::File::from(w);
        wf.write_all(&[b'x'; 128]).unwrap();
        drop(wf);
        assert!(is_secret_hint_fail_closed(r));
    }

    #[test]
    fn read_fd_bounded_and_spawn_serve_bytes_handle_bounds_and_epipe() {
        // TooLarge
        let (r, w) = make_pipe();
        let mut wf = fs::File::from(w);
        wf.write_all(b"0123456789").unwrap();
        drop(wf);
        assert_eq!(read_fd_bounded(r, 5, 200), Err(ReadFdError::TooLarge));

        // spawn_serve_bytes round-trip
        let (r, w) = make_pipe();
        let payload: Arc<[u8]> = Arc::from(&b"clipboard-zero-copy-payload"[..]);
        spawn_serve_bytes(w, Arc::clone(&payload));
        let mut rf = fs::File::from(r);
        let mut out = Vec::new();
        rf.read_to_end(&mut out).unwrap();
        assert_eq!(out.as_slice(), payload.as_ref());

        // spawn_serve_bytes EPIPE when reader closes immediately (must not panic)
        let (r, w) = make_pipe();
        drop(r);
        let big: Arc<[u8]> = Arc::from(vec![b'a'; 256 * 1024]);
        spawn_serve_bytes(w, big);
    }

    #[test]
    fn decode_image_and_thumbnail_scales_preserving_aspect_ratio() {
        let png = make_test_png(120, 60);
        let (w, h, thumb) = decode_image_and_thumbnail(&png).expect("valid png");
        assert_eq!((w, h), (120, 60));
        let thumb = thumb.expect("thumbnail");
        assert!(thumb.width <= THUMBNAIL_MAX_PX);
        assert!(thumb.height <= THUMBNAIL_MAX_PX);
        assert_eq!(thumb.width, 48);
        assert_eq!(thumb.height, 24);
        assert_eq!(thumb.rgba.len(), (thumb.width * thumb.height * 4) as usize);

        assert!(decode_image_and_thumbnail(b"not an image").is_none());
    }

    #[test]
    fn disk_persistence_roundtrips_with_0600_mode() {
        let dir = unique_temp_dir("persist");
        let path = dir.join("nested").join("clipboard.bin");

        let mut history = ClipboardHistory::new(20, 8 * 1024 * 1024);
        let png = make_test_png(96, 48);
        let (w, h, thumb) = decode_image_and_thumbnail(&png).unwrap();
        let img_id = history
            .promote_or_insert(
                ClipboardPayload::image("image/png", Arc::from(png), w, h, thumb),
                1_700_000_001,
            )
            .unwrap();
        let text_id = history
            .promote_or_insert(ClipboardPayload::text("hello\nworld"), 1_700_000_002)
            .unwrap();
        assert_eq!(history.toggle_pin(text_id), Some(true));

        save_to_disk(&path, &history).expect("save clipboard history");

        let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let loaded = load_from_disk(&path).expect("load clipboard history");
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].id, text_id);
        assert!(loaded[0].pinned);
        assert_eq!(loaded[0].copied_at_unix, 1_700_000_002);
        assert_eq!(loaded[0].payload, ClipboardPayload::text("hello\nworld"));

        assert_eq!(loaded[1].id, img_id);
        assert!(!loaded[1].pinned);
        match &loaded[1].payload {
            ClipboardPayload::Image { mime, width, height, thumbnail, .. } => {
                assert_eq!(mime, "image/png");
                assert_eq!((*width, *height), (96, 48));
                let t = thumbnail.as_ref().expect("thumbnail preserved");
                assert_eq!((t.width, t.height), (48, 24));
            }
            other => panic!("expected image entry, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn disk_backed_image_spools_with_0600_serves_and_unlinks_on_eviction_and_drop() {
        let dir = unique_temp_dir("disk-spool");
        let stale_file = dir.join("img-99999-0.bin");
        fs::write(&stale_file, b"stale").expect("write stale file");

        let mut history =
            ClipboardHistory::new(2, 1024 * 1024).with_image_cache_dir(Some(dir.clone()));
        assert!(!stale_file.exists(), "stale cache file must be removed on startup");

        let png1 = make_test_png(64, 32);
        let (w1, h1, thumb1) = decode_image_and_thumbnail(&png1).unwrap();
        let id1 = history
            .promote_or_insert(
                ClipboardPayload::image("image/png", Arc::from(png1.clone()), w1, h1, thumb1),
                100,
            )
            .unwrap();

        let path1 = {
            let entry1 = history.get(id1).unwrap();
            let Some(ImageBacking::Disk(blob1)) = entry1.payload.image_backing() else {
                panic!("expected disk-backed image");
            };
            assert_eq!(blob1.len(), png1.len());
            assert_eq!(blob1.content_hash(), entry1.content_hash);
            let p = blob1.path().to_path_buf();
            assert!(p.exists());
            let dir_mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            let file_mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
            p
        };

        // Re-inserting identical bytes deduplicates and promotes without creating a new entry.
        let dup_id = history
            .promote_or_insert(
                ClipboardPayload::image("image/png", Arc::from(png1.clone()), w1, h1, None),
                101,
            )
            .unwrap();
        assert_eq!(dup_id, id1);
        assert!(path1.exists());

        // `spawn_serve_image` delivers exact bytes over a pipe.
        let (r, w) = make_pipe();
        spawn_serve_image(w, history.get(id1).unwrap().payload.image_backing().unwrap());
        let mut rf = fs::File::from(r);
        let mut served = Vec::new();
        rf.read_to_end(&mut served).unwrap();
        assert_eq!(served, png1);

        // Insert two more entries (max_items = 2) so `id1` is evicted and `path1` is unlinked.
        let png2 = make_test_png(32, 32);
        let (w2, h2, thumb2) = decode_image_and_thumbnail(&png2).unwrap();
        let id2 = history
            .promote_or_insert(
                ClipboardPayload::image("image/png", Arc::from(png2), w2, h2, thumb2),
                102,
            )
            .unwrap();
        let path2 = match history.get(id2).unwrap().payload.image_backing() {
            Some(ImageBacking::Disk(blob2)) => blob2.path().to_path_buf(),
            other => panic!("expected disk backing for id2, got {other:?}"),
        };

        let _id3 = history
            .promote_or_insert(ClipboardPayload::text("evict-oldest"), 103)
            .unwrap();
        assert!(history.get(id1).is_none());
        assert!(!path1.exists(), "evicted entry file must be unlinked");
        assert!(path2.exists());

        // Delete `id2` explicitly, then insert `id4` and verify `drop(history)` unlinks it.
        assert!(history.delete(id2));
        assert!(!path2.exists(), "deleted entry file must be unlinked");

        let png3 = make_test_png(40, 20);
        let (w3, h3, thumb3) = decode_image_and_thumbnail(&png3).unwrap();
        let id4 = history
            .promote_or_insert(
                ClipboardPayload::image("image/png", Arc::from(png3), w3, h3, thumb3),
                104,
            )
            .unwrap();
        let path4 = match history.get(id4).unwrap().payload.image_backing() {
            Some(ImageBacking::Disk(blob4)) => blob4.path().to_path_buf(),
            other => panic!("expected disk backing for id4, got {other:?}"),
        };
        assert!(path4.exists());

        drop(history);
        assert!(!path4.exists(), "remaining cache files must be unlinked on drop");

        let _ = fs::remove_dir_all(&dir);
    }
}
