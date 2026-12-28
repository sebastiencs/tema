use std::{
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd},
    ptr::NonNull,
    rc::Rc,
    sync::Arc,
};

use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{wl_shm, wl_shm_pool, WaylandId, WlShmPoolId},
    state::State,
    wayland_objects::{
        wl_buffer::{NewWlBufferParams, WlBuffer},
        wl_display::WlDisplay,
        wl_shm::SHM_FORMATS,
    },
};

#[derive(Debug)]
pub struct WlShmPool {
    id: WlShmPoolId,
    fd: Arc<OwnedFd>,
    size: usize,
    mem: Rc<SharedMemory>,
    /// `wl_shm` version that created this pool. Pool error codes exist from version 3.
    shm_version: u32,
}

impl WlShmPool {
    /// Maps `size` bytes of `fd`. Fails when the fd cannot be mapped
    /// read-write, which is the client's `wl_shm.invalid_fd` error.
    pub fn new(
        id: WlShmPoolId,
        fd: Rc<OwnedFd>,
        size: usize,
        shm_version: u32,
    ) -> std::io::Result<Self> {
        let fd = Arc::new(fd.as_fd().try_clone_to_owned()?);
        let mem = SharedMemory::try_mmap_fd(Arc::clone(&fd), size)?;
        Ok(Self { id, fd, size, mem, shm_version })
    }

    fn format_error(&self) -> u32 {
        if self.shm_version >= 3 {
            wl_shm_pool::Error::InvalidFormat as u32
        } else {
            wl_shm::Error::InvalidFormat as u32
        }
    }

    fn stride_error(&self) -> u32 {
        if self.shm_version >= 3 {
            wl_shm_pool::Error::InvalidStride as u32
        } else {
            wl_shm::Error::InvalidStride as u32
        }
    }

    fn validate_create_buffer(
        &self,
        offset: i32,
        width: i32,
        height: i32,
        stride: i32,
        format_bpp: usize,
    ) -> Result<(), ()> {
        let offset = usize::try_from(offset).map_err(|_| ())?;
        let width = usize::try_from(width).map_err(|_| ())?;
        let height = usize::try_from(height).map_err(|_| ())?;
        let stride = usize::try_from(stride).map_err(|_| ())?;

        if width == 0 || height == 0 || stride == 0 {
            return Err(());
        }

        let min_stride = width.checked_mul(format_bpp).ok_or(())?;
        if stride < min_stride {
            return Err(());
        }

        let bytes = stride.checked_mul(height).ok_or(())?;
        let end = offset.checked_add(bytes).ok_or(())?;
        if end > self.size {
            return Err(());
        }

        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn memory_for_tests(&self) -> Rc<SharedMemory> {
        self.mem.clone()
    }
}

impl WaylandObject for WlShmPool {
    fn wayland_id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        this: Resolved<Self::Id>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use wl_shm_pool::Request::*;

        if this.rref(state).mem.faulted() {
            client.protocol_violation_disconnect(
                dispatcher,
                this.wayland_id().into(),
                wl_shm::Error::InvalidFd as u32,
                "error accessing SHM pool",
            );
            return Ok(());
        }

        match client.parse::<Self>(req, dispatcher)? {
            CreateBuffer { id, offset, width, height, stride, format } => {
                let Some(format) = SHM_FORMATS
                    .iter()
                    .find(|f| f.wayland_shm_id == Some(format))
                    .copied()
                    .filter(|format| super::wl_shm::shm_format_supported(state, format))
                else {
                    let error = this.rref(state).format_error();
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        error,
                        "invalid SHM buffer format",
                    );
                    return Ok(());
                };
                if this
                    .rref(state)
                    .validate_create_buffer(offset, width, height, stride, format.bpp as usize)
                    .is_err()
                {
                    let error = this.rref(state).stride_error();
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        error,
                        "invalid SHM buffer parameters",
                    );
                    return Ok(());
                }
                let mem = this.rref(state).mem.clone();
                let wl_buffer = match WlBuffer::new(NewWlBufferParams {
                    id,
                    offset,
                    width,
                    height,
                    stride,
                    format,
                    mem,
                }) {
                    Ok(b) => b,
                    Err(_) => {
                        let error = this.rref(state).stride_error();
                        client.send_protocol_error(
                            dispatcher,
                            this.wayland_id().into(),
                            error,
                            "invalid SHM buffer parameters",
                        );
                        return Ok(());
                    }
                };
                client.insert_object(state, wl_buffer);
            }
            Destroy => {
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            Resize { size } => {
                if size <= 0 {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        wl_shm::Error::InvalidStride as u32,
                        "invalid SHM pool size",
                    );
                    return Ok(());
                }

                let size = usize::try_from(size).unwrap();
                let current_size = this.rref(state).size;
                if size < current_size {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        wl_shm::Error::InvalidStride as u32,
                        "shrinking a SHM pool is forbidden",
                    );
                    return Ok(());
                }

                if size == current_size {
                    return Ok(());
                }

                let fd = Arc::clone(&this.rref(state).fd);
                match SharedMemory::try_mmap_fd(fd, size) {
                    Ok(mem) => {
                        let pool = this.ref_mut(state);
                        pool.mem = mem;
                        pool.size = size;
                    }
                    Err(err) => {
                        log::warn!("failed to resize SHM pool {:?}: {:?}", this.wayland_id(), err);
                        client.send_protocol_error(
                            dispatcher,
                            this.wayland_id().into(),
                            wl_shm::Error::InvalidFd as u32,
                            "failed to resize SHM pool mapping",
                        );
                    }
                }
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(WlShmPool);

/// Returns true when `fd` carries `F_SEAL_SHRINK` and is already at least `size` bytes,
/// so accesses within `0..size` can never fault past EOF.
fn is_shrink_sealed_at_least(fd: RawFd, size: usize) -> bool {
    let seals = unsafe { libc::fcntl(fd, libc::F_GET_SEALS) };
    if seals < 0 || (seals & libc::F_SEAL_SHRINK) == 0 {
        return false;
    }
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } < 0 {
        return false;
    }
    usize::try_from(stat.st_size).is_ok_and(|file_size| file_size >= size)
}

/// A read-safe `mmap` of an `F_SEAL_SHRINK` memfd whose file size is at least `length` bytes.
///
/// Safe to share across threads (`Send + Sync`) because the file cannot shrink past `length`,
/// so reads within `0..length` can never raise `SIGBUS`, and `munmap` only runs when the last
/// `Arc<SealedMapping>` drops.
#[derive(Debug)]
pub(crate) struct SealedMapping {
    ptr: NonNull<u8>,
    length: usize,
}

unsafe impl Send for SealedMapping {}
unsafe impl Sync for SealedMapping {}

impl Drop for SealedMapping {
    fn drop(&mut self) {
        if let Err(e) = sys::munmap(self.ptr, self.length) {
            log::error!("Failed to unmap SealedMapping: {:?}", e);
        }
    }
}

impl SealedMapping {
    pub(crate) fn bytes_at(&self, offset: usize, length: usize) -> &[u8] {
        assert!(offset
            .checked_add(length)
            .is_some_and(|end| end <= self.length));
        unsafe {
            std::ptr::NonNull::slice_from_raw_parts(self.ptr.byte_add(offset), length).as_ref()
        }
    }
}

/// A `SIGBUS`-guarded `mmap` of an unsealed SHM pool fd.
///
/// Safe to share across threads (`Send + Sync`) because `registration` remains active in
/// [`crate::shm_sigbus`] for the entire lifetime of this `Arc<UnsealedMapping>`, and
/// `unregister` + `munmap` only run in `Drop` after the last reader (main thread and all
/// `CpuWorker` jobs) has dropped it.
#[derive(Debug)]
pub(crate) struct UnsealedMapping {
    ptr: NonNull<u8>,
    length: usize,
    registration: &'static crate::shm_sigbus::Mapping,
}

unsafe impl Send for UnsealedMapping {}
unsafe impl Sync for UnsealedMapping {}

impl Drop for UnsealedMapping {
    fn drop(&mut self) {
        crate::shm_sigbus::unregister(self.registration);
        if let Err(e) = sys::munmap(self.ptr, self.length) {
            log::error!("Failed to unmap UnsealedMapping: {:?}", e);
        }
    }
}

impl UnsealedMapping {
    pub(crate) fn bytes_at(&self, offset: usize, length: usize) -> &[u8] {
        assert!(offset
            .checked_add(length)
            .is_some_and(|end| end <= self.length));
        unsafe {
            std::ptr::NonNull::slice_from_raw_parts(self.ptr.byte_add(offset), length).as_ref()
        }
    }

    pub(crate) fn faulted(&self) -> bool {
        self.registration.faulted()
    }
}

/// Thread-safe (`Send + Sync`) handle for reading a `wl_shm` buffer's pixels on `CpuWorker`.
/// Outlives both `WlShmPool` and `WlBuffer`.
#[derive(Clone, Debug)]
pub(crate) enum ShmReadBacking {
    /// `F_SEAL_SHRINK` memfd >= `offset + length`: safe for direct off-thread `memcpy`.
    Sealed { mapping: Arc<SealedMapping>, offset: usize, length: usize },
    /// Unsealed SHM pool `mmap` guarded by [`crate::shm_sigbus`]: safe for direct off-thread
    /// `memcpy`; callers must check `mapping.faulted()` and treat faults as truncation.
    Unsealed { mapping: Arc<UnsealedMapping>, offset: usize, length: usize },
}

impl ShmReadBacking {
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Sealed { length, .. } | Self::Unsealed { length, .. } => *length,
        }
    }
}

#[derive(Debug)]
enum SharedMemoryBacking {
    Sealed { mapping: Arc<SealedMapping>, fd: Arc<OwnedFd> },
    Unsealed { mapping: Arc<UnsealedMapping> },
}

#[derive(Debug)]
pub struct SharedMemory {
    backing: SharedMemoryBacking,
}

impl SharedMemory {
    pub(crate) fn try_mmap(fd: RawFd, size: usize) -> std::io::Result<Rc<Self>> {
        let owned = unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?;
        Self::try_mmap_fd(Arc::new(owned), size)
    }

    pub(crate) fn try_mmap_fd(fd: Arc<OwnedFd>, size: usize) -> std::io::Result<Rc<Self>> {
        let ptr = sys::mmap(fd.as_raw_fd(), size)?;
        let backing = if is_shrink_sealed_at_least(fd.as_raw_fd(), size) {
            SharedMemoryBacking::Sealed {
                mapping: Arc::new(SealedMapping { ptr, length: size }),
                fd,
            }
        } else {
            let _ = crate::shm_sigbus::install();
            let registration = crate::shm_sigbus::register(ptr.as_ptr() as usize, size);
            SharedMemoryBacking::Unsealed {
                mapping: Arc::new(UnsealedMapping { ptr, length: size, registration }),
            }
        };
        Ok(Rc::new(Self { backing }))
    }

    fn ptr(&self) -> NonNull<u8> {
        match &self.backing {
            SharedMemoryBacking::Sealed { mapping, .. } => mapping.ptr,
            SharedMemoryBacking::Unsealed { mapping } => mapping.ptr,
        }
    }

    pub(crate) fn faulted(&self) -> bool {
        match &self.backing {
            SharedMemoryBacking::Sealed { .. } => false,
            SharedMemoryBacking::Unsealed { mapping } => mapping.faulted(),
        }
    }

    pub(crate) fn sealed_fd(&self) -> Option<&Arc<OwnedFd>> {
        match &self.backing {
            SharedMemoryBacking::Sealed { fd, .. } => Some(fd),
            SharedMemoryBacking::Unsealed { .. } => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_registered_for_sigbus(&self) -> bool {
        matches!(self.backing, SharedMemoryBacking::Unsealed { .. })
    }

    pub fn slice(self: Rc<Self>) -> SliceSharedMemory {
        let length = self.len();
        self.slice_at(0, length)
    }

    pub(crate) fn len(&self) -> usize {
        match &self.backing {
            SharedMemoryBacking::Sealed { mapping, .. } => mapping.length,
            SharedMemoryBacking::Unsealed { mapping } => mapping.length,
        }
    }

    pub(crate) fn bytes_at(&self, offset: usize, length: usize) -> &[u8] {
        assert!(offset
            .checked_add(length)
            .is_some_and(|end| end <= self.len()));
        unsafe {
            std::ptr::NonNull::slice_from_raw_parts(self.ptr().byte_add(offset), length).as_ref()
        }
    }

    pub(crate) fn bytes_at_mut(&self, offset: usize, length: usize) -> &mut [u8] {
        assert!(offset
            .checked_add(length)
            .is_some_and(|end| end <= self.len()));
        unsafe {
            std::ptr::NonNull::slice_from_raw_parts(self.ptr().byte_add(offset), length).as_mut()
        }
    }

    pub fn slice_at(self: Rc<Self>, offset: usize, length: usize) -> SliceSharedMemory {
        assert!(offset
            .checked_add(length)
            .is_some_and(|end| end <= self.len()));
        SliceSharedMemory { mem: self.clone(), offset, length }
    }

    pub(crate) fn read_backing(&self, offset: usize, length: usize) -> ShmReadBacking {
        assert!(offset
            .checked_add(length)
            .is_some_and(|end| end <= self.len()));
        match &self.backing {
            SharedMemoryBacking::Sealed { mapping, .. } => {
                ShmReadBacking::Sealed { mapping: Arc::clone(mapping), offset, length }
            }
            SharedMemoryBacking::Unsealed { mapping } => {
                ShmReadBacking::Unsealed { mapping: Arc::clone(mapping), offset, length }
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn shared_memory_from_bytes(bytes: &[u8]) -> Rc<SharedMemory> {
    let size = bytes.len().max(1);
    let name = std::ffi::CString::new("cursor-test-shm").unwrap();
    let raw_fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    assert!(raw_fd >= 0, "memfd_create failed: {:?}", std::io::Error::last_os_error());
    let fd = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(raw_fd) };
    let truncate_result = unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) };
    assert_eq!(truncate_result, 0, "ftruncate failed: {:?}", std::io::Error::last_os_error());
    let write_result = unsafe { libc::write(fd.as_raw_fd(), bytes.as_ptr().cast(), bytes.len()) };
    assert!(write_result >= 0, "write failed: {:?}", std::io::Error::last_os_error());
    SharedMemory::try_mmap(fd.as_raw_fd(), size).unwrap()
}

#[derive(Debug)]
pub struct SliceSharedMemory {
    mem: Rc<SharedMemory>,
    offset: usize,
    length: usize,
}

impl SliceSharedMemory {
    pub fn as_ptr(&self) -> *mut u8 {
        self.ptr().as_ptr()
    }

    pub fn ptr(&self) -> NonNull<u8> {
        unsafe { self.mem.ptr().byte_add(self.offset) }
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        unsafe { NonNull::slice_from_raw_parts(self.ptr(), self.length).as_ref() }
    }
}

pub mod sys {
    use super::*;

    pub fn mmap(fd: RawFd, size: usize) -> std::io::Result<NonNull<u8>> {
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };

        if ptr == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }

        Ok(NonNull::new(ptr as *mut _).unwrap())
    }

    pub fn munmap<T>(ptr: NonNull<T>, size: usize) -> std::io::Result<()> {
        let res = unsafe { libc::munmap(ptr.as_ptr() as *mut core::ffi::c_void, size) };

        if res == -1 {
            return Err(std::io::Error::last_os_error());
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    use super::{SharedMemory, ShmReadBacking};

    fn create_memfd_with_bytes(bytes: &[u8], flags: libc::c_uint) -> OwnedFd {
        let name = std::ffi::CString::new("shm-pool-test").unwrap();
        let raw_fd = unsafe { libc::memfd_create(name.as_ptr(), flags) };
        assert!(raw_fd >= 0, "memfd_create failed: {:?}", std::io::Error::last_os_error());
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let res = unsafe { libc::ftruncate(fd.as_raw_fd(), bytes.len() as libc::off_t) };
        assert_eq!(res, 0, "ftruncate failed: {:?}", std::io::Error::last_os_error());
        let mut written = 0;
        while written < bytes.len() {
            let n = unsafe {
                libc::write(fd.as_raw_fd(), bytes[written..].as_ptr().cast(), bytes.len() - written)
            };
            assert!(n > 0, "write failed: {:?}", std::io::Error::last_os_error());
            written += n as usize;
        }
        fd
    }

    #[test]
    fn sealed_memfd_produces_sealed_backing_that_outlives_shared_memory() {
        let pattern: Vec<u8> = (0u8..=255).cycle().take(4096).collect();
        let fd = create_memfd_with_bytes(&pattern, libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING);
        let seal_res =
            unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) };
        assert_eq!(seal_res, 0, "F_ADD_SEALS failed: {:?}", std::io::Error::last_os_error());

        let mem = SharedMemory::try_mmap(fd.as_raw_fd(), pattern.len()).unwrap();
        assert!(!mem.is_registered_for_sigbus());
        let backing = mem.read_backing(128, 512);
        assert_eq!(backing.len(), 512);
        drop(mem);
        drop(fd);

        let read_bytes = std::thread::spawn(move || match backing {
            ShmReadBacking::Sealed { mapping, offset, length } => {
                mapping.bytes_at(offset, length).to_vec()
            }
            ShmReadBacking::Unsealed { .. } => panic!("expected Sealed backing"),
        })
        .join()
        .unwrap();

        assert_eq!(read_bytes, pattern[128..128 + 512]);
    }

    #[test]
    fn unsealed_memfd_produces_unsealed_backing_that_outlives_shared_memory() {
        let pattern: Vec<u8> = (0u8..=255).rev().cycle().take(4096).collect();
        let fd = create_memfd_with_bytes(&pattern, libc::MFD_CLOEXEC);

        let mem = SharedMemory::try_mmap(fd.as_raw_fd(), pattern.len()).unwrap();
        assert!(mem.is_registered_for_sigbus());
        let backing = mem.read_backing(64, 256);
        assert_eq!(backing.len(), 256);
        drop(mem);
        drop(fd);

        let read_bytes = std::thread::spawn(move || match backing {
            ShmReadBacking::Unsealed { mapping, offset, length } => {
                assert!(!mapping.faulted());
                mapping.bytes_at(offset, length).to_vec()
            }
            ShmReadBacking::Sealed { .. } => panic!("expected Unsealed backing"),
        })
        .join()
        .unwrap();

        assert_eq!(read_bytes, pattern[64..64 + 256]);
    }
}
