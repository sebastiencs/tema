use std::os::fd::{AsRawFd, OwnedFd};

use {
    anyhow::{bail, Context},
    nix::sys::memfd::{memfd_create, MFdFlags},
};

use {
    super::wire::{MsgBuilder, WaylandSocket},
    crate::oracle::{CapturedFrame, RectU},
};

pub const SHM_FORMAT_ARGB8888: u32 = 0;
pub const SHM_FORMAT_XRGB8888: u32 = 1;
pub const SHM_FORMAT_ABGR8888: u32 = 0x3432_4241;
pub const SHM_FORMAT_XBGR8888: u32 = 0x3432_4258;
#[allow(dead_code)]
pub const SHM_FORMAT_XRGB2101010: u32 = 0x3033_5258;

#[allow(dead_code)]
pub fn pack_xrgb2101010(r10: u32, g10: u32, b10: u32) -> [u8; 4] {
    ((3u32 << 30) | ((r10 & 0x3ff) << 20) | ((g10 & 0x3ff) << 10) | (b10 & 0x3ff)).to_le_bytes()
}

const WL_SHM_CREATE_POOL: u16 = 0;
const WL_SHM_POOL_CREATE_BUFFER: u16 = 0;
const WL_SHM_POOL_DESTROY: u16 = 1;
const WL_BUFFER_DESTROY: u16 = 0;

#[allow(dead_code)]
pub fn is_supported_capture_shm_format(format: u32) -> bool {
    matches!(
        format,
        SHM_FORMAT_XRGB8888 | SHM_FORMAT_ARGB8888 | SHM_FORMAT_XBGR8888 | SHM_FORMAT_ABGR8888
    )
}

pub struct ShmPoolBuffer {
    _fd: OwnedFd,
    ptr: *mut u8,
    len: usize,
    pub buffer_id: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: u32,
}

impl Drop for ShmPoolBuffer {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr.cast::<libc::c_void>(), self.len);
        }
    }
}

#[allow(dead_code)]
impl ShmPoolBuffer {
    pub fn create(
        socket: &mut WaylandSocket,
        wl_shm_id: u32,
        width: u32,
        height: u32,
        stride: u32,
        format: u32,
    ) -> anyhow::Result<Self> {
        if width == 0 || height == 0 {
            bail!("SHM buffer dimensions must be non-zero ({width}x{height})");
        }
        let min_stride = width
            .checked_mul(4)
            .ok_or_else(|| anyhow::anyhow!("SHM stride overflow for width {width}"))?;
        if stride < min_stride {
            bail!("SHM stride {stride} is smaller than width*4 ({min_stride})");
        }
        let byte_len = stride
            .checked_mul(height)
            .ok_or_else(|| anyhow::anyhow!("SHM buffer byte length overflow"))?;
        let width_i32 = i32::try_from(width).context("SHM width exceeds i32")?;
        let height_i32 = i32::try_from(height).context("SHM height exceeds i32")?;
        let stride_i32 = i32::try_from(stride).context("SHM stride exceeds i32")?;
        let size_i32 = i32::try_from(byte_len).context("SHM byte size exceeds i32")?;
        let size = byte_len as usize;

        let fd =
            memfd_create(c"tema-e2e-shm", MFdFlags::MFD_CLOEXEC).context("memfd_create failed")?;
        nix::unistd::ftruncate(&fd, size as libc::off_t)
            .context("ftruncate on SHM memfd failed")?;

        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error()).context("mmap on SHM memfd failed");
        }

        let pool_id = socket.alloc_id();
        let buffer_id = socket.alloc_id();

        let mut create_pool = MsgBuilder::new();
        create_pool.u32(pool_id);
        create_pool.fd(&fd)?;
        create_pool.i32(size_i32);
        socket.send(create_pool.finish(wl_shm_id, WL_SHM_CREATE_POOL));

        let mut create_buf = MsgBuilder::new();
        create_buf
            .u32(buffer_id)
            .i32(0)
            .i32(width_i32)
            .i32(height_i32)
            .i32(stride_i32)
            .u32(format);
        socket.send(create_buf.finish(pool_id, WL_SHM_POOL_CREATE_BUFFER));

        socket.send(MsgBuilder::new().finish(pool_id, WL_SHM_POOL_DESTROY));

        Ok(Self {
            _fd: fd,
            ptr: ptr.cast::<u8>(),
            len: size,
            buffer_id,
            width,
            height,
            stride,
            format,
        })
    }

    pub fn create_argb8888(
        socket: &mut WaylandSocket,
        wl_shm_id: u32,
        width: u32,
        height: u32,
    ) -> anyhow::Result<Self> {
        let stride = width
            .checked_mul(4)
            .ok_or_else(|| anyhow::anyhow!("SHM stride overflow for width {width}"))?;
        Self::create(socket, wl_shm_id, width, height, stride, SHM_FORMAT_ARGB8888)
    }

    pub fn destroy(self, socket: &mut WaylandSocket) {
        socket.send(MsgBuilder::new().finish(self.buffer_id, WL_BUFFER_DESTROY));
    }

    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: `self.ptr` remains mapped for `self.len` bytes until `Drop`.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: `self.ptr` remains mapped for `self.len` bytes until `Drop` with `&mut self`.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }

    pub fn fill_raw_bytes(&mut self, mut pixel_fn: impl FnMut(u32, u32) -> [u8; 4]) {
        let width = self.width;
        let height = self.height;
        let stride = self.stride as usize;
        let bytes = self.as_bytes_mut();
        for y in 0..height {
            let row_off = (y as usize) * stride;
            for x in 0..width {
                let off = row_off + (x as usize) * 4;
                bytes[off..off + 4].copy_from_slice(&pixel_fn(x, y));
            }
        }
    }

    pub fn fill_rgba(&mut self, rgba: [u8; 4]) -> anyhow::Result<()> {
        let rect = RectU { x: 0, y: 0, width: self.width, height: self.height };
        self.fill_rect_rgba(rect, rgba)
    }

    pub fn fill_rect_rgba(&mut self, rect: RectU, rgba: [u8; 4]) -> anyhow::Result<()> {
        let x_end = rect
            .x
            .checked_add(rect.width)
            .ok_or_else(|| anyhow::anyhow!("rect x+width overflows"))?;
        let y_end = rect
            .y
            .checked_add(rect.height)
            .ok_or_else(|| anyhow::anyhow!("rect y+height overflows"))?;
        if x_end > self.width || y_end > self.height {
            bail!(
                "fill rect ({}, {} {}x{}) exceeds SHM buffer bounds {}x{}",
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                self.width,
                self.height
            );
        }

        let px = encode_rgba_pixel(self.format, rgba)?;
        let stride = self.stride as usize;
        let bytes = self.as_bytes_mut();
        for y in rect.y..y_end {
            let row_off = (y as usize) * stride;
            for x in rect.x..x_end {
                let off = row_off + (x as usize) * 4;
                bytes[off..off + 4].copy_from_slice(&px);
            }
        }
        Ok(())
    }
}

#[allow(dead_code)]
fn encode_rgba_pixel(format: u32, rgba: [u8; 4]) -> anyhow::Result<[u8; 4]> {
    let [r, g, b, a] = rgba;
    let premul = |c: u8| -> u8 {
        if a == 255 {
            c
        } else {
            ((c as u32 * a as u32 + 127) / 255) as u8
        }
    };
    match format {
        SHM_FORMAT_ARGB8888 => Ok([premul(b), premul(g), premul(r), a]),
        SHM_FORMAT_XRGB8888 => Ok([b, g, r, 255]),
        SHM_FORMAT_ABGR8888 => Ok([premul(r), premul(g), premul(b), a]),
        SHM_FORMAT_XBGR8888 => Ok([r, g, b, 255]),
        other => bail!("unsupported SHM format for pixel encoding: {other:#x}"),
    }
}

#[allow(dead_code)]
pub fn shm_to_rgba(
    bytes: &[u8],
    format: u32,
    width: u32,
    height: u32,
    stride: u32,
    y_invert: bool,
) -> anyhow::Result<CapturedFrame> {
    let min_stride = width
        .checked_mul(4)
        .ok_or_else(|| anyhow::anyhow!("SHM stride overflow for width {width}"))?;
    if stride < min_stride {
        bail!("SHM stride {stride} is smaller than width*4 ({min_stride})");
    }
    let required_bytes = (stride as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| anyhow::anyhow!("SHM byte length overflow"))?;
    if bytes.len() < required_bytes {
        bail!("SHM buffer length {} is smaller than required {required_bytes}", bytes.len());
    }
    let rgba_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| anyhow::anyhow!("RGBA output length overflow"))?;

    let mut rgba = vec![0u8; rgba_len];
    let w = width as usize;
    let h = height as usize;
    let s = stride as usize;

    for dst_y in 0..h {
        let src_y = if y_invert { h - 1 - dst_y } else { dst_y };
        let src_row = &bytes[src_y * s..src_y * s + w * 4];
        let dst_row = &mut rgba[dst_y * w * 4..(dst_y + 1) * w * 4];

        for x in 0..w {
            let p = &src_row[x * 4..x * 4 + 4];
            let out = match format {
                SHM_FORMAT_ARGB8888 => [p[2], p[1], p[0], p[3]],
                SHM_FORMAT_XRGB8888 => [p[2], p[1], p[0], 255],
                SHM_FORMAT_ABGR8888 => [p[0], p[1], p[2], p[3]],
                SHM_FORMAT_XBGR8888 => [p[0], p[1], p[2], 255],
                other => bail!("unsupported SHM format for capture readback: {other:#x}"),
            };
            dst_row[x * 4..x * 4 + 4].copy_from_slice(&out);
        }
    }

    Ok(CapturedFrame { width, height, rgba })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shm_to_rgba_converts_xrgb8888_and_xbgr8888_and_flips_y_invert() {
        // 2x2 image with 12-byte stride (4 bytes padding per row).
        // Row 0 (top in non-inverted, bottom in y_invert=true):
        //   pixel(0,0): R=10, G=20, B=30, X=0x00
        //   pixel(1,0): R=40, G=50, B=60, X=0x99
        // Row 1 (bottom in non-inverted, top in y_invert=true):
        //   pixel(0,1): R=70, G=80, B=90, X=0x12
        //   pixel(1,1): R=100, G=110, B=120, X=0x34
        let xrgb_bytes: Vec<u8> = vec![
            // Row 0: [B, G, R, X]
            30, 20, 10, 0x00, 60, 50, 40, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, // Row 1:
            90, 80, 70, 0x12, 120, 110, 100, 0x34, 0xEE, 0xFF, 0x11, 0x22,
        ];

        let normal = shm_to_rgba(&xrgb_bytes, SHM_FORMAT_XRGB8888, 2, 2, 12, false).unwrap();
        assert_eq!(normal.width, 2);
        assert_eq!(normal.height, 2);
        assert_eq!(
            normal.rgba,
            vec![
                10, 20, 30, 255, 40, 50, 60, 255, // row 0
                70, 80, 90, 255, 100, 110, 120, 255, // row 1
            ]
        );

        let flipped = shm_to_rgba(&xrgb_bytes, SHM_FORMAT_XRGB8888, 2, 2, 12, true).unwrap();
        assert_eq!(
            flipped.rgba,
            vec![
                70, 80, 90, 255, 100, 110, 120, 255, // row 1 moved to top
                10, 20, 30, 255, 40, 50, 60, 255, // row 0 moved to bottom
            ]
        );

        // XBGR8888: [R, G, B, X] -> RGBA [R, G, B, 255]
        let xbgr_bytes: Vec<u8> = vec![
            // Row 0
            10, 20, 30, 0x00, 40, 50, 60, 0x77, // Row 1
            70, 80, 90, 0x88, 100, 110, 120, 0x99,
        ];
        let xbgr_flipped = shm_to_rgba(&xbgr_bytes, SHM_FORMAT_XBGR8888, 2, 2, 8, true).unwrap();
        assert_eq!(
            xbgr_flipped.rgba,
            vec![
                70, 80, 90, 255, 100, 110, 120, 255, //
                10, 20, 30, 255, 40, 50, 60, 255,
            ]
        );
    }

    #[test]
    fn pack_xrgb2101010_encodes_10bit_channels_in_le_order() {
        assert_eq!(SHM_FORMAT_XRGB2101010, 808_669_784);
        assert_eq!(pack_xrgb2101010(0, 0, 0), 0xc000_0000u32.to_le_bytes());
        assert_eq!(pack_xrgb2101010(1023, 0, 0), 0xfff0_0000u32.to_le_bytes());
        assert_eq!(pack_xrgb2101010(0, 1023, 0), 0xc00f_fc00u32.to_le_bytes());
        assert_eq!(pack_xrgb2101010(0, 0, 1023), 0xc000_03ffu32.to_le_bytes());

        // Verify masking to 10 bits and exact bit-packing.
        let packed = pack_xrgb2101010(0x2aa, 0x155, 0x301);
        let word = u32::from_le_bytes(packed);
        assert_eq!(word >> 30, 3);
        assert_eq!((word >> 20) & 0x3ff, 0x2aa);
        assert_eq!((word >> 10) & 0x3ff, 0x155);
        assert_eq!(word & 0x3ff, 0x301);
    }

    #[test]
    fn fill_raw_bytes_writes_at_odd_stride_without_touching_padding() {
        use std::os::unix::net::UnixStream;

        let (client_sock, _server_sock) = UnixStream::pair().unwrap();
        let mut sock = WaylandSocket::from_stream(client_sock);
        let mut buf =
            ShmPoolBuffer::create(&mut sock, 2, 3, 2, 3 * 4 + 12, SHM_FORMAT_XRGB8888).unwrap();
        assert_eq!(buf.stride, 24);
        assert_eq!(buf.as_bytes().len(), 48);

        buf.fill_raw_bytes(|x, y| [(x as u8) + 1, (y as u8) + 10, 0xaa, 0x55]);
        let bytes = buf.as_bytes();

        for y in 0..2usize {
            let row = y * 24;
            for x in 0..3usize {
                assert_eq!(
                    &bytes[row + x * 4..row + x * 4 + 4],
                    &[x as u8 + 1, y as u8 + 10, 0xaa, 0x55]
                );
            }
            // Trailing 12 padding bytes remain zero.
            assert_eq!(&bytes[row + 12..row + 24], &[0u8; 12]);
        }
    }
}
