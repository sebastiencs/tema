use std::{
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    ptr::NonNull,
    rc::Rc,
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
    fd: Rc<OwnedFd>,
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
        let mem = SharedMemory::try_mmap(fd.as_raw_fd(), size)?;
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

                let raw_fd = this.rref(state).fd.as_raw_fd();
                match SharedMemory::try_mmap(raw_fd, size) {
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

#[derive(Debug)]
pub struct SharedMemory {
    ptr: NonNull<u8>,
    length: usize,
    /// Entry in the `SIGBUS` handler's registry, from `mmap` to `munmap`. `None` for
    /// `F_SEAL_SHRINK` memfds already at least `length` bytes.
    ///
    /// SAFETY invariant: `SharedMemory` is `Rc` (`!Send`) and must remain confined to the
    /// runner thread so `unregister` + `munmap` cannot race with a concurrent fault on the
    /// same pool.
    registration: Option<&'static crate::shm_sigbus::Mapping>,
}

impl Drop for SharedMemory {
    fn drop(&mut self) {
        if let Some(reg) = self.registration {
            crate::shm_sigbus::unregister(reg);
        }
        if let Err(e) = sys::munmap(self.ptr, self.length) {
            log::error!("Failed to unmap SharedMemory: {:?}", e);
        }
    }
}

impl SharedMemory {
    pub(crate) fn try_mmap(fd: RawFd, size: usize) -> std::io::Result<Rc<Self>> {
        let ptr = sys::mmap(fd, size)?;
        let registration = if is_shrink_sealed_at_least(fd, size) {
            None
        } else {
            Some(crate::shm_sigbus::register(ptr.as_ptr() as usize, size))
        };
        Ok(Rc::new(Self { ptr, length: size, registration }))
    }

    pub(crate) fn faulted(&self) -> bool {
        self.registration
            .is_some_and(crate::shm_sigbus::Mapping::faulted)
    }

    #[cfg(test)]
    pub(crate) fn is_registered_for_sigbus(&self) -> bool {
        self.registration.is_some()
    }

    pub fn slice(self: Rc<Self>) -> SliceSharedMemory {
        let length = self.length;
        self.slice_at(0, length)
    }

    pub(crate) fn len(&self) -> usize {
        self.length
    }

    pub(crate) fn bytes_at(&self, offset: usize, length: usize) -> &[u8] {
        assert!(offset
            .checked_add(length)
            .is_some_and(|end| end <= self.length));
        unsafe {
            std::ptr::NonNull::slice_from_raw_parts(self.ptr.byte_add(offset), length).as_ref()
        }
    }

    pub(crate) fn bytes_at_mut(&self, offset: usize, length: usize) -> &mut [u8] {
        assert!(offset
            .checked_add(length)
            .is_some_and(|end| end <= self.length));
        unsafe {
            std::ptr::NonNull::slice_from_raw_parts(self.ptr.byte_add(offset), length).as_mut()
        }
    }

    pub fn slice_at(self: Rc<Self>, offset: usize, length: usize) -> SliceSharedMemory {
        assert!(offset
            .checked_add(length)
            .is_some_and(|end| end <= self.length));
        SliceSharedMemory { mem: self.clone(), offset, length }
    }
}

#[cfg(test)]
pub(crate) fn shared_memory_from_bytes(bytes: &[u8]) -> Rc<SharedMemory> {
    let size = bytes.len().max(1);
    let name = std::ffi::CString::new("cursor-test-shm").unwrap();
    let raw_fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    assert!(raw_fd >= 0, "memfd_create failed: {:?}", std::io::Error::last_os_error());
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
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
        unsafe { self.mem.ptr.byte_add(self.offset) }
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
