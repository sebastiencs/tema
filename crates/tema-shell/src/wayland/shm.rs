use std::{
    ffi::CStr,
    os::fd::{AsRawFd, OwnedFd},
};

use nix::sys::memfd::{memfd_create, MFdFlags};

use {
    super::{
        proto,
        wire::{WaylandSocket, WireError},
    },
    crate::config::Rgba,
};

struct MmapGuard {
    ptr: *mut libc::c_void,
    len: usize,
}

impl Drop for MmapGuard {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr, self.len);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShmBuffer {
    pub buffer_id: u32,
    pub width: u32,
    pub height: u32,
    pub busy: bool,
}

pub fn premultiply_argb8888(c: Rgba) -> u32 {
    let a = c.a as u32;
    let r = (c.r as u32 * a + 127) / 255;
    let g = (c.g as u32 * a + 127) / 255;
    let b = (c.b as u32 * a + 127) / 255;
    (a << 24) | (r << 16) | (g << 8) | b
}

struct ShmDimensions {
    width_i32: i32,
    height_i32: i32,
    stride_i32: i32,
    size_i32: i32,
    size: usize,
}

fn validate_shm_dimensions(width: u32, height: u32) -> Result<ShmDimensions, WireError> {
    if width == 0 || height == 0 {
        return Err(WireError::InvalidMessage(
            "shm buffer width and height must be non-zero".into(),
        ));
    }

    let stride = width
        .checked_mul(4)
        .ok_or_else(|| WireError::InvalidMessage("shm buffer stride overflow".into()))?;
    let byte_len = stride
        .checked_mul(height)
        .ok_or_else(|| WireError::InvalidMessage("shm buffer size overflow".into()))?;

    let width_i32 = i32::try_from(width)
        .map_err(|_| WireError::InvalidMessage("shm buffer width exceeds i32".into()))?;
    let height_i32 = i32::try_from(height)
        .map_err(|_| WireError::InvalidMessage("shm buffer height exceeds i32".into()))?;
    let stride_i32 = i32::try_from(stride)
        .map_err(|_| WireError::InvalidMessage("shm buffer stride exceeds i32".into()))?;
    let size_i32 = i32::try_from(byte_len)
        .map_err(|_| WireError::InvalidMessage("shm buffer size exceeds i32".into()))?;

    Ok(ShmDimensions {
        width_i32,
        height_i32,
        stride_i32,
        size_i32,
        size: byte_len as usize,
    })
}

fn alloc_shm_memfd(size: usize) -> Result<(OwnedFd, MmapGuard), WireError> {
    let fd = memfd_create(
        CStr::from_bytes_with_nul(b"tema-shell-shm\0").unwrap(),
        MFdFlags::MFD_CLOEXEC,
    )
    .map_err(std::io::Error::from)?;
    nix::unistd::ftruncate(&fd, size as libc::off_t).map_err(std::io::Error::from)?;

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
        return Err(WireError::Io(std::io::Error::last_os_error()));
    }

    Ok((fd, MmapGuard { ptr, len: size }))
}

fn send_shm_buffer(
    socket: &mut WaylandSocket,
    wl_shm_id: u32,
    fd: &OwnedFd,
    dims: &ShmDimensions,
    format: u32,
) -> Result<u32, WireError> {
    let pool_id = socket.alloc_id();
    let buffer_id = socket.alloc_id();

    socket.send(proto::wl_shm::create_pool(wl_shm_id, pool_id, fd, dims.size_i32)?);
    socket.send(proto::wl_shm_pool::create_buffer(
        pool_id,
        buffer_id,
        0,
        dims.width_i32,
        dims.height_i32,
        dims.stride_i32,
        format,
    ));
    socket.send(proto::wl_shm_pool::destroy(pool_id));

    Ok(buffer_id)
}

impl ShmBuffer {
    pub fn create_solid(
        socket: &mut WaylandSocket,
        wl_shm_id: u32,
        width: u32,
        height: u32,
        color: Rgba,
    ) -> Result<Self, WireError> {
        let dims = validate_shm_dimensions(width, height)?;
        let (fd, guard) = alloc_shm_memfd(dims.size)?;

        {
            let _guard = guard;
            let pixel = premultiply_argb8888(color);
            let pixel_count = (width as usize) * (height as usize);
            let pixels =
                unsafe { std::slice::from_raw_parts_mut(_guard.ptr.cast::<u32>(), pixel_count) };
            pixels.fill(pixel);
        }

        let buffer_id =
            send_shm_buffer(socket, wl_shm_id, &fd, &dims, proto::wl_shm::FORMAT_ARGB8888)?;

        Ok(Self { buffer_id, width, height, busy: false })
    }
}

pub struct ShmCaptureBuffer {
    _fd: OwnedFd,
    ptr: *mut u8,
    len: usize,
    pub buffer_id: u32,
    pub width: u32,
    pub height: u32,
    pub format: u32,
}

impl Drop for ShmCaptureBuffer {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr.cast::<libc::c_void>(), self.len);
        }
    }
}

impl ShmCaptureBuffer {
    pub fn create(
        socket: &mut WaylandSocket,
        wl_shm_id: u32,
        width: u32,
        height: u32,
        format: u32,
    ) -> Result<Self, WireError> {
        if format != proto::wl_shm::FORMAT_ARGB8888 && format != proto::wl_shm::FORMAT_XRGB8888 {
            return Err(WireError::InvalidMessage(format!(
                "unsupported shm capture format {format}"
            )));
        }

        let dims = validate_shm_dimensions(width, height)?;
        let (fd, guard) = alloc_shm_memfd(dims.size)?;
        let buffer_id = send_shm_buffer(socket, wl_shm_id, &fd, &dims, format)?;

        let ptr = guard.ptr.cast::<u8>();
        let len = guard.len;
        std::mem::forget(guard);

        Ok(Self { _fd: fd, ptr, len, buffer_id, width, height, format })
    }

    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: `self.ptr` and `self.len` remain mapped for the lifetime of `self`.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    pub fn stride(&self) -> u32 {
        self.width * 4
    }

    pub fn try_clone_fd(&self) -> std::io::Result<OwnedFd> {
        self._fd.try_clone()
    }

    pub fn read_rgba(&self) -> Vec<u8> {
        let src = unsafe { std::slice::from_raw_parts(self.ptr, self.len) };
        let mut rgba = Vec::with_capacity(self.len);
        let is_xrgb = self.format == proto::wl_shm::FORMAT_XRGB8888;

        for px in src.chunks_exact(4) {
            rgba.extend_from_slice(&decode_shm_pixel(px, is_xrgb));
        }

        rgba
    }

    /// Read and convert the captured SHM buffer to straight RGBA8, downsampling
    /// directly from mapped SHM memory if larger than `(max_w, max_h)`.
    pub fn read_rgba_downsampled(&self, max_w: u32, max_h: u32) -> (u32, u32, Vec<u8>) {
        if max_w == 0 || max_h == 0 || (self.width <= max_w && self.height <= max_h) {
            return (self.width, self.height, self.read_rgba());
        }

        let scale = (max_w as f64 / self.width as f64).min(max_h as f64 / self.height as f64);
        let dst_w = ((self.width as f64 * scale).round() as u32).clamp(1, max_w);
        let dst_h = ((self.height as f64 * scale).round() as u32).clamp(1, max_h);

        let src = unsafe { std::slice::from_raw_parts(self.ptr, self.len) };
        let stride = self.width as usize * 4;
        let is_xrgb = self.format == proto::wl_shm::FORMAT_XRGB8888;
        let mut rgba = Vec::with_capacity(dst_w as usize * dst_h as usize * 4);

        for y in 0..dst_h {
            let src_y = ((y as u64 * self.height as u64) / dst_h as u64) as usize;
            let row_off = src_y * stride;
            for x in 0..dst_w {
                let src_x = ((x as u64 * self.width as u64) / dst_w as u64) as usize;
                let off = row_off + src_x * 4;
                rgba.extend_from_slice(&decode_shm_pixel(&src[off..off + 4], is_xrgb));
            }
        }

        (dst_w, dst_h, rgba)
    }
}

#[inline]
fn decode_shm_pixel(px: &[u8], is_xrgb: bool) -> [u8; 4] {
    if is_xrgb {
        [px[2], px[1], px[0], 255]
    } else {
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
            let unpremul = |c: u8| -> u8 { ((c as u32 * 255 + (a32 / 2)) / a32).min(255) as u8 };
            [unpremul(r), unpremul(g), unpremul(b), a]
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::wayland::wire::MsgReader,
        std::{fs::File, io::Read, os::unix::net::UnixStream},
    };

    #[test]
    fn shm_premultiply_argb8888_handles_opaque_and_translucent_alpha() {
        assert_eq!(premultiply_argb8888(Rgba::rgb(0x14, 0x19, 0x23)), 0xFF14_1923);
        assert_eq!(premultiply_argb8888(Rgba::new(0xFF, 0x80, 0x00, 0x00)), 0x0000_0000);
        // a = 0x80 (128):
        // r = (255 * 128 + 127) / 255 = 128 (0x80)
        // g = (128 * 128 + 127) / 255 = 64  (0x40)
        // b = (64 * 128 + 127) / 255  = 32  (0x20)
        assert_eq!(premultiply_argb8888(Rgba::new(0xFF, 0x80, 0x40, 0x80)), 0x8080_4020);
    }

    #[test]
    fn shm_buffer_writes_premultiplied_argb8888_pixels() {
        let (a, b) = UnixStream::pair().unwrap();
        let mut client = WaylandSocket::from_stream(a);
        let mut server = WaylandSocket::from_stream(b);

        let color = Rgba::new(0xFF, 0x80, 0x40, 0x80);
        let expected_pixel = premultiply_argb8888(color);

        let buf = ShmBuffer::create_solid(&mut client, 5, 3, 2, color).unwrap();
        assert_eq!(buf.width, 3);
        assert_eq!(buf.height, 2);
        assert!(!buf.busy);

        client.flush().unwrap();

        let msgs = server.read_messages().unwrap();
        assert_eq!(msgs.len(), 3);

        // 1. wl_shm::create_pool
        assert_eq!(msgs[0].object_id, 5);
        assert_eq!(msgs[0].opcode, proto::wl_shm::req::CREATE_POOL);
        let mut r0 = MsgReader::new(&msgs[0].payload);
        let pool_id = r0.u32().unwrap();
        let received_fd = r0.fd(server.inbound_fds_mut()).unwrap();
        let pool_size = r0.i32().unwrap();
        assert_eq!(pool_size, 3 * 2 * 4);

        // 2. wl_shm_pool::create_buffer
        assert_eq!(msgs[1].object_id, pool_id);
        assert_eq!(msgs[1].opcode, proto::wl_shm_pool::req::CREATE_BUFFER);
        let mut r1 = MsgReader::new(&msgs[1].payload);
        assert_eq!(r1.u32().unwrap(), buf.buffer_id);
        assert_eq!(r1.i32().unwrap(), 0);
        assert_eq!(r1.i32().unwrap(), 3);
        assert_eq!(r1.i32().unwrap(), 2);
        assert_eq!(r1.i32().unwrap(), 12);
        assert_eq!(r1.u32().unwrap(), proto::wl_shm::FORMAT_ARGB8888);

        // 3. wl_shm_pool::destroy
        assert_eq!(msgs[2].object_id, pool_id);
        assert_eq!(msgs[2].opcode, proto::wl_shm_pool::req::DESTROY);

        // Verify memfd contents.
        let mut file = File::from(received_fd);
        let mut raw = Vec::new();
        file.read_to_end(&mut raw).unwrap();
        assert_eq!(raw.len(), 24);
        for chunk in raw.chunks_exact(4) {
            assert_eq!(u32::from_ne_bytes(chunk.try_into().unwrap()), expected_pixel);
        }
    }

    #[test]
    fn shm_capture_buffer_converts_xrgb8888_and_argb8888_to_straight_rgba() {
        let (a, b) = UnixStream::pair().unwrap();
        let mut client = WaylandSocket::from_stream(a);
        let mut server = WaylandSocket::from_stream(b);

        // 1. XRGB8888 (2x1): alpha byte ignored, output alpha is 255.
        let xrgb =
            ShmCaptureBuffer::create(&mut client, 5, 2, 1, proto::wl_shm::FORMAT_XRGB8888).unwrap();
        unsafe {
            let pixels = std::slice::from_raw_parts_mut(xrgb.ptr, xrgb.len);
            // Pixel 0: BGRA = [0x11, 0x22, 0x33, 0x00] -> RGBA [0x33, 0x22, 0x11, 0xFF]
            pixels[0..4].copy_from_slice(&[0x11, 0x22, 0x33, 0x00]);
            // Pixel 1: BGRA = [0xAA, 0xBB, 0xCC, 0x42] -> RGBA [0xCC, 0xBB, 0xAA, 0xFF]
            pixels[4..8].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0x42]);
        }
        assert_eq!(xrgb.read_rgba(), vec![0x33, 0x22, 0x11, 0xFF, 0xCC, 0xBB, 0xAA, 0xFF]);

        // 2. ARGB8888 (3x1): alpha == 0, alpha == 255, and translucent un-premultiplication.
        let argb =
            ShmCaptureBuffer::create(&mut client, 5, 3, 1, proto::wl_shm::FORMAT_ARGB8888).unwrap();
        unsafe {
            let pixels = std::slice::from_raw_parts_mut(argb.ptr, argb.len);
            // Pixel 0: a == 0 -> [0, 0, 0, 0] even if RGB non-zero.
            pixels[0..4].copy_from_slice(&[0x10, 0x20, 0x30, 0x00]);
            // Pixel 1: a == 255 -> straight [r, g, b, 255].
            pixels[4..8].copy_from_slice(&[0x11, 0x22, 0x33, 0xFF]);
            // Pixel 2: premultiplied Rgba::new(0xFF, 0x80, 0x40, 0x80) -> BGRA [0x20, 0x40, 0x80, 0x80]
            pixels[8..12].copy_from_slice(&[0x20, 0x40, 0x80, 0x80]);
        }
        assert_eq!(
            argb.read_rgba(),
            vec![
                0x00, 0x00, 0x00, 0x00, // a == 0
                0x33, 0x22, 0x11, 0xFF, // a == 255
                0xFF, 0x80, 0x40, 0x80, // un-premultiplied
            ]
        );

        client.flush().unwrap();
        let msgs = server.read_messages().unwrap();
        assert_eq!(msgs.len(), 6);
        assert!(ShmCaptureBuffer::create(&mut client, 5, 1, 1, 99).is_err());
    }

    #[test]
    fn shm_capture_buffer_downsamples_large_xrgb_and_argb_frames() {
        let (a, _b) = UnixStream::pair().unwrap();
        let mut client = WaylandSocket::from_stream(a);

        // 1. Passthrough when within bounds or when max bounds are zero.
        let small =
            ShmCaptureBuffer::create(&mut client, 5, 4, 2, proto::wl_shm::FORMAT_XRGB8888).unwrap();
        unsafe {
            let pixels = std::slice::from_raw_parts_mut(small.ptr, small.len);
            for (i, chunk) in pixels.chunks_exact_mut(4).enumerate() {
                chunk.copy_from_slice(&[i as u8, (i * 2) as u8, (i * 3) as u8, 0x77]);
            }
        }
        let full = small.read_rgba();
        assert_eq!(small.read_rgba_downsampled(680, 400), (4, 2, full.clone()));
        assert_eq!(small.read_rgba_downsampled(0, 400), (4, 2, full.clone()));
        assert_eq!(small.read_rgba_downsampled(680, 0), (4, 2, full));

        // 2. Large 1920x1080 XRGB8888 frame downsampled into (680, 400) -> 680x383.
        let xrgb =
            ShmCaptureBuffer::create(&mut client, 5, 1920, 1080, proto::wl_shm::FORMAT_XRGB8888)
                .unwrap();
        unsafe {
            let pixels = std::slice::from_raw_parts_mut(xrgb.ptr, xrgb.len);
            for y in 0..1080usize {
                for x in 0..1920usize {
                    let off = (y * 1920 + x) * 4;
                    pixels[off] = (x & 0xFF) as u8;
                    pixels[off + 1] = (y & 0xFF) as u8;
                    pixels[off + 2] = ((x ^ y) & 0xFF) as u8;
                    pixels[off + 3] = 0x33;
                }
            }
        }
        let (dw, dh, xrgb_out) = xrgb.read_rgba_downsampled(680, 400);
        assert_eq!((dw, dh), (680, 383));
        assert_eq!(xrgb_out.len(), 680 * 383 * 4);
        for y in 0..dh as usize {
            let src_y = (y * 1080) / dh as usize;
            for x in 0..dw as usize {
                let src_x = (x * 1920) / dw as usize;
                let off = (y * dw as usize + x) * 4;
                assert_eq!(
                    &xrgb_out[off..off + 4],
                    &[
                        ((src_x ^ src_y) & 0xFF) as u8,
                        (src_y & 0xFF) as u8,
                        (src_x & 0xFF) as u8,
                        255
                    ]
                );
            }
        }

        // 3. Portrait 800x1200 ARGB8888 frame downsampled into (680, 400) -> 267x400,
        // verifying alpha == 0, alpha == 255, and translucent un-premultiplication.
        let argb =
            ShmCaptureBuffer::create(&mut client, 5, 800, 1200, proto::wl_shm::FORMAT_ARGB8888)
                .unwrap();
        unsafe {
            let pixels = std::slice::from_raw_parts_mut(argb.ptr, argb.len);
            for y in 0..1200usize {
                for x in 0..800usize {
                    let off = (y * 800 + x) * 4;
                    let px = match (x + y) % 3 {
                        0 => [0x10, 0x20, 0x30, 0x00],
                        1 => [0x11, 0x22, 0x33, 0xFF],
                        _ => [0x20, 0x40, 0x80, 0x80],
                    };
                    pixels[off..off + 4].copy_from_slice(&px);
                }
            }
        }
        let (adw, adh, argb_out) = argb.read_rgba_downsampled(680, 400);
        assert_eq!((adw, adh), (267, 400));
        assert_eq!(argb_out.len(), 267 * 400 * 4);
        for y in 0..adh as usize {
            let src_y = (y * 1200) / adh as usize;
            for x in 0..adw as usize {
                let src_x = (x * 800) / adw as usize;
                let off = (y * adw as usize + x) * 4;
                let expected = match (src_x + src_y) % 3 {
                    0 => [0x00, 0x00, 0x00, 0x00],
                    1 => [0x33, 0x22, 0x11, 0xFF],
                    _ => [0xFF, 0x80, 0x40, 0x80],
                };
                assert_eq!(&argb_out[off..off + 4], &expected);
            }
        }
    }
}
