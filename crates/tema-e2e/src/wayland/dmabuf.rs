use std::{
    fs::OpenOptions,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::Path,
    sync::Arc,
};

use anyhow::{bail, Context};

#[allow(dead_code)]
pub const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
#[allow(dead_code)]
pub const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
#[allow(dead_code)]
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;

const GBM_BO_USE_SCANOUT: u32 = 1 << 0;
const GBM_BO_USE_RENDERING: u32 = 1 << 2;
const GBM_BO_USE_LINEAR: u32 = 1 << 4;
const GBM_BO_TRANSFER_WRITE: u32 = 1 << 1;

#[link(name = "gbm")]
extern "C" {
    fn gbm_create_device(fd: libc::c_int) -> *mut libc::c_void;
    fn gbm_device_destroy(dev: *mut libc::c_void);
    fn gbm_bo_create(
        dev: *mut libc::c_void,
        width: u32,
        height: u32,
        format: u32,
        flags: u32,
    ) -> *mut libc::c_void;
    fn gbm_bo_create_with_modifiers2(
        dev: *mut libc::c_void,
        width: u32,
        height: u32,
        format: u32,
        modifiers: *const u64,
        count: libc::c_uint,
        flags: u32,
    ) -> *mut libc::c_void;
    fn gbm_bo_destroy(bo: *mut libc::c_void);
    fn gbm_bo_get_fd_for_plane(bo: *mut libc::c_void, plane: libc::c_int) -> libc::c_int;
    fn gbm_bo_get_fd(bo: *mut libc::c_void) -> libc::c_int;
    fn gbm_bo_get_stride_for_plane(bo: *mut libc::c_void, plane: libc::c_int) -> u32;
    fn gbm_bo_get_offset(bo: *mut libc::c_void, plane: libc::c_int) -> u32;
    fn gbm_bo_get_modifier(bo: *mut libc::c_void) -> u64;
    fn gbm_bo_map(
        bo: *mut libc::c_void,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        flags: u32,
        stride: *mut u32,
        map_data: *mut *mut libc::c_void,
    ) -> *mut libc::c_void;
    fn gbm_bo_unmap(bo: *mut libc::c_void, map_data: *mut libc::c_void);
}

struct GbmDeviceInner {
    raw: *mut libc::c_void,
    // Kept alive after `gbm_device_destroy` because libgbm does not dup/close this fd.
    _drm_fd: OwnedFd,
}

impl Drop for GbmDeviceInner {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { gbm_device_destroy(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}

/// Lightweight `libgbm` linear dmabuf allocator bound to a DRM render node.
#[allow(dead_code)]
pub struct GbmDmabufAllocator {
    device: Arc<GbmDeviceInner>,
}

/// Linear GBM buffer object with exported prime fd and plane metadata.
#[allow(dead_code)]
pub struct GbmDmabuf {
    bo: *mut libc::c_void,
    // Keeps gbm_device alive until after gbm_bo_destroy runs.
    _device: Arc<GbmDeviceInner>,
    pub fd: OwnedFd,
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub stride: u32,
    pub offset: u32,
    pub modifier: u64,
}

impl Drop for GbmDmabuf {
    fn drop(&mut self) {
        if !self.bo.is_null() {
            unsafe { gbm_bo_destroy(self.bo) };
            self.bo = std::ptr::null_mut();
        }
    }
}

#[allow(dead_code)]
impl GbmDmabufAllocator {
    /// Opens the given DRM render node and initializes a `gbm_device`.
    pub fn open_render_node(path: &Path) -> anyhow::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("failed to open DRM render node {}", path.display()))?;
        let drm_fd = OwnedFd::from(file);
        let raw = unsafe { gbm_create_device(drm_fd.as_raw_fd()) };
        if raw.is_null() {
            bail!("gbm_create_device failed for {}", path.display());
        }
        // `GbmDeviceInner` is intentionally `!Send`/`!Sync`; `Arc` is used purely for drop ordering.
        #[allow(clippy::arc_with_non_send_sync)]
        Ok(Self { device: Arc::new(GbmDeviceInner { raw, _drm_fd: drm_fd }) })
    }

    /// Probes DRM render nodes reported in `SystemInfo`, falling back to `/dev/dri/renderD128`.
    pub fn open_from_system_info(info: &tema_ipc::SystemInfo) -> anyhow::Result<Option<Self>> {
        for dev in &info.drm_devices {
            if dev.render_node.starts_with("/dev/dri/") {
                if let Ok(alloc) = Self::open_render_node(Path::new(&dev.render_node)) {
                    return Ok(Some(alloc));
                }
            }
        }
        match Self::open_render_node(Path::new("/dev/dri/renderD128")) {
            Ok(alloc) => Ok(Some(alloc)),
            Err(_) => Ok(None),
        }
    }

    /// Allocates a linear `GbmDmabuf` of the requested size and DRM fourcc format.
    pub fn allocate_linear(
        &self,
        width: u32,
        height: u32,
        fourcc: u32,
    ) -> anyhow::Result<GbmDmabuf> {
        if width == 0 || height == 0 {
            bail!("invalid GBM buffer dimensions {width}x{height}");
        }

        let linear_mod = DRM_FORMAT_MOD_LINEAR;
        let candidates = [
            (true, GBM_BO_USE_RENDERING | GBM_BO_USE_SCANOUT),
            (true, GBM_BO_USE_RENDERING),
            (false, GBM_BO_USE_LINEAR | GBM_BO_USE_RENDERING | GBM_BO_USE_SCANOUT),
            (false, GBM_BO_USE_LINEAR | GBM_BO_USE_RENDERING),
        ];

        let mut bo = std::ptr::null_mut();
        for (with_mod, flags) in candidates {
            bo = if with_mod {
                unsafe {
                    gbm_bo_create_with_modifiers2(
                        self.device.raw,
                        width,
                        height,
                        fourcc,
                        &linear_mod,
                        1,
                        flags,
                    )
                }
            } else {
                unsafe { gbm_bo_create(self.device.raw, width, height, fourcc, flags) }
            };
            if !bo.is_null() {
                break;
            }
        }

        if bo.is_null() {
            bail!("failed to allocate linear GBM BO ({width}x{height}, fourcc=0x{fourcc:08x})");
        }

        let mut raw_fd = unsafe { gbm_bo_get_fd_for_plane(bo, 0) };
        if raw_fd < 0 {
            raw_fd = unsafe { gbm_bo_get_fd(bo) };
        }
        if raw_fd < 0 {
            unsafe { gbm_bo_destroy(bo) };
            bail!("failed to export prime fd for GBM BO ({raw_fd})");
        }

        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let stride = unsafe { gbm_bo_get_stride_for_plane(bo, 0) };
        let offset = unsafe { gbm_bo_get_offset(bo, 0) };
        let modifier = unsafe { gbm_bo_get_modifier(bo) };

        Ok(GbmDmabuf {
            bo,
            _device: Arc::clone(&self.device),
            fd,
            width,
            height,
            fourcc,
            stride,
            offset,
            modifier,
        })
    }
}

#[allow(dead_code)]
impl GbmDmabuf {
    /// Maps the buffer and fills every pixel with `[B, G, R, A]` from `[r, g, b, a]`.
    pub fn fill_rgba(&mut self, rgba: [u8; 4]) -> anyhow::Result<()> {
        if self.bo.is_null() {
            bail!("cannot map null GBM BO");
        }
        let row_bytes = self
            .width
            .checked_mul(4)
            .ok_or_else(|| anyhow::anyhow!("GBM buffer row byte size overflow"))?;

        let mut map_stride: u32 = 0;
        let mut map_data: *mut libc::c_void = std::ptr::null_mut();
        let ptr = unsafe {
            gbm_bo_map(
                self.bo,
                0,
                0,
                self.width,
                self.height,
                GBM_BO_TRANSFER_WRITE,
                &mut map_stride,
                &mut map_data,
            )
        };
        if ptr.is_null() {
            bail!("gbm_bo_map failed for {}x{}", self.width, self.height);
        }

        if map_stride < row_bytes {
            unsafe { gbm_bo_unmap(self.bo, map_data) };
            bail!("gbm_bo_map stride {map_stride} is smaller than width*4 ({row_bytes})");
        }

        let Some(total_bytes) = (map_stride as usize).checked_mul(self.height as usize) else {
            unsafe { gbm_bo_unmap(self.bo, map_data) };
            bail!("gbm_bo_map byte length overflow");
        };

        let bgra = [rgba[2], rgba[1], rgba[0], rgba[3]];
        let buf = unsafe { std::slice::from_raw_parts_mut(ptr.cast::<u8>(), total_bytes) };
        let width = self.width as usize;
        let stride = map_stride as usize;
        for y in 0..self.height as usize {
            let row_start = y * stride;
            for x in 0..width {
                let off = row_start + x * 4;
                buf[off..off + 4].copy_from_slice(&bgra);
            }
        }

        unsafe { gbm_bo_unmap(self.bo, map_data) };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drm_fourcc_constants_match_little_endian_ascii() {
        assert_eq!(DRM_FORMAT_ARGB8888, 0x3432_5241);
        assert_eq!(DRM_FORMAT_XRGB8888, 0x3432_5258);
    }
}
