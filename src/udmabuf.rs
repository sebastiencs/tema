use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// Linux UAPI `struct udmabuf_create` (`linux/udmabuf.h`).
#[repr(C)]
struct UdmabufCreate {
    memfd: u32,
    flags: u32,
    offset: u64,
    size: u64,
}

const UDMABUF_FLAGS_CLOEXEC: u32 = 0x01;
nix::ioctl_write_ptr!(udmabuf_create_ioctl, b'u', 0x42, UdmabufCreate);

/// Host page size (`sysconf(_SC_PAGESIZE)`), falling back to 4096.
pub(crate) fn host_page_size() -> usize {
    let val = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    usize::try_from(val)
        .ok()
        .filter(|size| size.is_power_of_two())
        .unwrap_or(4096)
}

/// Compute the page-aligned enclosing `(aligned_offset, aligned_size, sub_offset)` for a
/// buffer slice `(offset, len)` inside a sealed memfd of size `mem_len`, or `None` if
/// `offset + len` overflows or `aligned_offset + aligned_size > mem_len`.
pub(crate) fn aligned_udmabuf_range(
    offset: usize,
    len: usize,
    mem_len: usize,
    page_size: usize,
) -> Option<(usize, usize, usize)> {
    if !page_size.is_power_of_two() || page_size < 4096 || len == 0 {
        return None;
    }
    let aligned_offset = offset & !(page_size - 1);
    let sub_offset = offset - aligned_offset;
    let end = offset.checked_add(len)?;
    let aligned_end = end.checked_next_multiple_of(page_size)?;
    if aligned_end > mem_len {
        return None;
    }
    Some((aligned_offset, aligned_end - aligned_offset, sub_offset))
}

#[derive(Debug, Default)]
enum UdmabufOpenState {
    #[default]
    Unopened,
    Available(OwnedFd),
    Unavailable,
}

/// Lazy `/dev/udmabuf` device holder owned by `State`.
#[derive(Debug, Default)]
pub(crate) struct UdmabufHolder {
    state: std::cell::RefCell<UdmabufOpenState>,
}

impl UdmabufHolder {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Create a `dma-buf` fd covering `offset..offset + size` of an `F_SEAL_SHRINK` memfd.
    /// Lazily opens `/dev/udmabuf` on first call; caches unavailability on non-transient open errors.
    pub(crate) fn create_dmabuf(&self, memfd: &OwnedFd, offset: u64, size: u64) -> Option<OwnedFd> {
        let mut state = self.state.borrow_mut();
        if matches!(*state, UdmabufOpenState::Unopened) {
            let open_result = loop {
                let fd = unsafe {
                    libc::open(c"/dev/udmabuf".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC)
                };
                if fd >= 0 {
                    break Ok(fd);
                }
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::Interrupted {
                    break Err(err);
                }
            };
            match open_result {
                Ok(fd) => {
                    log::info!("Opened /dev/udmabuf for SHM zero-copy / direct DMA");
                    *state = UdmabufOpenState::Available(unsafe { OwnedFd::from_raw_fd(fd) });
                }
                Err(err) => {
                    log::warn!("/dev/udmabuf unavailable ({err}); using CPU SHM upload fallback");
                    *state = UdmabufOpenState::Unavailable;
                }
            }
        }
        let UdmabufOpenState::Available(ref dev_fd) = *state else {
            return None;
        };
        if size == 0 {
            return None;
        }
        let memfd_raw = u32::try_from(memfd.as_raw_fd()).ok()?;
        let cmd = UdmabufCreate { memfd: memfd_raw, flags: UDMABUF_FLAGS_CLOEXEC, offset, size };
        match unsafe { udmabuf_create_ioctl(dev_fd.as_raw_fd(), &cmd) } {
            Ok(fd) if fd >= 0 => Some(unsafe { OwnedFd::from_raw_fd(fd) }),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{aligned_udmabuf_range, host_page_size};

    #[test]
    fn aligned_udmabuf_range_handles_page_boundaries_sub_offset_and_oob() {
        let page = host_page_size();
        assert!(page.is_power_of_two() && page >= 4096);

        // Exact page-aligned range.
        assert_eq!(aligned_udmabuf_range(0, 4096, 4096, 4096), Some((0, 4096, 0)));

        // Sub-page offset inside the first page.
        assert_eq!(aligned_udmabuf_range(256, 1024, 4096, 4096), Some((0, 4096, 256)));

        // Range crossing a page boundary.
        assert_eq!(aligned_udmabuf_range(4000, 500, 8192, 4096), Some((0, 8192, 4000)));

        // Non-zero aligned base page with sub-page offset.
        assert_eq!(aligned_udmabuf_range(4096 + 512, 1024, 8192, 4096), Some((4096, 4096, 512)));

        // Larger host page size (e.g., 16 KiB).
        assert_eq!(
            aligned_udmabuf_range(16384 + 512, 1024, 32768, 16384),
            Some((16384, 16384, 512))
        );

        // Out-of-bounds after rounding end up to page boundary.
        assert_eq!(aligned_udmabuf_range(0, 1024, 2048, 4096), None);
        assert_eq!(aligned_udmabuf_range(4096, 1024, 4096 + 1024, 4096), None);

        // Overflow and degenerate inputs.
        assert_eq!(aligned_udmabuf_range(usize::MAX - 10, 100, usize::MAX, 4096), None);
        assert_eq!(aligned_udmabuf_range(0, 0, 4096, 4096), None);
        assert_eq!(aligned_udmabuf_range(0, 1024, 4096, 0), None);
        assert_eq!(aligned_udmabuf_range(0, 1024, 4096, 3000), None);
        assert_eq!(aligned_udmabuf_range(0, 1024, 4096, 2048), None);
    }
}
