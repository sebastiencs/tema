use std::{
    collections::HashMap,
    io,
    os::fd::{AsRawFd, BorrowedFd, RawFd},
    ptr::{self, NonNull},
    rc::Rc,
    time::Duration,
};

use super::{
    device::{AmdGpuDevice, Gfx11DeviceInfo},
    ioctl::{
        gem_close, gem_create, gem_mmap_offset, gem_va, monotonic_deadline_nsec,
        prime_fd_to_handle, syncobj_create, syncobj_timeline_wait, AMDGPU_GEM_CREATE_CPU_GTT_USWC,
        AMDGPU_GEM_CREATE_NO_CPU_ACCESS, AMDGPU_GEM_CREATE_UNCACHED,
        AMDGPU_GEM_CREATE_VM_ALWAYS_VALID, AMDGPU_GEM_DOMAIN_DOORBELL, AMDGPU_GEM_DOMAIN_GTT,
        AMDGPU_GEM_DOMAIN_VRAM, AMDGPU_VA_OP_MAP, AMDGPU_VA_OP_UNMAP, AMDGPU_VM_MTYPE_DEFAULT,
        AMDGPU_VM_MTYPE_UC, AMDGPU_VM_PAGE_EXECUTABLE, AMDGPU_VM_PAGE_READABLE,
        AMDGPU_VM_PAGE_WRITEABLE, DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL,
        DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT,
    },
    va::{checked_align_up, VaAllocator, VaZone},
};

pub(crate) const GFX11_FOREIGN_VA_ALIGN_BYTES: u64 = 256 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BoDomain {
    Vram,
    GttWriteCombined,
    GttCacheable,
    GttUncached,
    VramUncached,
    Doorbell,
}

#[derive(Clone, Copy)]
struct BoDomainSpec {
    domains: u64,
    domain_flags: u64,
    va_mtype: u32,
    vm_mapped: bool,
    cpu_map_allowed: bool,
}

impl BoDomain {
    const fn spec(self) -> BoDomainSpec {
        match self {
            Self::Vram => BoDomainSpec {
                domains: AMDGPU_GEM_DOMAIN_VRAM,
                domain_flags: AMDGPU_GEM_CREATE_VM_ALWAYS_VALID | AMDGPU_GEM_CREATE_NO_CPU_ACCESS,
                va_mtype: AMDGPU_VM_MTYPE_DEFAULT,
                vm_mapped: true,
                cpu_map_allowed: false,
            },
            Self::GttWriteCombined => BoDomainSpec {
                domains: AMDGPU_GEM_DOMAIN_GTT,
                domain_flags: AMDGPU_GEM_CREATE_VM_ALWAYS_VALID | AMDGPU_GEM_CREATE_CPU_GTT_USWC,
                va_mtype: AMDGPU_VM_MTYPE_DEFAULT,
                vm_mapped: true,
                cpu_map_allowed: true,
            },
            Self::GttCacheable => BoDomainSpec {
                domains: AMDGPU_GEM_DOMAIN_GTT,
                domain_flags: AMDGPU_GEM_CREATE_VM_ALWAYS_VALID,
                va_mtype: AMDGPU_VM_MTYPE_DEFAULT,
                vm_mapped: true,
                cpu_map_allowed: true,
            },
            Self::GttUncached => BoDomainSpec {
                domains: AMDGPU_GEM_DOMAIN_GTT,
                domain_flags: AMDGPU_GEM_CREATE_VM_ALWAYS_VALID | AMDGPU_GEM_CREATE_UNCACHED,
                va_mtype: AMDGPU_VM_MTYPE_UC,
                vm_mapped: true,
                cpu_map_allowed: true,
            },
            Self::VramUncached => BoDomainSpec {
                domains: AMDGPU_GEM_DOMAIN_VRAM,
                domain_flags: AMDGPU_GEM_CREATE_VM_ALWAYS_VALID
                    | AMDGPU_GEM_CREATE_NO_CPU_ACCESS
                    | AMDGPU_GEM_CREATE_UNCACHED,
                va_mtype: AMDGPU_VM_MTYPE_UC,
                vm_mapped: true,
                cpu_map_allowed: false,
            },
            Self::Doorbell => BoDomainSpec {
                domains: AMDGPU_GEM_DOMAIN_DOORBELL,
                domain_flags: 0,
                va_mtype: 0,
                vm_mapped: false,
                cpu_map_allowed: true,
            },
        }
    }
}

#[derive(Debug)]
pub(crate) struct HandleEntry {
    pub(crate) refcount: usize,
    pub(crate) va: Option<u64>,
    pub(crate) size: u64,
    pub(crate) zone: VaZone,
    pub(crate) is_foreign: bool,
}

#[derive(Debug, Default)]
pub(crate) struct HandleTable {
    entries: HashMap<u32, HandleEntry>,
}

impl HandleTable {
    fn get_mut(&mut self, handle: u32) -> Option<&mut HandleEntry> {
        self.entries.get_mut(&handle)
    }

    fn insert_new(&mut self, handle: u32, entry: HandleEntry) {
        let prev = self.entries.insert(handle, entry);
        debug_assert!(prev.is_none(), "duplicate GEM handle {handle} inserted into HandleTable");
    }

    fn release(&mut self, handle: u32) -> Option<HandleEntry> {
        let entry = self.entries.get_mut(&handle)?;
        if entry.refcount > 1 {
            entry.refcount -= 1;
            return None;
        }
        self.entries.remove(&handle)
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, handle: u32) -> bool {
        self.entries.contains_key(&handle)
    }
}

#[derive(Debug)]
pub(crate) struct GpuMemory {
    pub(crate) va_allocator: VaAllocator,
    pub(crate) handles: HandleTable,
    pub(crate) vm_timeline_syncobj: u32,
    pub(crate) vm_timeline_point: u64,
    pub(crate) page_size: u64,
}

impl GpuMemory {
    pub(crate) fn new(fd: RawFd, info: &Gfx11DeviceInfo) -> Result<Self, String> {
        let page_size = (info.gart_page_size as u64).max(4096);
        if !page_size.is_power_of_two() {
            return Err(format!("GPU page_size ({page_size}) is not a power of two"));
        }

        let va_align = info.virtual_address_alignment as u64;
        let min_align =
            if va_align.is_power_of_two() { va_align.max(page_size) } else { page_size };

        let va_allocator =
            VaAllocator::new(info.virtual_address_offset, info.virtual_address_max, min_align)?;
        let vm_timeline_syncobj = syncobj_create(fd, false)?;

        Ok(Self {
            va_allocator,
            handles: HandleTable::default(),
            vm_timeline_syncobj,
            vm_timeline_point: 0,
            page_size,
        })
    }
}

pub struct GpuBo {
    device: Rc<AmdGpuDevice>,
    handle: u32,
    va: Option<u64>,
    size: u64,
    domain: Option<BoDomain>,
    is_foreign: bool,
    mapped: Option<(NonNull<u8>, usize)>,
}

#[allow(dead_code)]
impl GpuBo {
    pub fn handle(&self) -> u32 {
        self.handle
    }

    pub fn va(&self) -> Option<u64> {
        self.va
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn is_foreign(&self) -> bool {
        self.is_foreign
    }

    pub fn as_slice(&self) -> Option<&[u8]> {
        if self.domain == Some(BoDomain::Doorbell) {
            return None;
        }
        self.mapped
            .map(|(ptr, len)| unsafe { core::slice::from_raw_parts(ptr.as_ptr(), len) })
    }

    pub fn as_mut_slice(&mut self) -> Option<&mut [u8]> {
        if self.domain == Some(BoDomain::Doorbell) {
            return None;
        }
        self.mapped
            .map(|(ptr, len)| unsafe { core::slice::from_raw_parts_mut(ptr.as_ptr(), len) })
    }

    pub fn mapped_ptr(&self) -> Option<*mut u8> {
        self.mapped.map(|(ptr, _)| ptr.as_ptr())
    }
}

impl Drop for GpuBo {
    fn drop(&mut self) {
        if let Some((ptr, len)) = self.mapped.take() {
            let ret = unsafe { libc::munmap(ptr.as_ptr().cast::<libc::c_void>(), len) };
            if ret != 0 {
                log::warn!(
                    "munmap failed for AMDGPU BO handle={}: {}",
                    self.handle,
                    io::Error::last_os_error()
                );
            }
        }

        let removed = self.device.memory.borrow_mut().handles.release(self.handle);
        if let Some(entry) = removed {
            if let Some(va_addr) = entry.va {
                if let Err(err) = gem_va(
                    self.device.raw_fd(),
                    self.handle,
                    AMDGPU_VA_OP_UNMAP,
                    0,
                    va_addr,
                    0,
                    entry.size,
                    0,
                    0,
                ) {
                    log::warn!(
                        "AMDGPU_VA_OP_UNMAP failed for handle={} va={:#x} size={:#x}: {err}",
                        self.handle,
                        va_addr,
                        entry.size
                    );
                }
                self.device
                    .memory
                    .borrow_mut()
                    .va_allocator
                    .free(entry.zone, va_addr, entry.size);
            }
            if let Err(err) = gem_close(self.device.raw_fd(), self.handle) {
                log::warn!("DRM_IOCTL_GEM_CLOSE failed for handle={}: {err}", self.handle);
            }
        }
    }
}

fn map_handle_va(
    device: &AmdGpuDevice,
    handle: u32,
    zone: VaZone,
    size: u64,
    align: u64,
    va_flags: u32,
) -> Result<u64, String> {
    let (va_addr, vm_timeline_syncobj, next_point) = {
        let mut mem = device.memory.borrow_mut();
        let next_point = mem
            .vm_timeline_point
            .checked_add(1)
            .ok_or_else(|| "AMDGPU VM timeline point overflow".to_string())?;
        let va_addr = mem.va_allocator.alloc(zone, size, align)?;
        (va_addr, mem.vm_timeline_syncobj, next_point)
    };

    if let Err(err) = gem_va(
        device.raw_fd(),
        handle,
        AMDGPU_VA_OP_MAP,
        va_flags,
        va_addr,
        0,
        size,
        vm_timeline_syncobj,
        next_point,
    ) {
        // Rollback VA allocation without advancing vm_timeline_point.
        device
            .memory
            .borrow_mut()
            .va_allocator
            .free(zone, va_addr, size);
        return Err(err);
    }

    device.memory.borrow_mut().vm_timeline_point = next_point;
    Ok(va_addr)
}

fn rollback_allocated_bo(device: &AmdGpuDevice, handle: u32, va: Option<(VaZone, u64, u64)>) {
    if let Some((zone, va_addr, size)) = va {
        if let Err(err) =
            gem_va(device.raw_fd(), handle, AMDGPU_VA_OP_UNMAP, 0, va_addr, 0, size, 0, 0)
        {
            log::warn!("rollback AMDGPU_VA_OP_UNMAP failed for handle={handle}: {err}");
        }
        device
            .memory
            .borrow_mut()
            .va_allocator
            .free(zone, va_addr, size);
    }
    if let Err(err) = gem_close(device.raw_fd(), handle) {
        log::warn!("rollback DRM_IOCTL_GEM_CLOSE failed for handle={handle}: {err}");
    }
}

#[allow(dead_code)]
impl AmdGpuDevice {
    pub fn alloc_bo(
        self: &Rc<Self>,
        domain: BoDomain,
        zone: VaZone,
        size: u64,
        align: u64,
        map_cpu: bool,
        executable: bool,
    ) -> Result<GpuBo, String> {
        if size == 0 {
            return Err("BO allocation size must be > 0".to_string());
        }
        if align != 0 && !align.is_power_of_two() {
            return Err(format!("BO alignment ({align}) must be 0 or a power of two"));
        }

        let spec = domain.spec();
        if map_cpu && !spec.cpu_map_allowed {
            return Err(format!("CPU mapping is not allowed for BO domain {domain:?}"));
        }

        let page_size = self.memory.borrow().page_size;
        let bo_align = align.max(page_size);
        let bo_size = checked_align_up(size, page_size)
            .ok_or_else(|| format!("BO size {size:#x} overflows page_size {page_size:#x}"))?;

        let map_len = if map_cpu {
            usize::try_from(bo_size)
                .map_err(|_| format!("BO size {bo_size:#x} exceeds addressable usize"))?
        } else {
            0
        };

        let handle = gem_create(self.raw_fd(), bo_size, bo_align, spec.domains, spec.domain_flags)?;

        let va = if spec.vm_mapped {
            let mut va_flags = AMDGPU_VM_PAGE_READABLE | AMDGPU_VM_PAGE_WRITEABLE | spec.va_mtype;
            if executable {
                va_flags |= AMDGPU_VM_PAGE_EXECUTABLE;
            }
            match map_handle_va(self, handle, zone, bo_size, bo_align, va_flags) {
                Ok(va_addr) => Some(va_addr),
                Err(err) => {
                    rollback_allocated_bo(self, handle, None);
                    return Err(err);
                }
            }
        } else {
            None
        };

        let mapped = if map_cpu {
            let va_rollback = va.map(|va_addr| (zone, va_addr, bo_size));
            let mmap_offset = match gem_mmap_offset(self.raw_fd(), handle) {
                Ok(off) => off,
                Err(err) => {
                    rollback_allocated_bo(self, handle, va_rollback);
                    return Err(err);
                }
            };
            let off = match libc::off_t::try_from(mmap_offset) {
                Ok(off) => off,
                Err(_) => {
                    rollback_allocated_bo(self, handle, va_rollback);
                    return Err(format!(
                        "mmap offset {mmap_offset:#x} overflows libc::off_t for AMDGPU BO handle={handle}"
                    ));
                }
            };
            let ptr = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    map_len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    self.raw_fd(),
                    off,
                )
            };
            if ptr == libc::MAP_FAILED {
                let err = io::Error::last_os_error();
                rollback_allocated_bo(self, handle, va_rollback);
                return Err(format!("mmap failed for AMDGPU BO handle={handle}: {err}"));
            }
            let Some(non_null) = NonNull::new(ptr.cast::<u8>()) else {
                rollback_allocated_bo(self, handle, va_rollback);
                return Err(format!("mmap returned null for AMDGPU BO handle={handle}"));
            };
            Some((non_null, map_len))
        } else {
            None
        };

        self.memory.borrow_mut().handles.insert_new(
            handle,
            HandleEntry { refcount: 1, va, size: bo_size, zone, is_foreign: false },
        );

        Ok(GpuBo {
            device: Rc::clone(self),
            handle,
            va,
            size: bo_size,
            domain: Some(domain),
            is_foreign: false,
            mapped,
        })
    }

    pub fn import_dmabuf_bo(
        self: &Rc<Self>,
        fd: BorrowedFd<'_>,
        min_size: u64,
    ) -> Result<GpuBo, String> {
        let end = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_END) };
        if end < 0 {
            return Err(format!(
                "lseek(SEEK_END) on dma-buf fd failed: {}",
                io::Error::last_os_error()
            ));
        }
        let bo_size = end as u64;
        if bo_size == 0 {
            return Err("dma-buf size reported by lseek(SEEK_END) is 0".to_string());
        }
        if min_size > bo_size {
            return Err(format!(
                "dma-buf size ({bo_size:#x}) is smaller than required min_size ({min_size:#x})"
            ));
        }

        let page_size = self.memory.borrow().page_size;
        if bo_size % page_size != 0 {
            return Err(format!(
                "dma-buf size ({bo_size:#x}) is not aligned to page_size ({page_size:#x})"
            ));
        }
        let map_size = bo_size;

        let handle = prime_fd_to_handle(self.raw_fd(), fd.as_raw_fd())?;

        {
            let mut mem = self.memory.borrow_mut();
            if let Some(entry) = mem.handles.get_mut(handle) {
                if map_size > entry.size {
                    // Do NOT call gem_close(handle): PRIME_FD_TO_HANDLE does not refcount
                    // GEM handles in the kernel, so closing would invalidate the live handle.
                    return Err(format!(
                        "re-imported dma-buf handle {handle} map_size ({map_size:#x}) exceeds existing mapped size ({:#x})",
                        entry.size
                    ));
                }
                entry.refcount += 1;
                return Ok(GpuBo {
                    device: Rc::clone(self),
                    handle,
                    va: entry.va,
                    size: entry.size,
                    domain: None,
                    is_foreign: entry.is_foreign,
                    mapped: None,
                });
            }
        }

        let va_flags = AMDGPU_VM_PAGE_READABLE | AMDGPU_VM_PAGE_WRITEABLE | AMDGPU_VM_MTYPE_DEFAULT;
        let va_align = page_size.max(GFX11_FOREIGN_VA_ALIGN_BYTES);
        let va_addr = match map_handle_va(self, handle, VaZone::Main, map_size, va_align, va_flags)
        {
            Ok(va) => va,
            Err(err) => {
                rollback_allocated_bo(self, handle, None);
                return Err(err);
            }
        };

        self.memory.borrow_mut().handles.insert_new(
            handle,
            HandleEntry {
                refcount: 1,
                va: Some(va_addr),
                size: map_size,
                zone: VaZone::Main,
                is_foreign: true,
            },
        );

        Ok(GpuBo {
            device: Rc::clone(self),
            handle,
            va: Some(va_addr),
            size: map_size,
            domain: None,
            is_foreign: true,
            mapped: None,
        })
    }

    pub fn vm_timeline_syncobj(&self) -> u32 {
        self.memory.borrow().vm_timeline_syncobj
    }

    pub fn latest_vm_timeline_point(&self) -> u64 {
        self.memory.borrow().vm_timeline_point
    }

    pub fn wait_vm_timeline_cpu(&self, timeout: Duration) -> Result<(), String> {
        let (syncobj, point) = {
            let mem = self.memory.borrow();
            (mem.vm_timeline_syncobj, mem.vm_timeline_point)
        };
        if point == 0 {
            return Ok(());
        }

        let deadline = monotonic_deadline_nsec(timeout)?;
        let handles = [syncobj];
        let points = [point];
        let flags = DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT;
        syncobj_timeline_wait(self.raw_fd(), &handles, &points, deadline, flags).map_err(|e| {
            if e.raw_os_error() == Some(libc::ETIME) {
                format!("AMDGPU VM timeline wait timed out at point {point} after {timeout:?}")
            } else {
                format!("DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT failed at point {point}: {e}")
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsFd;

    use crate::{
        drm::{node::open_matching_render_node, DrmFd, Modifier},
        gbm::{GbmDevice, UseFlags},
        render::amdgpu::open_test_navi31,
    };

    use super::*;

    const ONE_TIB: u64 = 1u64 << 40;

    #[test]
    fn live_alloc_domains_and_cpu_map() {
        let Some(dev) = open_test_navi31() else {
            return;
        };

        assert_eq!(dev.latest_vm_timeline_point(), 0);
        dev.wait_vm_timeline_cpu(Duration::from_millis(10))
            .expect("point 0 wait succeeds");

        // VRAM domains must reject CPU mapping
        assert!(dev
            .alloc_bo(BoDomain::Vram, VaZone::Main, 4096, 0, true, false)
            .is_err());
        assert!(dev
            .alloc_bo(BoDomain::VramUncached, VaZone::Main, 4096, 0, true, false)
            .is_err());

        let mut bos = Vec::new();
        for domain in [
            BoDomain::GttWriteCombined,
            BoDomain::GttCacheable,
            BoDomain::GttUncached,
            BoDomain::Vram,
            BoDomain::VramUncached,
        ] {
            for zone in [VaZone::Low32BitBase, VaZone::Main] {
                let cpu_map = matches!(
                    domain,
                    BoDomain::GttWriteCombined | BoDomain::GttCacheable | BoDomain::GttUncached
                );
                let mut bo = dev
                    .alloc_bo(domain, zone, 4096, 0, cpu_map, false)
                    .unwrap_or_else(|e| panic!("alloc {domain:?} in {zone:?} failed: {e}"));
                let va = bo.va().expect("VM-mapped BO must have VA");
                match zone {
                    VaZone::Low32BitBase => assert!(va < ONE_TIB, "low VA {va:#x} >= 1 TiB"),
                    VaZone::Main => assert!(va >= ONE_TIB, "main VA {va:#x} < 1 TiB"),
                }
                assert!(!bo.is_foreign());
                assert!(bo.size() >= 4096);

                if cpu_map {
                    let pattern = [0xDEu8, 0xAD, 0xBE, 0xEF, 0x12, 0x34, 0x56, 0x78];
                    let slice = bo.as_mut_slice().expect("CPU-mapped BO has mutable slice");
                    slice[..pattern.len()].copy_from_slice(&pattern);
                    assert_eq!(&bo.as_slice().unwrap()[..pattern.len()], &pattern);
                    assert!(!bo.mapped_ptr().unwrap().is_null());
                } else {
                    assert!(bo.as_slice().is_none());
                    assert!(bo.mapped_ptr().is_none());
                }

                bos.push(bo);
            }
        }

        assert!(dev.latest_vm_timeline_point() >= 10);
        dev.wait_vm_timeline_cpu(Duration::from_secs(5))
            .expect("VM timeline wait after domain allocations");

        drop(bos);
        assert!(dev.memory.borrow().handles.entries.is_empty());
    }

    #[test]
    fn live_prime_import_refcounts_duplicate_handle() {
        let Some(dev) = open_test_navi31() else {
            return;
        };

        let gbm_fd = open_matching_render_node(dev.raw_fd()).expect("open render node for GBM");
        let gbm = GbmDevice::new(&DrmFd::from_owned(gbm_fd)).expect("create GbmDevice");
        let gbm_bo = gbm.create_bo_with_size(
            64,
            64,
            drm::buffer::DrmFourcc::Argb8888,
            UseFlags::RENDERING | UseFlags::LINEAR,
            &[Modifier::LINEAR],
        );
        let dmabuf = gbm_bo.dmabuf().expect("GBM BO exported DmaBuf");
        let plane_fd = dmabuf.planes[0].fd.as_fd();

        let bo1 = dev
            .import_dmabuf_bo(plane_fd, 64 * 64 * 4)
            .expect("first PRIME import");
        let bo2 = dev
            .import_dmabuf_bo(plane_fd, 64 * 64 * 4)
            .expect("second PRIME import");

        assert_eq!(bo1.handle(), bo2.handle());
        assert_eq!(bo1.va(), bo2.va());
        assert_eq!(bo1.size(), bo2.size());
        assert!(bo1.is_foreign());
        assert!(bo2.is_foreign());
        let va = bo1.va().expect("imported PRIME BO must have VA");
        assert!(va >= ONE_TIB, "imported PRIME BO must be mapped in Main zone");
        assert_eq!(va % GFX11_FOREIGN_VA_ALIGN_BYTES, 0);

        let handle = bo1.handle();
        drop(bo1);

        assert!(
            dev.memory.borrow().handles.contains(handle),
            "GEM handle must remain mapped while second GpuBo reference is alive"
        );
        dev.wait_vm_timeline_cpu(Duration::from_secs(5))
            .expect("VM timeline wait after dropping first PRIME reference");

        drop(bo2);
        assert!(
            !dev.memory.borrow().handles.contains(handle),
            "GEM handle must be removed after dropping final GpuBo reference"
        );
    }
}
