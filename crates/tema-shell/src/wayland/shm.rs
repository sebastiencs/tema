use std::{ffi::CStr, os::fd::AsRawFd};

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

impl ShmBuffer {
    pub fn create_solid(
        socket: &mut WaylandSocket,
        wl_shm_id: u32,
        width: u32,
        height: u32,
        color: Rgba,
    ) -> Result<Self, WireError> {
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

        let fd = memfd_create(
            CStr::from_bytes_with_nul(b"tema-shell-shm\0").unwrap(),
            MFdFlags::MFD_CLOEXEC,
        )
        .map_err(std::io::Error::from)?;
        let size = byte_len as usize;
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

        {
            let _guard = MmapGuard { ptr, len: size };
            let pixel = premultiply_argb8888(color);
            let pixel_count = (width as usize) * (height as usize);
            let pixels = unsafe { std::slice::from_raw_parts_mut(ptr.cast::<u32>(), pixel_count) };
            pixels.fill(pixel);
        }

        let pool_id = socket.alloc_id();
        let buffer_id = socket.alloc_id();

        socket.send(proto::wl_shm::create_pool(wl_shm_id, pool_id, &fd, size_i32)?);
        socket.send(proto::wl_shm_pool::create_buffer(
            pool_id,
            buffer_id,
            0,
            width_i32,
            height_i32,
            stride_i32,
            proto::wl_shm::FORMAT_ARGB8888,
        ));
        socket.send(proto::wl_shm_pool::destroy(pool_id));

        Ok(Self { buffer_id, width, height, busy: false })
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
}
