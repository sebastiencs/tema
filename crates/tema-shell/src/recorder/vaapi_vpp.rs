use std::{
    ffi::CStr,
    fs::OpenOptions,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::fs::OpenOptionsExt,
    },
    path::Path,
    ptr,
    sync::Arc,
};

use crate::{
    recorder::vaapi_ffi::{
        drm_to_va_format, VaConfigId, VaDisplay, VaDrmFormatModifierList,
        VaDrmPrimeSurfaceDescriptor, VaEntrypoint, VaGenericValue, VaGenericValueUnion, VaProfile,
        VaSurfaceAttrib, VaSurfaceId, VaapiLib, VA_ENTRYPOINT_ENC_SLICE,
        VA_ENTRYPOINT_ENC_SLICE_LP, VA_ENTRYPOINT_VIDEO_PROC, VA_FOURCC_NV12,
        VA_GENERIC_VALUE_TYPE_INTEGER, VA_GENERIC_VALUE_TYPE_POINTER, VA_INVALID_ID,
        VA_INVALID_SURFACE, VA_PROFILE_H264_CONSTRAINED_BASELINE, VA_PROFILE_H264_HIGH,
        VA_PROFILE_H264_MAIN, VA_PROFILE_NONE, VA_RT_FORMAT_YUV420, VA_STATUS_SUCCESS,
        VA_SURFACE_ATTRIB_DRM_FORMAT_MODIFIERS, VA_SURFACE_ATTRIB_EXTERNAL_BUFFER_DESCRIPTOR,
        VA_SURFACE_ATTRIB_GETTABLE, VA_SURFACE_ATTRIB_MEMORY_TYPE,
        VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2, VA_SURFACE_ATTRIB_PIXEL_FORMAT,
        VA_SURFACE_ATTRIB_SETTABLE,
    },
    render::gbm::{resolve_drm_node_path, GbmBo},
    wayland::{client::CaptureConstraints, proto::DRM_FORMAT_MOD_INVALID},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VaapiCapabilities {
    pub vendor: String,
    pub major_version: i32,
    pub minor_version: i32,
    pub has_vpp: bool,
    pub has_h264_encode: bool,
    pub h264_entrypoint: Option<VaEntrypoint>,
    pub supported_modifiers: Vec<u64>,
}

impl VaapiCapabilities {
    /// Returns modifiers suitable to pass as `allowed_modifiers` to `CaptureEngine::start`.
    /// When `supported_modifiers` is non-empty, returns `Some(self.supported_modifiers.clone())`;
    /// otherwise returns `None` (letting `CaptureEngine` negotiate with the compositor + LINEAR fallback).
    pub fn capture_allowed_modifiers(&self) -> Option<Vec<u64>> {
        if self.supported_modifiers.is_empty() {
            None
        } else {
            Some(self.supported_modifiers.clone())
        }
    }

    /// Intersects `CaptureConstraints` with VA-API's supported modifiers via
    /// `crate::recorder::capture::negotiate_dmabuf_format`.
    pub fn negotiate_capture_format(
        &self,
        constraints: &CaptureConstraints,
    ) -> Option<(u32, Vec<u64>)> {
        let allowed = self.capture_allowed_modifiers();
        crate::recorder::capture::negotiate_dmabuf_format(constraints, allowed.as_deref())
    }
}

/// Shared RAII owner keeping `VADisplay` and `_drm_fd` alive across `VaapiContext`,
/// `VaapiSurface`, and `VaapiVpp` regardless of drop order!
/// `Drop` calls `vaTerminate(self.display)` before `_drm_fd` is closed.
struct VaapiDisplayInner {
    lib: &'static VaapiLib,
    display: VaDisplay,
    _drm_fd: OwnedFd,
}

impl Drop for VaapiDisplayInner {
    fn drop(&mut self) {
        if !self.display.is_null() {
            unsafe {
                (self.lib.va_terminate)(self.display);
            }
            self.display = ptr::null_mut();
        }
    }
}

pub struct VaapiContext {
    inner: Arc<VaapiDisplayInner>,
    capabilities: VaapiCapabilities,
}

pub struct VaapiSurface {
    inner: Arc<VaapiDisplayInner>,
    id: VaSurfaceId,
    width: u32,
    height: u32,
    va_fourcc: u32,
}

impl VaapiSurface {
    pub fn id(&self) -> VaSurfaceId {
        self.id
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn va_fourcc(&self) -> u32 {
        self.va_fourcc
    }
}

impl Drop for VaapiSurface {
    fn drop(&mut self) {
        if self.id != VA_INVALID_SURFACE {
            unsafe {
                (self.inner.lib.va_destroy_surfaces)(self.inner.display, &mut self.id, 1);
            }
            self.id = VA_INVALID_SURFACE;
        }
    }
}

struct ConfigGuard<'a> {
    inner: &'a VaapiDisplayInner,
    id: VaConfigId,
}

impl Drop for ConfigGuard<'_> {
    fn drop(&mut self) {
        if self.id != VA_INVALID_ID {
            unsafe {
                (self.inner.lib.va_destroy_config)(self.inner.display, self.id);
            }
            self.id = VA_INVALID_ID;
        }
    }
}

fn zeroed_surface_attrib() -> VaSurfaceAttrib {
    VaSurfaceAttrib {
        type_: 0,
        flags: 0,
        value: VaGenericValue { type_: 0, value: VaGenericValueUnion { p: ptr::null_mut() } },
    }
}

fn query_entrypoints(
    lib: &VaapiLib,
    display: VaDisplay,
    max_entrypoints: libc::c_int,
    profile: VaProfile,
) -> Vec<VaEntrypoint> {
    if max_entrypoints <= 0 {
        return Vec::new();
    }
    let mut entrypoints = vec![0 as VaEntrypoint; max_entrypoints as usize];
    let mut num_entrypoints: libc::c_int = 0;
    let status = unsafe {
        (lib.va_query_config_entrypoints)(
            display,
            profile,
            entrypoints.as_mut_ptr(),
            &mut num_entrypoints,
        )
    };
    if status != VA_STATUS_SUCCESS {
        return Vec::new();
    }
    let count = (num_entrypoints.max(0) as usize).min(entrypoints.len());
    entrypoints.truncate(count);
    entrypoints
}

fn query_vpp_modifiers(inner: &VaapiDisplayInner) -> Result<Vec<u64>, String> {
    let lib = inner.lib;
    let mut config_id: VaConfigId = VA_INVALID_ID;
    let status = unsafe {
        (lib.va_create_config)(
            inner.display,
            VA_PROFILE_NONE,
            VA_ENTRYPOINT_VIDEO_PROC,
            ptr::null_mut(),
            0,
            &mut config_id,
        )
    };
    if status != VA_STATUS_SUCCESS {
        return Err(lib.status_err("vaCreateConfig(VPP)", status));
    }
    let config = ConfigGuard { inner, id: config_id };

    let mut num_attribs: libc::c_uint = 0;
    let status = unsafe {
        (lib.va_query_surface_attributes)(
            inner.display,
            config.id,
            ptr::null_mut(),
            &mut num_attribs,
        )
    };
    if status != VA_STATUS_SUCCESS {
        return Err(lib.status_err("vaQuerySurfaceAttributes(count)", status));
    }
    if num_attribs == 0 {
        return Ok(Vec::new());
    }

    let mut attribs = vec![zeroed_surface_attrib(); num_attribs as usize];
    let status = unsafe {
        (lib.va_query_surface_attributes)(
            inner.display,
            config.id,
            attribs.as_mut_ptr(),
            &mut num_attribs,
        )
    };
    if status != VA_STATUS_SUCCESS {
        return Err(lib.status_err("vaQuerySurfaceAttributes(list)", status));
    }

    let count = (num_attribs as usize).min(attribs.len());
    let mut modifiers = Vec::new();
    for attrib in &attribs[..count] {
        if attrib.type_ != VA_SURFACE_ATTRIB_DRM_FORMAT_MODIFIERS {
            continue;
        }
        if (attrib.flags & VA_SURFACE_ATTRIB_GETTABLE) == 0 {
            continue;
        }
        if attrib.value.type_ != VA_GENERIC_VALUE_TYPE_POINTER {
            continue;
        }
        let ptr = unsafe { attrib.value.value.p };
        if ptr.is_null() {
            continue;
        }
        // SAFETY: `attrib.value.type_ == VA_GENERIC_VALUE_TYPE_POINTER` and `ptr` is non-null,
        // pointing to a libva `VADRMFormatModifierList` owned by the driver for this query.
        let list = unsafe { &*(ptr as *const VaDrmFormatModifierList) };
        if list.modifiers.is_null() || list.num_modifiers == 0 {
            continue;
        }
        // SAFETY: `list.modifiers` is non-null and `list.num_modifiers > 0`.
        let slice =
            unsafe { std::slice::from_raw_parts(list.modifiers, list.num_modifiers as usize) };
        for &modifier in slice {
            if modifier != DRM_FORMAT_MOD_INVALID && !modifiers.contains(&modifier) {
                modifiers.push(modifier);
            }
        }
    }
    Ok(modifiers)
}

impl VaapiContext {
    /// Opens a DRM render node path (e.g. `/dev/dri/renderD128`) and initializes VA-API.
    pub fn open_render_node(path: &Path) -> Result<Self, String> {
        let lib = VaapiLib::load()?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(path)
            .map_err(|err| format!("failed to open DRM render node {}: {err}", path.display()))?;
        let drm_fd = OwnedFd::from(file);

        let display = unsafe { (lib.va_get_display_drm)(drm_fd.as_raw_fd()) };
        if display.is_null() {
            return Err(format!("vaGetDisplayDRM({}) returned null", path.display()));
        }

        let mut major: libc::c_int = 0;
        let mut minor: libc::c_int = 0;
        let status = unsafe { (lib.va_initialize)(display, &mut major, &mut minor) };
        if status != VA_STATUS_SUCCESS {
            unsafe {
                (lib.va_terminate)(display);
            }
            return Err(lib.status_err("vaInitialize", status));
        }

        let inner = Arc::new(VaapiDisplayInner { lib, display, _drm_fd: drm_fd });

        let vendor_ptr = unsafe { (lib.va_query_vendor_string)(inner.display) };
        let vendor = if vendor_ptr.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(vendor_ptr) }
                .to_string_lossy()
                .into_owned()
        };

        let max_profiles = unsafe { (lib.va_max_num_profiles)(inner.display) };
        let profiles = if max_profiles > 0 {
            let mut profiles = vec![0 as VaProfile; max_profiles as usize];
            let mut num_profiles: libc::c_int = 0;
            let status = unsafe {
                (lib.va_query_config_profiles)(
                    inner.display,
                    profiles.as_mut_ptr(),
                    &mut num_profiles,
                )
            };
            if status != VA_STATUS_SUCCESS {
                return Err(lib.status_err("vaQueryConfigProfiles", status));
            }
            let count = (num_profiles.max(0) as usize).min(profiles.len());
            profiles.truncate(count);
            profiles
        } else {
            Vec::new()
        };

        let max_entrypoints = unsafe { (lib.va_max_num_entrypoints)(inner.display) };
        let vpp_entrypoints =
            query_entrypoints(lib, inner.display, max_entrypoints, VA_PROFILE_NONE);
        let has_vpp = vpp_entrypoints.contains(&VA_ENTRYPOINT_VIDEO_PROC);

        let mut found_enc_slice = false;
        let mut found_enc_slice_lp = false;
        for h264_profile in
            [VA_PROFILE_H264_MAIN, VA_PROFILE_H264_HIGH, VA_PROFILE_H264_CONSTRAINED_BASELINE]
        {
            if !profiles.contains(&h264_profile) {
                continue;
            }
            let eps = query_entrypoints(lib, inner.display, max_entrypoints, h264_profile);
            if eps.contains(&VA_ENTRYPOINT_ENC_SLICE) {
                found_enc_slice = true;
            }
            if eps.contains(&VA_ENTRYPOINT_ENC_SLICE_LP) {
                found_enc_slice_lp = true;
            }
        }
        let h264_entrypoint = if found_enc_slice {
            Some(VA_ENTRYPOINT_ENC_SLICE)
        } else if found_enc_slice_lp {
            Some(VA_ENTRYPOINT_ENC_SLICE_LP)
        } else {
            None
        };
        let has_h264_encode = h264_entrypoint.is_some();

        let supported_modifiers = if has_vpp { query_vpp_modifiers(&inner)? } else { Vec::new() };

        let capabilities = VaapiCapabilities {
            vendor,
            major_version: major,
            minor_version: minor,
            has_vpp,
            has_h264_encode,
            h264_entrypoint,
            supported_modifiers,
        };

        Ok(Self { inner, capabilities })
    }

    /// Opens the DRM render node corresponding to `CaptureConstraints::dmabuf_device`
    /// via `crate::render::gbm::resolve_drm_node_path`.
    pub fn open_for_drm_dev(dev: libc::dev_t) -> Result<Self, String> {
        let path = resolve_drm_node_path(dev).map_err(|err| err.to_string())?;
        Self::open_render_node(&path)
    }

    pub fn lib(&self) -> &'static VaapiLib {
        self.inner.lib
    }

    pub fn display(&self) -> VaDisplay {
        self.inner.display
    }

    pub fn capabilities(&self) -> &VaapiCapabilities {
        &self.capabilities
    }

    pub fn capture_allowed_modifiers(&self) -> Option<Vec<u64>> {
        self.capabilities.capture_allowed_modifiers()
    }

    pub fn negotiate_capture_format(
        &self,
        constraints: &CaptureConstraints,
    ) -> Option<(u32, Vec<u64>)> {
        self.capabilities.negotiate_capture_format(constraints)
    }

    /// Imports a `GbmBo` into a `VaapiSurface` via `VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2`.
    /// Zero pixel copies; closes exported plane FDs immediately after `vaCreateSurfaces` returns.
    pub fn import_gbm_bo(&self, bo: &GbmBo) -> Result<VaapiSurface, String> {
        let planes = bo.export_planes().map_err(|err| err.to_string())?;
        let mut plane_descs = Vec::with_capacity(planes.len());
        for plane in &planes {
            let seek_end = unsafe { libc::lseek(plane.fd.as_raw_fd(), 0, libc::SEEK_END) };
            let size = if seek_end > 0 {
                (seek_end as u64).min(u32::MAX as u64) as u32
            } else {
                (plane.offset as u64 + plane.stride as u64 * bo.height() as u64)
                    .min(u32::MAX as u64) as u32
            };
            plane_descs.push((plane.fd.as_raw_fd(), size, plane.offset, plane.stride));
        }

        let (mut desc, va_rt_format) = build_drm_prime_descriptor(
            bo.width(),
            bo.height(),
            bo.fourcc(),
            bo.modifier(),
            &plane_descs,
        )?;

        let mut attribs = [
            VaSurfaceAttrib {
                type_: VA_SURFACE_ATTRIB_MEMORY_TYPE,
                flags: VA_SURFACE_ATTRIB_SETTABLE,
                value: VaGenericValue {
                    type_: VA_GENERIC_VALUE_TYPE_INTEGER,
                    value: VaGenericValueUnion { i: VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2 as i32 },
                },
            },
            VaSurfaceAttrib {
                type_: VA_SURFACE_ATTRIB_EXTERNAL_BUFFER_DESCRIPTOR,
                flags: VA_SURFACE_ATTRIB_SETTABLE,
                value: VaGenericValue {
                    type_: VA_GENERIC_VALUE_TYPE_POINTER,
                    value: VaGenericValueUnion {
                        p: (&mut desc as *mut VaDrmPrimeSurfaceDescriptor).cast(),
                    },
                },
            },
        ];

        let mut surface_id: VaSurfaceId = VA_INVALID_SURFACE;
        let status = unsafe {
            (self.inner.lib.va_create_surfaces)(
                self.inner.display,
                va_rt_format,
                bo.width(),
                bo.height(),
                &mut surface_id,
                1,
                attribs.as_mut_ptr(),
                attribs.len() as libc::c_uint,
            )
        };
        // Driver dups/imports the DMABUF FDs during vaCreateSurfaces; close caller FDs now.
        drop(planes);

        if status != VA_STATUS_SUCCESS {
            return Err(self
                .inner
                .lib
                .status_err("vaCreateSurfaces(DRM_PRIME_2)", status));
        }
        if surface_id == VA_INVALID_SURFACE {
            return Err("vaCreateSurfaces(DRM_PRIME_2) returned VA_INVALID_SURFACE".to_string());
        }

        Ok(VaapiSurface {
            inner: Arc::clone(&self.inner),
            id: surface_id,
            width: bo.width(),
            height: bo.height(),
            va_fourcc: desc.fourcc,
        })
    }

    /// Allocates a GPU-resident NV12 (`VA_RT_FORMAT_YUV420`, `VA_FOURCC_NV12`) surface
    /// (validating `width >= 2 && height >= 2 && width % 2 == 0 && height % 2 == 0`).
    pub fn create_nv12_surface(&self, width: u32, height: u32) -> Result<VaapiSurface, String> {
        if width < 2 || height < 2 || width % 2 != 0 || height % 2 != 0 {
            return Err(format!(
                "NV12 surface dimensions must be even and >= 2x2, got {width}x{height}"
            ));
        }

        let mut attrib = VaSurfaceAttrib {
            type_: VA_SURFACE_ATTRIB_PIXEL_FORMAT,
            flags: VA_SURFACE_ATTRIB_SETTABLE,
            value: VaGenericValue {
                type_: VA_GENERIC_VALUE_TYPE_INTEGER,
                value: VaGenericValueUnion { i: VA_FOURCC_NV12 as i32 },
            },
        };

        let mut surface_id: VaSurfaceId = VA_INVALID_SURFACE;
        let status = unsafe {
            (self.inner.lib.va_create_surfaces)(
                self.inner.display,
                VA_RT_FORMAT_YUV420,
                width,
                height,
                &mut surface_id,
                1,
                &mut attrib,
                1,
            )
        };
        if status != VA_STATUS_SUCCESS {
            return Err(self.inner.lib.status_err("vaCreateSurfaces(NV12)", status));
        }
        if surface_id == VA_INVALID_SURFACE {
            return Err("vaCreateSurfaces(NV12) returned VA_INVALID_SURFACE".to_string());
        }

        Ok(VaapiSurface {
            inner: Arc::clone(&self.inner),
            id: surface_id,
            width,
            height,
            va_fourcc: VA_FOURCC_NV12,
        })
    }
}

/// Builds a `VaDrmPrimeSurfaceDescriptor` from exported plane metadata (`fd`, `size`, `offset`, `stride`).
/// Validates `1 <= planes.len() <= 4`, `width > 0`, `height > 0`, and supported DRM fourcc.
pub fn build_drm_prime_descriptor(
    width: u32,
    height: u32,
    drm_fourcc: u32,
    modifier: u64,
    planes: &[(libc::c_int, u32, u32, u32)],
) -> Result<(VaDrmPrimeSurfaceDescriptor, u32), String> {
    if width == 0 || height == 0 {
        return Err(format!("DRM_PRIME_2 dimensions must be non-zero, got {width}x{height}"));
    }
    if planes.is_empty() || planes.len() > 4 {
        return Err(format!("DRM_PRIME_2 plane count must be in 1..=4, got {}", planes.len()));
    }
    let Some((va_fourcc, va_rt_format)) = drm_to_va_format(drm_fourcc) else {
        return Err(format!("unsupported DRM fourcc 0x{drm_fourcc:08x} for VA-API"));
    };

    let mut descriptor = VaDrmPrimeSurfaceDescriptor {
        fourcc: va_fourcc,
        width,
        height,
        num_objects: planes.len() as u32,
        num_layers: 1,
        ..Default::default()
    };
    descriptor.layers[0].drm_format = drm_fourcc;
    descriptor.layers[0].num_planes = planes.len() as u32;

    for (i, &(fd, size, offset, stride)) in planes.iter().enumerate() {
        descriptor.objects[i].fd = fd;
        descriptor.objects[i].size = size;
        descriptor.objects[i].drm_format_modifier = modifier;
        descriptor.layers[0].object_index[i] = i as u32;
        descriptor.layers[0].offset[i] = offset;
        descriptor.layers[0].pitch[i] = stride;
    }

    Ok((descriptor, va_rt_format))
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            recorder::vaapi_ffi::{
                VA_FOURCC_A2R10G10B10, VA_FOURCC_BGRX, VA_RT_FORMAT_RGB32, VA_RT_FORMAT_RGB32_10,
            },
            wayland::proto::{
                DRM_FORMAT_ARGB2101010, DRM_FORMAT_ARGB8888, DRM_FORMAT_MOD_LINEAR,
                DRM_FORMAT_XRGB8888,
            },
        },
    };

    #[test]
    fn build_drm_prime_descriptor_populates_objects_and_layers() {
        let (desc, rt_format) = build_drm_prime_descriptor(
            1920,
            1080,
            DRM_FORMAT_XRGB8888,
            0x0100_0000_0000_0001,
            &[(42, 8_294_400, 0, 7680)],
        )
        .expect("single-plane XRGB8888 descriptor");
        assert_eq!(rt_format, VA_RT_FORMAT_RGB32);
        assert_eq!(desc.fourcc, VA_FOURCC_BGRX);
        assert_eq!(desc.width, 1920);
        assert_eq!(desc.height, 1080);
        assert_eq!(desc.num_objects, 1);
        assert_eq!(desc.num_layers, 1);
        assert_eq!(desc.objects[0].fd, 42);
        assert_eq!(desc.objects[0].size, 8_294_400);
        assert_eq!(desc.objects[0].drm_format_modifier, 0x0100_0000_0000_0001);
        assert_eq!(desc.layers[0].drm_format, DRM_FORMAT_XRGB8888);
        assert_eq!(desc.layers[0].num_planes, 1);
        assert_eq!(desc.layers[0].object_index[0], 0);
        assert_eq!(desc.layers[0].offset[0], 0);
        assert_eq!(desc.layers[0].pitch[0], 7680);

        let (desc10, rt_format10) = build_drm_prime_descriptor(
            3840,
            2160,
            DRM_FORMAT_ARGB2101010,
            DRM_FORMAT_MOD_LINEAR,
            &[(7, 33_177_600, 0, 15_360), (8, 65_536, 4096, 256)],
        )
        .expect("multi-plane ARGB2101010 descriptor");
        assert_eq!(rt_format10, VA_RT_FORMAT_RGB32_10);
        assert_eq!(desc10.fourcc, VA_FOURCC_A2R10G10B10);
        assert_eq!(desc10.num_objects, 2);
        assert_eq!(desc10.num_layers, 1);
        assert_eq!(desc10.layers[0].drm_format, DRM_FORMAT_ARGB2101010);
        assert_eq!(desc10.layers[0].num_planes, 2);
        assert_eq!(desc10.objects[1].fd, 8);
        assert_eq!(desc10.objects[1].size, 65_536);
        assert_eq!(desc10.layers[0].object_index[1], 1);
        assert_eq!(desc10.layers[0].offset[1], 4096);
        assert_eq!(desc10.layers[0].pitch[1], 256);
    }

    #[test]
    fn build_drm_prime_descriptor_rejects_empty_or_unsupported_fourcc() {
        assert!(build_drm_prime_descriptor(1920, 1080, DRM_FORMAT_XRGB8888, 0, &[]).is_err());

        let five_planes = [(1, 100, 0, 64); 5];
        assert!(
            build_drm_prime_descriptor(1920, 1080, DRM_FORMAT_XRGB8888, 0, &five_planes).is_err()
        );

        assert!(build_drm_prime_descriptor(0, 1080, DRM_FORMAT_XRGB8888, 0, &[(1, 100, 0, 64)])
            .is_err());
        assert!(build_drm_prime_descriptor(1920, 0, DRM_FORMAT_XRGB8888, 0, &[(1, 100, 0, 64)])
            .is_err());

        assert!(build_drm_prime_descriptor(1920, 1080, 0x1234_5678, 0, &[(1, 100, 0, 64)]).is_err());
    }

    #[test]
    fn negotiate_capture_format_intersects_vaapi_modifiers() {
        let constraints = CaptureConstraints {
            width: 1920,
            height: 1080,
            shm_formats: vec![],
            dmabuf_device: None,
            dmabuf_formats: vec![
                (DRM_FORMAT_XRGB8888, vec![0x11, 0x22, DRM_FORMAT_MOD_LINEAR]),
                (DRM_FORMAT_ARGB8888, vec![0x33, DRM_FORMAT_MOD_LINEAR]),
            ],
        };

        let caps_with_mods = VaapiCapabilities {
            vendor: "test".to_string(),
            major_version: 1,
            minor_version: 20,
            has_vpp: true,
            has_h264_encode: true,
            h264_entrypoint: Some(VA_ENTRYPOINT_ENC_SLICE),
            supported_modifiers: vec![0x22, 0x44],
        };
        assert_eq!(caps_with_mods.capture_allowed_modifiers(), Some(vec![0x22, 0x44]));
        assert_eq!(
            caps_with_mods.negotiate_capture_format(&constraints),
            Some((DRM_FORMAT_XRGB8888, vec![0x22]))
        );

        let caps_no_mods =
            VaapiCapabilities { supported_modifiers: Vec::new(), ..caps_with_mods.clone() };
        assert_eq!(caps_no_mods.capture_allowed_modifiers(), None);
        assert_eq!(
            caps_no_mods.negotiate_capture_format(&constraints),
            Some((DRM_FORMAT_XRGB8888, vec![0x11, 0x22, DRM_FORMAT_MOD_LINEAR]))
        );

        let caps_linear_only = VaapiCapabilities {
            supported_modifiers: vec![DRM_FORMAT_MOD_LINEAR],
            ..caps_with_mods.clone()
        };
        assert_eq!(
            caps_linear_only.negotiate_capture_format(&constraints),
            Some((DRM_FORMAT_XRGB8888, vec![DRM_FORMAT_MOD_LINEAR]))
        );

        let caps_disjoint = VaapiCapabilities { supported_modifiers: vec![0x99], ..caps_with_mods };
        assert_eq!(caps_disjoint.negotiate_capture_format(&constraints), None);
    }
}
