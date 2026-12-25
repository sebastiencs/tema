use std::{
    cell::{Cell, RefCell},
    os::fd::OwnedFd,
    rc::Rc,
    sync::Arc,
};

use crate::{
    clients::Resolved,
    dmabuf::{DmaBuf, DmaBufId},
    drm::{Format, ARGB8888},
    protocol_generated::WlBufferId,
    render::ShmTextureKey,
    state::State,
    wayland_objects::wl_shm_pool::{SharedMemory, ShmReadBacking},
};

#[derive(Default)]
struct PendingTextureInvalidations {
    dmabufs: Vec<DmaBufId>,
    shms: Vec<ShmTextureKey>,
}

thread_local! {
    static PENDING_TEXTURE_INVALIDATIONS: RefCell<PendingTextureInvalidations> =
        RefCell::new(PendingTextureInvalidations::default());
}

pub(crate) fn queue_dmabuf_invalidation(id: DmaBufId) {
    let _ = PENDING_TEXTURE_INVALIDATIONS.try_with(|pending| {
        pending.borrow_mut().dmabufs.push(id);
    });
}

pub(crate) fn queue_shm_invalidation(key: ShmTextureKey) {
    let _ = PENDING_TEXTURE_INVALIDATIONS.try_with(|pending| {
        pending.borrow_mut().shms.push(key);
    });
}

pub(crate) fn take_pending_texture_invalidations() -> (Vec<DmaBufId>, Vec<ShmTextureKey>) {
    PENDING_TEXTURE_INVALIDATIONS
        .try_with(|pending| {
            let mut pending = pending.borrow_mut();
            (std::mem::take(&mut pending.dmabufs), std::mem::take(&mut pending.shms))
        })
        .unwrap_or_default()
}

/// A buffer as a surface uses it. `object` names the `wl_buffer` (identity and
/// release events) and goes stale when the client destroys it. `content` keeps
/// the pixels alive for as long as this attachment exists.
#[derive(Clone, Debug)]
pub struct AttachedBuffer {
    pub object: Resolved<WlBufferId>,
    pub content: Rc<BufferContent>,
}

impl PartialEq for AttachedBuffer {
    fn eq(&self, other: &Self) -> bool {
        self.object == other.object
    }
}

impl Eq for AttachedBuffer {}

impl AttachedBuffer {
    /// Clone the pixels from a live `wl_buffer`. `None` when that object is gone.
    pub fn resolve(state: &State, object: Resolved<WlBufferId>) -> Option<Self> {
        let content = object.try_ref(state)?.content().clone();
        Some(Self { object, content })
    }

    /// Geometry-only attachment for tests whose buffer id is not a real `wl_buffer`.
    #[cfg(test)]
    pub(crate) fn placeholder(object: Resolved<WlBufferId>, width: i32, height: i32) -> Self {
        let width = width.max(1);
        let height = height.max(1);
        let stride = width.saturating_mul(4);
        let bytes = vec![0u8; (stride as usize).saturating_mul(height as usize)];
        let mem = crate::wayland_objects::wl_shm_pool::shared_memory_from_bytes(&bytes);
        let content = BufferContent::new_shm(0, width, height, stride, ARGB8888, mem)
            .expect("placeholder buffer");
        Self { object, content }
    }
}

/// Pixels behind a `wl_buffer`, shared by the protocol object and every
/// surface state or render snapshot that shows it. Dropped, and its dma-buf
/// fds or SHM mapping released, when the last holder goes away; the
/// `wl_buffer` id itself may be long gone by then.
#[derive(Debug)]
pub struct BufferContent {
    backing: BufferBacking,
    /// `create_immed` import failure: the buffer exists, its pixels are unusable.
    import_rejected: bool,
}

impl Drop for BufferContent {
    fn drop(&mut self) {
        if let BufferBacking::Dmabuf { dmabuf, .. } = &self.backing {
            queue_dmabuf_invalidation(dmabuf.id);
        }
    }
}

#[derive(Debug, Default)]
struct UdmabufCache {
    cached: Option<ShmUdmabuf>,
    creation_impossible: bool,
}

#[derive(Debug)]
enum BufferBacking {
    Shm {
        offset: usize,
        width: usize,
        height: usize,
        stride: usize,
        format: &'static Format,
        mem: Rc<SharedMemory>,
        udmabuf_cache: RefCell<UdmabufCache>,
    },
    Dmabuf {
        dmabuf: DmaBuf,
        y_inverted: bool,
    },
    /// `wp_single_pixel_buffer_manager_v1`: one premultiplied pixel held in
    /// compositor memory as DRM `ARGB8888` bytes (`B, G, R, A`).
    SinglePixel {
        bgra: [u8; 4],
    },
}

/// Nearest 8-bit value of a channel that spans `0..=u32::MAX`.
fn unorm32_to_unorm8(value: u32) -> u8 {
    let max = u64::from(u32::MAX);
    ((u64::from(value) * 255 + max / 2) / max) as u8
}

/// Cached `/dev/udmabuf` dma-buf for a sealed `wl_shm` buffer.
#[derive(Clone, Debug)]
pub(crate) struct ShmUdmabuf {
    pub fd: Arc<OwnedFd>,
    /// Sub-page byte offset from the start of `fd` to the buffer's first pixel.
    pub offset: usize,
    /// Total byte size of the `udmabuf` dma-buf (multiple of host page size).
    pub size: usize,
    /// Set by a backend when direct linear image import fails (e.g. unaligned stride/offset),
    /// while leaving `fd` usable for discrete Vulkan `VkBuffer` DMA.
    pub zero_copy_rejected: Rc<Cell<bool>>,
}

/// Buffer-level metadata paired with its thread-safe [`ShmReadBacking`].
#[derive(Clone, Debug)]
pub(crate) struct ShmReadDesc {
    pub backing: ShmReadBacking,
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub bpp: usize,
}

/// One CPU-side sample: bytes borrowed from the buffer's SHM pool, or the
/// pixel of a single-pixel buffer.
#[derive(Debug)]
pub(crate) struct ShmSample<'a> {
    pub bytes: &'a [u8],
    pub width: i32,
    pub height: i32,
    pub stride: usize,
    pub fourcc: crate::kms::DrmFourcc,
}

#[derive(Clone, Debug)]
pub struct CursorShmBuffer {
    mem: Rc<SharedMemory>,
    offset: usize,
    width: usize,
    height: usize,
    stride: usize,
}

impl CursorShmBuffer {
    pub(crate) fn stride(&self) -> usize {
        self.stride
    }

    pub(crate) fn argb_bytes(&self) -> Vec<u8> {
        let len = self.stride.saturating_mul(self.height);
        if self.offset.saturating_add(len) > self.mem.len() {
            return Vec::new();
        }
        self.mem.bytes_at(self.offset, len).to_vec()
    }

    pub fn width(&self) -> i32 {
        self.width as i32
    }

    pub fn height(&self) -> i32 {
        self.height as i32
    }

    pub fn copy_to_drm_argb8888_cursor_bytes(
        &self,
        output_pitch: usize,
        output_height: usize,
    ) -> Vec<u8> {
        let mut dst = vec![0; output_pitch.saturating_mul(output_height)];
        let row_bytes = self.width.saturating_mul(4);
        let src = self
            .mem
            .clone()
            .slice_at(self.offset, self.stride.saturating_mul(self.height));
        let src = src.as_slice();
        for row in 0..self.height {
            let src_start = row.saturating_mul(self.stride);
            let dst_start = row.saturating_mul(output_pitch);
            let src_row = &src[src_start..src_start + row_bytes];
            let dst_row = &mut dst[dst_start..dst_start + row_bytes];
            dst_row.copy_from_slice(src_row);
        }
        dst
    }
}

#[derive(Debug)]
pub enum WlBufferError {
    InvalidParams,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IconBufferError {
    NotShm,
    Format,
    NotSquare,
    Stride,
    Overflow,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureBufferError {
    NotShm,
    Format,
    Size,
    Stride,
    Overflow,
}

/// A checked writable view of one SHM buffer. Padding past each row's pixels stays untouched.
#[derive(Debug)]
pub struct CaptureShmWrite {
    mem: Rc<SharedMemory>,
    offset: usize,
    width: usize,
    height: usize,
    stride: usize,
}

impl CaptureShmWrite {
    pub(crate) fn write_top_left(
        &self,
        src: &[u8],
        src_stride: usize,
    ) -> Result<(), CaptureBufferError> {
        let row_bytes = self.width.saturating_mul(4);
        if src_stride < row_bytes {
            return Err(CaptureBufferError::Stride);
        }
        let src_bytes = src_stride
            .checked_mul(self.height)
            .ok_or(CaptureBufferError::Overflow)?;
        if src.len() < src_bytes {
            return Err(CaptureBufferError::Overflow);
        }
        let length = self.stride.saturating_mul(self.height);
        let dst = self.mem.bytes_at_mut(self.offset, length);
        for row in 0..self.height {
            let src_start = row.saturating_mul(src_stride);
            let dst_start = row.saturating_mul(self.stride);
            dst[dst_start..dst_start + row_bytes]
                .copy_from_slice(&src[src_start..src_start + row_bytes]);
        }
        Ok(())
    }

    pub(crate) fn stride_bytes(&self) -> usize {
        self.stride
    }

    #[cfg(test)]
    pub(crate) fn as_slice(&self) -> &[u8] {
        let length = self.stride.saturating_mul(self.height);
        self.mem.bytes_at(self.offset, length)
    }
}

impl BufferContent {
    pub fn new_shm(
        offset: i32,
        width: i32,
        height: i32,
        stride: i32,
        format: &'static Format,
        mem: Rc<SharedMemory>,
    ) -> Result<Rc<Self>, WlBufferError> {
        Ok(Rc::new(Self {
            import_rejected: false,
            backing: BufferBacking::Shm {
                offset: offset
                    .try_into()
                    .map_err(|_| WlBufferError::InvalidParams)?,
                width: width.try_into().map_err(|_| WlBufferError::InvalidParams)?,
                height: height
                    .try_into()
                    .map_err(|_| WlBufferError::InvalidParams)?,
                stride: stride
                    .try_into()
                    .map_err(|_| WlBufferError::InvalidParams)?,
                format,
                mem,
                udmabuf_cache: RefCell::new(UdmabufCache::default()),
            },
        }))
    }

    pub fn new_dmabuf(dmabuf: DmaBuf, y_inverted: bool, import_rejected: bool) -> Rc<Self> {
        Rc::new(Self {
            import_rejected,
            backing: BufferBacking::Dmabuf { dmabuf, y_inverted },
        })
    }

    /// A 1x1 buffer from `wp_single_pixel_buffer_manager_v1.create_u32_rgba_buffer`.
    /// Each channel is rounded to 8 bits. The values stay premultiplied.
    pub fn new_single_pixel(r: u32, g: u32, b: u32, a: u32) -> Rc<Self> {
        let bgra = [
            unorm32_to_unorm8(b),
            unorm32_to_unorm8(g),
            unorm32_to_unorm8(r),
            unorm32_to_unorm8(a),
        ];
        Rc::new(Self {
            import_rejected: false,
            backing: BufferBacking::SinglePixel { bgra },
        })
    }

    pub(crate) fn import_rejected(&self) -> bool {
        self.import_rejected
    }

    pub fn dimensions(&self) -> (i32, i32) {
        match &self.backing {
            BufferBacking::Shm { width, height, .. } => (*width as i32, *height as i32),
            BufferBacking::Dmabuf { dmabuf, .. } => (dmabuf.width, dmabuf.height),
            BufferBacking::SinglePixel { .. } => (1, 1),
        }
    }

    pub fn format(&self) -> &'static Format {
        match &self.backing {
            BufferBacking::Shm { format, .. } => format,
            BufferBacking::Dmabuf { dmabuf, .. } => dmabuf.format,
            BufferBacking::SinglePixel { bgra } => {
                if bgra[3] == u8::MAX {
                    crate::drm::XRGB8888
                } else {
                    ARGB8888
                }
            }
        }
    }

    pub fn dmabuf(&self) -> Option<&DmaBuf> {
        match &self.backing {
            BufferBacking::Shm { .. } | BufferBacking::SinglePixel { .. } => None,
            BufferBacking::Dmabuf { dmabuf, .. } => Some(dmabuf),
        }
    }

    pub fn y_inverted(&self) -> bool {
        match &self.backing {
            BufferBacking::Shm { .. } | BufferBacking::SinglePixel { .. } => true,
            BufferBacking::Dmabuf { y_inverted, .. } => *y_inverted,
        }
    }

    /// dma-buf and single-pixel buffers accept `wp_linux_drm_syncobj_surface_v1`
    /// points. A single pixel has no client storage; its release point is
    /// signaled when the buffer is retired, like a dma-buf's.
    pub fn supports_explicit_sync(&self) -> bool {
        matches!(self.backing, BufferBacking::Dmabuf { .. } | BufferBacking::SinglePixel { .. })
    }

    pub fn base_tex_transform(&self) -> crate::transform::Mat3 {
        match &self.backing {
            BufferBacking::Shm { .. } | BufferBacking::SinglePixel { .. } => {
                crate::transform::Mat3::identity()
            }
            BufferBacking::Dmabuf { y_inverted, .. } => {
                if *y_inverted {
                    crate::transform::normalized_texcoord_flip_y()
                } else {
                    crate::transform::Mat3::identity()
                }
            }
        }
    }

    /// Thread-safe SHM pixel backing and geometry, or `None` for non-SHM or out-of-bounds buffers.
    pub(crate) fn shm_read_backing(&self) -> Option<ShmReadDesc> {
        match &self.backing {
            BufferBacking::Shm { offset, width, height, stride, format, mem, .. } => {
                let len = stride.checked_mul(*height)?;
                if !offset.checked_add(len).is_some_and(|end| end <= mem.len()) {
                    return None;
                }
                Some(ShmReadDesc {
                    backing: mem.read_backing(*offset, len),
                    width: *width,
                    height: *height,
                    stride: *stride,
                    bpp: format.bpp as usize,
                })
            }
            BufferBacking::Dmabuf { .. } | BufferBacking::SinglePixel { .. } => None,
        }
    }

    /// Return (or lazily create and cache) the `/dev/udmabuf` backing for a sealed SHM buffer.
    /// Returns `None` for non-SHM buffers, unsealed memfds, sub-page-oversized ranges, or
    /// when `/dev/udmabuf` is unavailable.
    pub(crate) fn shm_udmabuf(&self, holder: &crate::udmabuf::UdmabufHolder) -> Option<ShmUdmabuf> {
        let BufferBacking::Shm { offset, height, stride, mem, udmabuf_cache, .. } = &self.backing
        else {
            return None;
        };
        let mut cache = udmabuf_cache.borrow_mut();
        if let Some(u) = &cache.cached {
            return Some(u.clone());
        }
        if cache.creation_impossible {
            return None;
        }
        let Some(sealed_fd) = mem.sealed_fd() else {
            cache.creation_impossible = true;
            return None;
        };
        let Some(len) = stride.checked_mul(*height) else {
            cache.creation_impossible = true;
            return None;
        };
        let page_size = crate::udmabuf::host_page_size();
        let Some((aligned_offset, aligned_size, sub_offset)) =
            crate::udmabuf::aligned_udmabuf_range(*offset, len, mem.len(), page_size)
        else {
            cache.creation_impossible = true;
            return None;
        };
        let Some(fd) = holder.create_dmabuf(sealed_fd, aligned_offset as u64, aligned_size as u64)
        else {
            cache.creation_impossible = true;
            return None;
        };
        let udmabuf = ShmUdmabuf {
            fd: Arc::new(fd),
            offset: sub_offset,
            size: aligned_size,
            zero_copy_rejected: Rc::new(Cell::new(false)),
        };
        cache.cached = Some(udmabuf.clone());
        Some(udmabuf)
    }

    /// CPU pixels for an actual `wl_shm` buffer (excluding `SinglePixel` and `Dmabuf`).
    pub(crate) fn shm_buffer_sample(&self) -> Option<ShmSample<'_>> {
        match &self.backing {
            BufferBacking::Shm { offset, width, height, stride, format, mem, .. } => {
                let bytes = stride.saturating_mul(*height);
                let end = offset.checked_add(bytes)?;
                if end > mem.len() {
                    return None;
                }
                Some(ShmSample {
                    bytes: mem.bytes_at(*offset, bytes),
                    width: *width as i32,
                    height: *height as i32,
                    stride: *stride,
                    fourcc: format.drm,
                })
            }
            BufferBacking::SinglePixel { .. } | BufferBacking::Dmabuf { .. } => None,
        }
    }

    /// CPU pixels for one sample: an SHM buffer's pool bytes (the client can
    /// rewrite them between commits) or a single-pixel buffer's color.
    pub(crate) fn shm_sample(&self) -> Option<ShmSample<'_>> {
        if let Some(sample) = self.shm_buffer_sample() {
            return Some(sample);
        }
        match &self.backing {
            BufferBacking::SinglePixel { bgra } => Some(ShmSample {
                bytes: bgra.as_slice(),
                width: 1,
                height: 1,
                stride: 4,
                fourcc: self.format().drm,
            }),
            BufferBacking::Shm { .. } | BufferBacking::Dmabuf { .. } => None,
        }
    }

    /// The `ARGB8888` bytes of a single-pixel buffer, `None` for other kinds.
    pub(crate) fn single_pixel_bgra(&self) -> Option<[u8; 4]> {
        match self.backing {
            BufferBacking::SinglePixel { bgra } => Some(bgra),
            BufferBacking::Shm { .. } | BufferBacking::Dmabuf { .. } => None,
        }
    }

    /// Accept an SHM `XRGB8888` or `ARGB8888` destination for one capture.
    ///
    /// The buffer size must match the capture, the stride must hold each row, and the mapped
    /// pool must contain `stride * height` bytes from the buffer offset.
    pub fn begin_capture_write(
        &self,
        width: i32,
        height: i32,
    ) -> Result<CaptureShmWrite, CaptureBufferError> {
        let BufferBacking::Shm {
            offset,
            width: buffer_width,
            height: buffer_height,
            stride,
            format,
            mem,
            ..
        } = &self.backing
        else {
            return Err(CaptureBufferError::NotShm);
        };
        if format.drm != ARGB8888.drm && format.drm != crate::drm::XRGB8888.drm {
            return Err(CaptureBufferError::Format);
        }
        if width <= 0
            || height <= 0
            || *buffer_width != width as usize
            || *buffer_height != height as usize
        {
            return Err(CaptureBufferError::Size);
        }
        let row_bytes = buffer_width.saturating_mul(4);
        if *stride < row_bytes || stride % 4 != 0 {
            return Err(CaptureBufferError::Stride);
        }
        let bytes = stride
            .checked_mul(*buffer_height)
            .ok_or(CaptureBufferError::Overflow)?;
        let end = offset
            .checked_add(bytes)
            .ok_or(CaptureBufferError::Overflow)?;
        if end > mem.len() {
            return Err(CaptureBufferError::Overflow);
        }
        Ok(CaptureShmWrite {
            mem: mem.clone(),
            offset: *offset,
            width: *buffer_width,
            height: *buffer_height,
            stride: *stride,
        })
    }

    /// Square SHM icon pixels, tightly packed. `XRGB8888` alpha is forced to opaque.
    pub(crate) fn copy_shm_square_argb(&self) -> Result<(u32, Vec<u8>), IconBufferError> {
        let BufferBacking::Shm { offset, width, height, stride, format, mem, .. } = &self.backing
        else {
            return Err(IconBufferError::NotShm);
        };
        if format.drm != crate::drm::ARGB8888.drm && format.drm != crate::drm::XRGB8888.drm {
            return Err(IconBufferError::Format);
        }
        if *width == 0 || width != height {
            return Err(IconBufferError::NotSquare);
        }
        let row = width.checked_mul(4).ok_or(IconBufferError::Overflow)?;
        if *stride < row {
            return Err(IconBufferError::Stride);
        }
        let len = stride
            .checked_mul(*height)
            .ok_or(IconBufferError::Overflow)?;
        let end = offset.checked_add(len).ok_or(IconBufferError::Overflow)?;
        if end > mem.len() {
            return Err(IconBufferError::Overflow);
        }
        let tight = row.checked_mul(*height).ok_or(IconBufferError::Overflow)?;
        let src = mem.bytes_at(*offset, len);
        let mut out = Vec::with_capacity(tight);
        for y in 0..*height {
            let start = y * *stride;
            out.extend_from_slice(&src[start..start + row]);
        }
        if format.drm == crate::drm::XRGB8888.drm {
            for px in out.chunks_exact_mut(4) {
                px[3] = 0xff;
            }
        }
        Ok((u32::try_from(*width).map_err(|_| IconBufferError::Overflow)?, out))
    }

    /// `true` when this is an SHM buffer whose pool raised `SIGBUS` during CPU access.
    pub(crate) fn shm_faulted(&self) -> bool {
        match &self.backing {
            BufferBacking::Shm { mem, .. } => mem.faulted(),
            BufferBacking::Dmabuf { .. } | BufferBacking::SinglePixel { .. } => false,
        }
    }

    pub fn shm_cursor_argb8888(&self) -> Option<CursorShmBuffer> {
        let BufferBacking::Shm { offset, width, height, stride, format, mem, .. } = &self.backing
        else {
            return None;
        };
        if format.drm != ARGB8888.drm {
            return None;
        }
        Some(CursorShmBuffer {
            mem: mem.clone(),
            offset: *offset,
            width: *width,
            height: *height,
            stride: *stride,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{unorm32_to_unorm8, BufferContent, CaptureBufferError, IconBufferError};

    #[test]
    fn unorm32_channels_round_to_the_nearest_byte() {
        assert_eq!(unorm32_to_unorm8(0), 0);
        assert_eq!(unorm32_to_unorm8(u32::MAX), 255);
        assert_eq!(unorm32_to_unorm8(0x0101_0101), 1);
        assert_eq!(unorm32_to_unorm8(0x7fff_ffff), 127);
        assert_eq!(unorm32_to_unorm8(0x8000_0000), 128);
    }

    #[test]
    fn an_opaque_single_pixel_is_a_one_by_one_xrgb_sample() {
        let content = BufferContent::new_single_pixel(u32::MAX, 0, 0, u32::MAX);
        assert_eq!(content.dimensions(), (1, 1));
        assert!(!content.format().has_alpha);
        let sample = content.shm_sample().expect("single pixel sample");
        assert_eq!(sample.bytes, &[0_u8, 0, 255, 255][..]);
        assert_eq!((sample.width, sample.height, sample.stride), (1, 1, 4));
        assert_eq!(sample.fourcc, crate::drm::XRGB8888.drm);
    }

    #[test]
    fn a_translucent_single_pixel_keeps_premultiplied_values() {
        let half = 0x8000_0000;
        let content = BufferContent::new_single_pixel(half, 0, 0, half);
        assert!(content.format().has_alpha);
        let sample = content.shm_sample().expect("single pixel sample");
        assert_eq!(sample.bytes, &[0_u8, 0, 128, 128][..]);
        assert_eq!(sample.fourcc, crate::drm::ARGB8888.drm);
    }

    #[test]
    fn a_single_pixel_syncs_explicitly_but_never_scans_out_or_takes_a_capture() {
        let content = BufferContent::new_single_pixel(0, 0, 0, u32::MAX);
        assert!(content.dmabuf().is_none());
        assert!(content.supports_explicit_sync());
        assert!(!content.import_rejected());
        assert_eq!(content.base_tex_transform(), crate::transform::Mat3::identity());
        assert_eq!(content.begin_capture_write(1, 1).unwrap_err(), CaptureBufferError::NotShm);
        assert_eq!(content.copy_shm_square_argb().unwrap_err(), IconBufferError::NotShm);
        assert!(content.shm_cursor_argb8888().is_none());
    }

    #[test]
    fn dropping_dmabuf_buffer_content_queues_dmabuf_invalidation() {
        let _ = super::take_pending_texture_invalidations();
        let fd =
            std::os::fd::OwnedFd::from(std::fs::File::open("/dev/null").expect("open /dev/null"));
        let id = crate::dmabuf::DmaBufId::next();
        let dmabuf = crate::dmabuf::DmaBuf {
            id,
            width: 1,
            height: 1,
            format: crate::drm::ARGB8888,
            modifier: crate::drm::Modifier::LINEAR,
            planes: Box::new([crate::dmabuf::DmaBufPlane { offset: 0, stride: 4, fd }]),
            sampling_device: None,
        };
        let content = BufferContent::new_dmabuf(dmabuf, false, false);
        assert!(content.shm_buffer_sample().is_none());
        drop(content);

        let (dmabufs, shms) = super::take_pending_texture_invalidations();
        assert_eq!(dmabufs, vec![id]);
        assert!(shms.is_empty());
    }

    #[test]
    fn shm_read_backing_returns_desc_for_shm_and_none_for_single_pixel() {
        let width = 3;
        let height = 2;
        let stride = 16;
        let bytes: Vec<u8> = (0u8..32).collect();
        let mem = crate::wayland_objects::wl_shm_pool::shared_memory_from_bytes(&bytes);
        let shm_content =
            BufferContent::new_shm(0, width, height, stride, crate::drm::ARGB8888, mem).unwrap();

        let desc = shm_content.shm_read_backing().expect("SHM read desc");
        assert_eq!(desc.width, 3);
        assert_eq!(desc.height, 2);
        assert_eq!(desc.stride, 16);
        assert_eq!(desc.bpp, 4);
        assert_eq!(desc.backing.len(), 32);

        let single_pixel = BufferContent::new_single_pixel(0, 0, 0, u32::MAX);
        assert!(single_pixel.shm_read_backing().is_none());
    }

    #[test]
    fn shm_udmabuf_returns_none_for_unsealed_and_caches_negative() {
        let holder = crate::udmabuf::UdmabufHolder::new();

        // Single-pixel buffer returns None.
        let single_pixel = BufferContent::new_single_pixel(0, 0, 0, u32::MAX);
        assert!(single_pixel.shm_udmabuf(&holder).is_none());

        // Unsealed SHM buffer returns None and sets creation_impossible.
        let bytes = vec![0x55u8; 4096];
        let mem = crate::wayland_objects::wl_shm_pool::shared_memory_from_bytes(&bytes);
        let unsealed = BufferContent::new_shm(0, 16, 16, 64, crate::drm::ARGB8888, mem).unwrap();
        assert!(unsealed.shm_udmabuf(&holder).is_none());
        assert!(unsealed.shm_udmabuf(&holder).is_none());
        match &unsealed.backing {
            super::BufferBacking::Shm { udmabuf_cache, .. } => {
                let cache = udmabuf_cache.borrow();
                assert!(cache.cached.is_none());
                assert!(cache.creation_impossible);
            }
            _ => unreachable!(),
        }

        // Sealed memfd whose rounded end exceeds mem_len also sets creation_impossible.
        let name = std::ffi::CString::new("udmabuf-short-sealed").unwrap();
        let raw_fd = unsafe {
            libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING)
        };
        assert!(raw_fd >= 0);
        let fd = unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(raw_fd) };
        use std::os::fd::AsRawFd;
        assert_eq!(unsafe { libc::ftruncate(fd.as_raw_fd(), 2048) }, 0);
        assert_eq!(
            unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) },
            0
        );
        let short_mem =
            crate::wayland_objects::wl_shm_pool::SharedMemory::try_mmap(fd.as_raw_fd(), 2048)
                .unwrap();
        let short_shm =
            BufferContent::new_shm(0, 16, 16, 64, crate::drm::ARGB8888, short_mem).unwrap();
        assert!(short_shm.shm_udmabuf(&holder).is_none());
        match &short_shm.backing {
            super::BufferBacking::Shm { udmabuf_cache, .. } => {
                let cache = udmabuf_cache.borrow();
                assert!(cache.cached.is_none());
                assert!(cache.creation_impossible);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn shm_udmabuf_creates_and_caches_for_sealed_memfd_if_available() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        let page_size = crate::udmabuf::host_page_size();
        let mem_len = page_size * 2;
        let sub_offset = 512usize;
        let stride = 64usize;
        let height = 16usize;

        let mut bytes = vec![0u8; mem_len];
        for (i, b) in bytes[sub_offset..sub_offset + stride * height]
            .iter_mut()
            .enumerate()
        {
            *b = (i as u8).wrapping_mul(3).wrapping_add(7);
        }

        let name = std::ffi::CString::new("udmabuf-test-sealed").unwrap();
        let raw_fd = unsafe {
            libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING)
        };
        assert!(raw_fd >= 0);
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        assert_eq!(unsafe { libc::ftruncate(fd.as_raw_fd(), mem_len as libc::off_t) }, 0);
        let mut written = 0;
        while written < bytes.len() {
            let n = unsafe {
                libc::pwrite(
                    fd.as_raw_fd(),
                    bytes[written..].as_ptr().cast(),
                    bytes.len() - written,
                    written as libc::off_t,
                )
            };
            assert!(n > 0);
            written += n as usize;
        }
        assert_eq!(
            unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) },
            0
        );

        let mem =
            crate::wayland_objects::wl_shm_pool::SharedMemory::try_mmap(fd.as_raw_fd(), mem_len)
                .unwrap();
        let content = BufferContent::new_shm(
            sub_offset as i32,
            16,
            height as i32,
            stride as i32,
            crate::drm::ARGB8888,
            mem,
        )
        .unwrap();

        let holder = crate::udmabuf::UdmabufHolder::new();
        let Some(first) = content.shm_udmabuf(&holder) else {
            eprintln!("skipping /dev/udmabuf live test: /dev/udmabuf unavailable");
            assert!(content.shm_udmabuf(&holder).is_none());
            return;
        };

        assert_eq!(first.offset, sub_offset);
        assert_eq!(first.size, page_size);
        assert!(!first.zero_copy_rejected.get());

        // Second lookup must return the cached dma-buf fd and shared rejection flag.
        let second = content.shm_udmabuf(&holder).expect("cached udmabuf");
        assert!(std::sync::Arc::ptr_eq(&first.fd, &second.fd));
        assert!(std::rc::Rc::ptr_eq(&first.zero_copy_rejected, &second.zero_copy_rejected));
    }
}
