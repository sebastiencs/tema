use std::{
    fs::OpenOptions,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::PathBuf,
};

use crate::wayland::{
    client::{DmabufPlaneDesc, WaylandClient},
    proto::{DRM_FORMAT_ARGB8888, DRM_FORMAT_MOD_INVALID},
    wire::WireError,
};

const GBM_BO_USE_RENDERING: u32 = 1 << 2;
const MAX_SWAPCHAIN_SLOTS: usize = 3;

#[allow(non_camel_case_types)]
type gbm_device = libc::c_void;
#[allow(non_camel_case_types)]
type gbm_bo = libc::c_void;

#[link(name = "gbm")]
extern "C" {
    fn gbm_create_device(fd: libc::c_int) -> *mut gbm_device;
    fn gbm_device_destroy(dev: *mut gbm_device);
    fn gbm_bo_create(
        dev: *mut gbm_device,
        width: u32,
        height: u32,
        format: u32,
        flags: u32,
    ) -> *mut gbm_bo;
    fn gbm_bo_create_with_modifiers2(
        dev: *mut gbm_device,
        width: u32,
        height: u32,
        format: u32,
        modifiers: *const u64,
        count: libc::c_uint,
        flags: u32,
    ) -> *mut gbm_bo;
    fn gbm_bo_destroy(bo: *mut gbm_bo);
    fn gbm_bo_get_plane_count(bo: *mut gbm_bo) -> libc::c_int;
    fn gbm_bo_get_fd_for_plane(bo: *mut gbm_bo, plane: libc::c_int) -> libc::c_int;
    fn gbm_bo_get_fd(bo: *mut gbm_bo) -> libc::c_int;
    fn gbm_bo_get_stride_for_plane(bo: *mut gbm_bo, plane: libc::c_int) -> u32;
    fn gbm_bo_get_offset(bo: *mut gbm_bo, plane: libc::c_int) -> u32;
    fn gbm_bo_get_modifier(bo: *mut gbm_bo) -> u64;
}

#[derive(Debug, thiserror::Error)]
pub enum GbmError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("failed to resolve DRM render node for device {major}:{minor}")]
    ResolveNode { major: u64, minor: u64 },
    #[error("failed to open DRM device {0}: {1}")]
    OpenDevice(PathBuf, #[source] std::io::Error),
    #[error("gbm_create_device failed")]
    CreateDevice,
    #[error("invalid GBM buffer dimensions {width}x{height}")]
    InvalidDimensions { width: u32, height: u32 },
    #[error("gbm_bo_create failed for {width}x{height}")]
    BoCreate { width: u32, height: u32 },
    #[error("failed to export GBM BO planes: {0}")]
    ExportPlanes(String),
}

pub fn parse_uevent_devname(contents: &str) -> Option<PathBuf> {
    for line in contents.lines() {
        let Some(rel) = line.strip_prefix("DEVNAME=") else {
            continue;
        };
        let rel = rel.trim().trim_start_matches('/');
        if !rel.is_empty() {
            return Some(PathBuf::from("/dev").join(rel));
        }
    }
    None
}

pub fn resolve_drm_node_path(dev: libc::dev_t) -> Result<PathBuf, GbmError> {
    let major = nix::sys::stat::major(dev);
    let minor = nix::sys::stat::minor(dev);
    let uevent_path = format!("/sys/dev/char/{major}:{minor}/uevent");
    let contents = std::fs::read_to_string(&uevent_path)?;
    parse_uevent_devname(&contents).ok_or(GbmError::ResolveNode { major, minor })
}

#[derive(Debug)]
pub struct GbmAllocator {
    raw: *mut gbm_device,
    // Kept alive after `gbm_device_destroy` because libgbm does not dup/close this fd.
    _drm_fd: OwnedFd,
}

impl Drop for GbmAllocator {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { gbm_device_destroy(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}

impl GbmAllocator {
    pub fn open_device(dev: libc::dev_t) -> Result<Self, GbmError> {
        let path = resolve_drm_node_path(dev)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|err| GbmError::OpenDevice(path.clone(), err))?;
        let drm_fd = OwnedFd::from(file);
        let raw = unsafe { gbm_create_device(drm_fd.as_raw_fd()) };
        if raw.is_null() {
            return Err(GbmError::CreateDevice);
        }
        Ok(Self { raw, _drm_fd: drm_fd })
    }

    pub fn raw_device(&self) -> *mut libc::c_void {
        self.raw
    }

    pub fn allocate_format(
        &self,
        width: u32,
        height: u32,
        fourcc: u32,
        modifiers: &[u64],
    ) -> Result<GbmBo, GbmError> {
        if width == 0 || height == 0 {
            return Err(GbmError::InvalidDimensions { width, height });
        }

        let valid_modifiers: Vec<u64> = modifiers
            .iter()
            .copied()
            .filter(|&m| m != DRM_FORMAT_MOD_INVALID)
            .collect();

        let raw_bo = if !valid_modifiers.is_empty() {
            unsafe {
                gbm_bo_create_with_modifiers2(
                    self.raw,
                    width,
                    height,
                    fourcc,
                    valid_modifiers.as_ptr(),
                    valid_modifiers.len() as libc::c_uint,
                    GBM_BO_USE_RENDERING,
                )
            }
        } else {
            unsafe { gbm_bo_create(self.raw, width, height, fourcc, GBM_BO_USE_RENDERING) }
        };

        if raw_bo.is_null() {
            return Err(GbmError::BoCreate { width, height });
        }

        let modifier = unsafe { gbm_bo_get_modifier(raw_bo) };
        Ok(GbmBo { raw: raw_bo, width, height, fourcc, modifier })
    }

    pub fn allocate_argb8888(
        &self,
        width: u32,
        height: u32,
        modifiers: &[u64],
    ) -> Result<GbmBo, GbmError> {
        match self.allocate_format(width, height, DRM_FORMAT_ARGB8888, modifiers) {
            Err(GbmError::BoCreate { .. })
                if modifiers.iter().any(|&m| m != DRM_FORMAT_MOD_INVALID) =>
            {
                self.allocate_format(width, height, DRM_FORMAT_ARGB8888, &[])
            }
            other => other,
        }
    }

    #[cfg(test)]
    fn dummy_for_tests() -> Self {
        let file = OpenOptions::new()
            .read(true)
            .open("/dev/null")
            .expect("open /dev/null");
        Self { raw: std::ptr::null_mut(), _drm_fd: OwnedFd::from(file) }
    }
}

#[derive(Debug)]
pub struct GbmBo {
    raw: *mut gbm_bo,
    width: u32,
    height: u32,
    fourcc: u32,
    modifier: u64,
}

impl Drop for GbmBo {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { gbm_bo_destroy(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}

impl GbmBo {
    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn fourcc(&self) -> u32 {
        self.fourcc
    }

    pub fn modifier(&self) -> u64 {
        self.modifier
    }

    pub fn export_planes(&self) -> Result<Vec<DmabufPlaneDesc>, GbmError> {
        let plane_count = unsafe { gbm_bo_get_plane_count(self.raw) };
        if plane_count <= 0 {
            return Err(GbmError::ExportPlanes(format!("invalid plane count {plane_count}")));
        }

        let mut planes = Vec::with_capacity(plane_count as usize);
        for plane in 0..plane_count {
            let mut raw_fd = unsafe { gbm_bo_get_fd_for_plane(self.raw, plane) };
            if raw_fd < 0 && plane == 0 && plane_count == 1 {
                raw_fd = unsafe { gbm_bo_get_fd(self.raw) };
            }
            if raw_fd < 0 {
                return Err(GbmError::ExportPlanes(format!(
                    "gbm_bo_get_fd_for_plane({plane}) returned {raw_fd}"
                )));
            }
            let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
            let offset = unsafe { gbm_bo_get_offset(self.raw, plane) };
            let stride = unsafe { gbm_bo_get_stride_for_plane(self.raw, plane) };
            planes.push(DmabufPlaneDesc { fd, offset, stride });
        }

        Ok(planes)
    }

    #[cfg(test)]
    fn dummy_for_tests(width: u32, height: u32) -> Self {
        Self {
            raw: std::ptr::null_mut(),
            width,
            height,
            fourcc: DRM_FORMAT_ARGB8888,
            modifier: DRM_FORMAT_MOD_INVALID,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SwapchainError {
    #[error("GBM error: {0}")]
    Gbm(#[from] GbmError),
    #[error("Wayland wire error: {0}")]
    Wire(#[from] WireError),
    #[error("DMA-BUF swapchain exhausted (all slots busy)")]
    Exhausted,
}

#[derive(Debug)]
pub struct SwapchainSlot {
    pub bo: GbmBo,
    pub wl_buffer_id: u32,
    pub busy: bool,
}

#[derive(Debug, Default)]
pub struct DmabufSwapchain {
    slots: Vec<SwapchainSlot>,
    width: u32,
    height: u32,
    generation: u64,
}

impl DmabufSwapchain {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn acquire(
        &mut self,
        allocator: &GbmAllocator,
        client: &mut WaylandClient,
        width: u32,
        height: u32,
        modifiers: &[u64],
    ) -> Result<usize, SwapchainError> {
        if let Some(idx) =
            self.prepare_acquire(width, height, |wl_buffer_id| client.destroy_buffer(wl_buffer_id))?
        {
            return Ok(idx);
        }

        let bo = allocator.allocate_argb8888(width, height, modifiers)?;
        let planes = bo.export_planes()?;
        let wl_buffer_id = client.import_dmabuf_buffer(
            bo.width(),
            bo.height(),
            bo.fourcc(),
            bo.modifier(),
            &planes,
        )?;
        Ok(self.push_slot(bo, wl_buffer_id))
    }

    fn prepare_acquire<D>(
        &mut self,
        width: u32,
        height: u32,
        mut destroy_buffer: D,
    ) -> Result<Option<usize>, SwapchainError>
    where
        D: FnMut(u32),
    {
        if width == 0 || height == 0 {
            return Err(SwapchainError::Gbm(GbmError::InvalidDimensions { width, height }));
        }

        if self.width != width || self.height != height {
            if !self.slots.is_empty() {
                for slot in self.slots.drain(..) {
                    destroy_buffer(slot.wl_buffer_id);
                }
                self.generation += 1;
            }
            self.width = width;
            self.height = height;
        }

        if let Some(idx) = self.slots.iter().position(|slot| !slot.busy) {
            self.slots[idx].busy = true;
            return Ok(Some(idx));
        }

        if self.slots.len() >= MAX_SWAPCHAIN_SLOTS {
            return Err(SwapchainError::Exhausted);
        }

        Ok(None)
    }

    fn push_slot(&mut self, bo: GbmBo, wl_buffer_id: u32) -> usize {
        self.slots
            .push(SwapchainSlot { bo, wl_buffer_id, busy: true });
        self.slots.len() - 1
    }

    pub fn mark_released(&mut self, wl_buffer_id: u32) -> bool {
        if let Some(slot) = self
            .slots
            .iter_mut()
            .find(|slot| slot.wl_buffer_id == wl_buffer_id)
        {
            slot.busy = false;
            true
        } else {
            false
        }
    }

    pub fn slot(&self, index: usize) -> &SwapchainSlot {
        &self.slots[index]
    }

    pub fn clear(&mut self, client: &mut WaylandClient) {
        self.clear_with(|wl_buffer_id| client.destroy_buffer(wl_buffer_id));
    }

    fn clear_with(&mut self, mut destroy_buffer: impl FnMut(u32)) {
        for slot in self.slots.drain(..) {
            destroy_buffer(slot.wl_buffer_id);
        }
        self.width = 0;
        self.height = 0;
        self.generation += 1;
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{
        parse_uevent_devname, DmabufSwapchain, GbmAllocator, GbmBo, GbmError, SwapchainError,
        DRM_FORMAT_ARGB8888,
    };

    #[test]
    fn allocate_format_rejects_zero_dimensions() {
        let allocator = GbmAllocator::dummy_for_tests();
        for (w, h) in [(0, 64), (64, 0), (0, 0)] {
            let err = allocator
                .allocate_format(w, h, DRM_FORMAT_ARGB8888, &[])
                .unwrap_err();
            assert!(
                matches!(err, GbmError::InvalidDimensions { width, height } if width == w && height == h),
                "unexpected error for {w}x{h}: {err:?}"
            );
        }
    }

    #[test]
    fn parse_uevent_devname_extracts_render_node_path() {
        let uevent = "\
MAJOR=226
MINOR=128
DEVNAME=dri/renderD128
DEVTYPE=drm_minor
";
        assert_eq!(parse_uevent_devname(uevent), Some(PathBuf::from("/dev/dri/renderD128")));
        assert_eq!(
            parse_uevent_devname("DEVNAME=/dri/renderD129\n"),
            Some(PathBuf::from("/dev/dri/renderD129"))
        );
        assert_eq!(parse_uevent_devname("MAJOR=226\nMINOR=128\n"), None);
        assert_eq!(parse_uevent_devname("DEVNAME=\n"), None);
    }

    fn acquire_test(
        sc: &mut DmabufSwapchain,
        w: u32,
        h: u32,
        next_id: &mut u32,
        destroyed: &mut Vec<u32>,
    ) -> Result<usize, SwapchainError> {
        if let Some(idx) = sc.prepare_acquire(w, h, |id| destroyed.push(id))? {
            return Ok(idx);
        }
        let id = *next_id;
        *next_id += 1;
        Ok(sc.push_slot(GbmBo::dummy_for_tests(w, h), id))
    }

    #[test]
    fn swapchain_state_recycles_released_slots_bumps_generation_on_resize_and_reports_exhausted() {
        let mut sc = DmabufSwapchain::new();
        let initial_gen = sc.generation();
        let mut next_id = 100u32;
        let mut destroyed = Vec::new();

        // Acquire 3 slots.
        let s0 = acquire_test(&mut sc, 800, 38, &mut next_id, &mut destroyed).unwrap();
        let s1 = acquire_test(&mut sc, 800, 38, &mut next_id, &mut destroyed).unwrap();
        let s2 = acquire_test(&mut sc, 800, 38, &mut next_id, &mut destroyed).unwrap();
        assert_eq!((s0, s1, s2), (0, 1, 2));
        assert_eq!(sc.generation(), initial_gen);
        assert!(sc.slot(s0).busy);
        assert!(sc.slot(s1).busy);
        assert!(sc.slot(s2).busy);
        let id1 = sc.slot(s1).wl_buffer_id;

        // 4th acquire while all 3 are busy returns Exhausted.
        let err = acquire_test(&mut sc, 800, 38, &mut next_id, &mut destroyed).unwrap_err();
        assert!(matches!(err, SwapchainError::Exhausted));

        // Unknown release returns false; releasing slot 1 recycles it.
        assert!(!sc.mark_released(9999));
        assert!(sc.mark_released(id1));
        assert!(!sc.slot(s1).busy);

        let reused = acquire_test(&mut sc, 800, 38, &mut next_id, &mut destroyed).unwrap();
        assert_eq!(reused, s1);
        assert_eq!(sc.slot(reused).wl_buffer_id, id1);
        assert!(sc.slot(reused).busy);
        assert!(destroyed.is_empty());

        // Resizing destroys all old wl_buffers and bumps generation.
        let old_ids = [sc.slot(0).wl_buffer_id, sc.slot(1).wl_buffer_id, sc.slot(2).wl_buffer_id];
        let resized_slot = acquire_test(&mut sc, 1200, 44, &mut next_id, &mut destroyed).unwrap();
        assert_eq!(resized_slot, 0);
        assert_eq!(sc.generation(), initial_gen + 1);
        assert_eq!(destroyed, old_ids);
        assert_eq!(sc.slot(0).bo.width(), 1200);
        assert_eq!(sc.slot(0).bo.height(), 44);

        // clear() destroys active slots and bumps generation again.
        let current_id = sc.slot(0).wl_buffer_id;
        sc.clear_with(|id| destroyed.push(id));
        assert_eq!(sc.generation(), initial_gen + 2);
        assert_eq!(destroyed.last().copied(), Some(current_id));
    }
}
