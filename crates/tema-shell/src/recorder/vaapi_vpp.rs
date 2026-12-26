use std::{
    ffi::CStr,
    fs::OpenOptions,
    mem::size_of,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::fs::OpenOptionsExt,
    },
    path::Path,
    ptr,
    sync::Arc,
};

use crate::{
    recorder::{
        pipeline::resolve_even_crop,
        vaapi_ffi::{
            drm_to_va_format, VaBufferId, VaConfigId, VaContextId, VaDisplay,
            VaDrmFormatModifierList, VaDrmPrimeSurfaceDescriptor, VaEntrypoint, VaGenericValue,
            VaGenericValueUnion, VaImage, VaImageFormat, VaImageId, VaProcColorProperties,
            VaProcPipelineParameterBuffer, VaProfile, VaRectangle, VaSurfaceAttrib, VaSurfaceId,
            VaapiLib, VA_BUFFER_TYPE_PROC_PIPELINE_PARAMETER, VA_ENTRYPOINT_ENC_SLICE,
            VA_ENTRYPOINT_ENC_SLICE_LP, VA_ENTRYPOINT_VIDEO_PROC, VA_FILTER_SCALING_DEFAULT,
            VA_FOURCC_NV12, VA_FRAME_PICTURE, VA_GENERIC_VALUE_TYPE_INTEGER,
            VA_GENERIC_VALUE_TYPE_POINTER, VA_INVALID_ID, VA_INVALID_SURFACE,
            VA_PROC_COLOR_STANDARD_BT709, VA_PROC_COLOR_STANDARD_SRGB,
            VA_PROFILE_H264_CONSTRAINED_BASELINE, VA_PROFILE_H264_HIGH, VA_PROFILE_H264_MAIN,
            VA_PROFILE_NONE, VA_PROGRESSIVE, VA_RT_FORMAT_YUV420, VA_SOURCE_RANGE_FULL,
            VA_SOURCE_RANGE_REDUCED, VA_STATUS_SUCCESS, VA_SURFACE_ATTRIB_DRM_FORMAT_MODIFIERS,
            VA_SURFACE_ATTRIB_EXTERNAL_BUFFER_DESCRIPTOR, VA_SURFACE_ATTRIB_GETTABLE,
            VA_SURFACE_ATTRIB_MEMORY_TYPE, VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,
            VA_SURFACE_ATTRIB_PIXEL_FORMAT, VA_SURFACE_ATTRIB_SETTABLE,
        },
    },
    render::gbm::{resolve_drm_node_path, GbmBo},
    screenshot::CropRect,
    wayland::{client::CaptureConstraints, proto::DRM_FORMAT_MOD_INVALID},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VaapiCapabilities {
    pub vendor: String,
    pub major_version: i32,
    pub minor_version: i32,
    pub has_vpp: bool,
    pub has_h264_encode: bool,
    pub h264_profile: Option<VaProfile>,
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
pub(crate) struct VaapiDisplayInner {
    pub(crate) lib: &'static VaapiLib,
    pub(crate) display: VaDisplay,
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

    pub(crate) fn display_inner(&self) -> &Arc<VaapiDisplayInner> {
        &self.inner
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

pub(crate) struct ConfigGuard<'a> {
    pub(crate) inner: &'a VaapiDisplayInner,
    pub(crate) id: VaConfigId,
}

impl ConfigGuard<'_> {
    pub(crate) fn take(&mut self) -> VaConfigId {
        std::mem::replace(&mut self.id, VA_INVALID_ID)
    }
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

pub(crate) struct BufferGuard<'a> {
    pub(crate) inner: &'a VaapiDisplayInner,
    pub(crate) id: VaBufferId,
}

impl Drop for BufferGuard<'_> {
    fn drop(&mut self) {
        if self.id != VA_INVALID_ID {
            unsafe {
                (self.inner.lib.va_destroy_buffer)(self.inner.display, self.id);
            }
            self.id = VA_INVALID_ID;
        }
    }
}

struct ImageGuard<'a> {
    inner: &'a VaapiDisplayInner,
    id: VaImageId,
}

impl Drop for ImageGuard<'_> {
    fn drop(&mut self) {
        if self.id != VA_INVALID_ID {
            unsafe {
                (self.inner.lib.va_destroy_image)(self.inner.display, self.id);
            }
            self.id = VA_INVALID_ID;
        }
    }
}

pub(crate) struct MappedBufferGuard<'a> {
    pub(crate) inner: &'a VaapiDisplayInner,
    pub(crate) buf_id: VaBufferId,
}

impl Drop for MappedBufferGuard<'_> {
    fn drop(&mut self) {
        if self.buf_id != VA_INVALID_ID {
            unsafe {
                (self.inner.lib.va_unmap_buffer)(self.inner.display, self.buf_id);
            }
            self.buf_id = VA_INVALID_ID;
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

        let mut enc_slice_profile: Option<VaProfile> = None;
        let mut enc_slice_lp_profile: Option<VaProfile> = None;
        for profile in
            [VA_PROFILE_H264_MAIN, VA_PROFILE_H264_HIGH, VA_PROFILE_H264_CONSTRAINED_BASELINE]
        {
            if !profiles.contains(&profile) {
                continue;
            }
            let eps = query_entrypoints(lib, inner.display, max_entrypoints, profile);
            if enc_slice_profile.is_none() && eps.contains(&VA_ENTRYPOINT_ENC_SLICE) {
                enc_slice_profile = Some(profile);
            }
            if enc_slice_lp_profile.is_none() && eps.contains(&VA_ENTRYPOINT_ENC_SLICE_LP) {
                enc_slice_lp_profile = Some(profile);
            }
        }
        let (h264_profile, h264_entrypoint) = if let Some(profile) = enc_slice_profile {
            (Some(profile), Some(VA_ENTRYPOINT_ENC_SLICE))
        } else if let Some(profile) = enc_slice_lp_profile {
            (Some(profile), Some(VA_ENTRYPOINT_ENC_SLICE_LP))
        } else {
            (None, None)
        };
        let has_h264_encode = h264_entrypoint.is_some();

        let supported_modifiers = if has_vpp { query_vpp_modifiers(&inner)? } else { Vec::new() };

        let capabilities = VaapiCapabilities {
            vendor,
            major_version: major,
            minor_version: minor,
            has_vpp,
            has_h264_encode,
            h264_profile,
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

    pub(crate) fn display_inner(&self) -> &Arc<VaapiDisplayInner> {
        &self.inner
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

pub struct VaapiVpp {
    inner: Arc<VaapiDisplayInner>,
    config_id: VaConfigId,
    context_id: VaContextId,
    out_width: u32,
    out_height: u32,
}

impl VaapiVpp {
    /// Creates a VA-API Video Processing (`VA_PROFILE_NONE` + `VA_ENTRYPOINT_VIDEO_PROC`) context
    /// targeting `(out_width, out_height)` (must be even, `2..=u16::MAX - 1`).
    pub fn new(ctx: &VaapiContext, out_width: u32, out_height: u32) -> Result<Self, String> {
        if !ctx.capabilities().has_vpp {
            return Err("VA-API device does not support VAEntrypointVideoProc (VPP)".to_string());
        }
        let max_even_dim = (u16::MAX & !1) as u32;
        if out_width < 2
            || out_height < 2
            || out_width > max_even_dim
            || out_height > max_even_dim
            || out_width % 2 != 0
            || out_height % 2 != 0
        {
            return Err(format!(
                "VPP output dimensions must be even and in 2..={max_even_dim}, got {out_width}x{out_height}"
            ));
        }

        let lib = ctx.lib();
        let display = ctx.display();
        let mut config_id: VaConfigId = VA_INVALID_ID;
        let status = unsafe {
            (lib.va_create_config)(
                display,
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
        if config_id == VA_INVALID_ID {
            return Err("vaCreateConfig(VPP) returned VA_INVALID_ID".to_string());
        }
        let mut config_guard = ConfigGuard { inner: &ctx.inner, id: config_id };

        let mut context_id: VaContextId = VA_INVALID_ID;
        let status = unsafe {
            (lib.va_create_context)(
                display,
                config_guard.id,
                out_width as libc::c_int,
                out_height as libc::c_int,
                VA_PROGRESSIVE as libc::c_int,
                ptr::null_mut(),
                0,
                &mut context_id,
            )
        };
        if status != VA_STATUS_SUCCESS {
            return Err(lib.status_err("vaCreateContext(VPP)", status));
        }
        if context_id == VA_INVALID_ID {
            return Err("vaCreateContext(VPP) returned VA_INVALID_ID".to_string());
        }

        Ok(Self {
            inner: Arc::clone(&ctx.inner),
            config_id: config_guard.take(),
            context_id,
            out_width,
            out_height,
        })
    }

    /// Converts and optionally crops `src` (8-bit or 10-bit RGB `VaapiSurface`) into `dst` (NV12 `VaapiSurface`)
    /// entirely on the GPU, then calls `vaSyncSurface(dst)` when `sync` is true.
    pub fn convert_to_nv12(
        &self,
        src: &VaapiSurface,
        dst: &VaapiSurface,
        src_crop: Option<CropRect>,
        sync: bool,
    ) -> Result<(), String> {
        if !Arc::ptr_eq(&src.inner, &self.inner) {
            return Err("VPP source surface belongs to a different VaapiContext".to_string());
        }
        if !Arc::ptr_eq(&dst.inner, &self.inner) {
            return Err("VPP destination surface belongs to a different VaapiContext".to_string());
        }
        if dst.va_fourcc() != VA_FOURCC_NV12 {
            return Err(format!(
                "VPP destination surface must be NV12, got fourcc 0x{:08x}",
                dst.va_fourcc()
            ));
        }
        if dst.width() != self.out_width || dst.height() != self.out_height {
            return Err(format!(
                "VPP destination dimensions {}x{} do not match pipeline output {}x{}",
                dst.width(),
                dst.height(),
                self.out_width,
                self.out_height
            ));
        }

        let src_rect = build_vpp_source_rect(src.width(), src.height(), src_crop)?;
        let dst_rect = VaRectangle {
            x: 0,
            y: 0,
            width: self.out_width as u16,
            height: self.out_height as u16,
        };

        let mut param = VaProcPipelineParameterBuffer {
            surface: src.id(),
            surface_region: &src_rect,
            surface_color_standard: VA_PROC_COLOR_STANDARD_SRGB,
            output_region: &dst_rect,
            output_color_standard: VA_PROC_COLOR_STANDARD_BT709,
            pipeline_flags: 0,
            filter_flags: VA_FILTER_SCALING_DEFAULT,
            input_surface_flag: VA_FRAME_PICTURE,
            output_surface_flag: VA_FRAME_PICTURE,
            input_color_properties: VaProcColorProperties {
                color_range: VA_SOURCE_RANGE_FULL,
                ..Default::default()
            },
            output_color_properties: VaProcColorProperties {
                color_range: VA_SOURCE_RANGE_REDUCED,
                ..Default::default()
            },
            ..Default::default()
        };

        let lib = self.inner.lib;
        let display = self.inner.display;
        let mut buf_id: VaBufferId = VA_INVALID_ID;
        let status = unsafe {
            (lib.va_create_buffer)(
                display,
                self.context_id,
                VA_BUFFER_TYPE_PROC_PIPELINE_PARAMETER,
                size_of::<VaProcPipelineParameterBuffer>() as libc::c_uint,
                1,
                (&mut param as *mut VaProcPipelineParameterBuffer).cast(),
                &mut buf_id,
            )
        };
        if status != VA_STATUS_SUCCESS {
            return Err(lib.status_err("vaCreateBuffer(VPP)", status));
        }
        if buf_id == VA_INVALID_ID {
            return Err("vaCreateBuffer(VPP) returned VA_INVALID_ID".to_string());
        }
        let buf_guard = BufferGuard { inner: &self.inner, id: buf_id };

        let status = unsafe { (lib.va_begin_picture)(display, self.context_id, dst.id()) };
        if status != VA_STATUS_SUCCESS {
            return Err(lib.status_err("vaBeginPicture(VPP)", status));
        }

        let mut render_buf = buf_guard.id;
        let render_status =
            unsafe { (lib.va_render_picture)(display, self.context_id, &mut render_buf, 1) };
        let end_status = unsafe { (lib.va_end_picture)(display, self.context_id) };
        if render_status != VA_STATUS_SUCCESS {
            return Err(lib.status_err("vaRenderPicture(VPP)", render_status));
        }
        if end_status != VA_STATUS_SUCCESS {
            return Err(lib.status_err("vaEndPicture(VPP)", end_status));
        }

        if sync {
            let sync_status = unsafe { (lib.va_sync_surface)(display, dst.id()) };
            if sync_status != VA_STATUS_SUCCESS {
                return Err(lib.status_err("vaSyncSurface(VPP)", sync_status));
            }
        }

        Ok(())
    }
}

impl Drop for VaapiVpp {
    fn drop(&mut self) {
        let lib = self.inner.lib;
        let display = self.inner.display;
        if self.context_id != VA_INVALID_ID {
            unsafe {
                (lib.va_destroy_context)(display, self.context_id);
            }
            self.context_id = VA_INVALID_ID;
        }
        if self.config_id != VA_INVALID_ID {
            unsafe {
                (lib.va_destroy_config)(display, self.config_id);
            }
            self.config_id = VA_INVALID_ID;
        }
    }
}

/// Pure helper constructing a `VaRectangle` from `src_w`, `src_h`, and optional `CropRect`
/// (using `resolve_even_crop`; returns `Err` if `x`/`y > i16::MAX` or `width`/`height > u16::MAX - 1`).
pub fn build_vpp_source_rect(
    src_w: u32,
    src_h: u32,
    crop: Option<CropRect>,
) -> Result<VaRectangle, String> {
    let rect = resolve_even_crop(src_w, src_h, crop)?;
    let max_even_dim = (u16::MAX & !1) as u32;
    if rect.x > i16::MAX as u32
        || rect.y > i16::MAX as u32
        || rect.width > max_even_dim
        || rect.height > max_even_dim
    {
        return Err(format!(
            "VPP source rectangle ({}, {}, {}x{}) exceeds VA-API 16-bit limits",
            rect.x, rect.y, rect.width, rect.height
        ));
    }
    Ok(VaRectangle {
        x: rect.x as i16,
        y: rect.y as i16,
        width: rect.width as u16,
        height: rect.height as u16,
    })
}

/// Reads back an NV12 `VaapiSurface` into tightly-packed `(y_plane, uv_plane)` bytes
/// (syncs surface first, tries `vaDeriveImage` if it returns valid NV12, else falls back to
/// `vaCreateImage` + `vaGetImage`, bounds-checking pitches/offsets against `image.data_size`).
/// Used by offscreen verification tests (not called during zero-copy recording!).
pub fn readback_nv12_surface(
    ctx: &VaapiContext,
    surface: &VaapiSurface,
) -> Result<(Vec<u8>, Vec<u8>), String> {
    if !Arc::ptr_eq(&ctx.inner, &surface.inner) {
        return Err("NV12 surface belongs to a different VaapiContext".to_string());
    }
    if surface.va_fourcc() != VA_FOURCC_NV12 {
        return Err(format!(
            "readback_nv12_surface requires NV12 surface, got fourcc 0x{:08x}",
            surface.va_fourcc()
        ));
    }
    let w = surface.width();
    let h = surface.height();
    if w < 2 || h < 2 || w % 2 != 0 || h % 2 != 0 {
        return Err(format!("NV12 surface dimensions must be even and >= 2x2, got {w}x{h}"));
    }

    let lib = ctx.lib();
    let display = ctx.display();
    let sync_status = unsafe { (lib.va_sync_surface)(display, surface.id()) };
    if sync_status != VA_STATUS_SUCCESS {
        return Err(lib.status_err("vaSyncSurface(NV12)", sync_status));
    }

    let mut image = VaImage::default();
    let derive_status = unsafe { (lib.va_derive_image)(display, surface.id(), &mut image) };
    let derived_ok = derive_status == VA_STATUS_SUCCESS
        && image.image_id != VA_INVALID_ID
        && image.format.fourcc == VA_FOURCC_NV12
        && image.num_planes >= 2
        && image.width as u32 >= w
        && image.height as u32 >= h;
    if derive_status == VA_STATUS_SUCCESS && !derived_ok && image.image_id != VA_INVALID_ID {
        unsafe {
            (lib.va_destroy_image)(display, image.image_id);
        }
    }

    if !derived_ok {
        let w_i32 = libc::c_int::try_from(w)
            .map_err(|_| format!("NV12 surface width {w} exceeds c_int::MAX"))?;
        let h_i32 = libc::c_int::try_from(h)
            .map_err(|_| format!("NV12 surface height {h} exceeds c_int::MAX"))?;
        let max_formats = unsafe { (lib.va_max_num_image_formats)(display) };
        if max_formats <= 0 {
            return Err("vaMaxNumImageFormats returned non-positive count".to_string());
        }
        let mut formats = vec![VaImageFormat::default(); max_formats as usize];
        let mut num_formats: libc::c_int = 0;
        let fmt_status = unsafe {
            (lib.va_query_image_formats)(display, formats.as_mut_ptr(), &mut num_formats)
        };
        if fmt_status != VA_STATUS_SUCCESS {
            return Err(lib.status_err("vaQueryImageFormats", fmt_status));
        }
        let count = (num_formats.max(0) as usize).min(formats.len());
        let mut nv12_fmt = formats[..count]
            .iter()
            .copied()
            .find(|f| f.fourcc == VA_FOURCC_NV12)
            .ok_or_else(|| "VA-API driver does not advertise NV12 image format".to_string())?;

        image = VaImage::default();
        let create_status =
            unsafe { (lib.va_create_image)(display, &mut nv12_fmt, w_i32, h_i32, &mut image) };
        if create_status != VA_STATUS_SUCCESS {
            return Err(lib.status_err("vaCreateImage(NV12)", create_status));
        }
        if image.image_id == VA_INVALID_ID {
            return Err("vaCreateImage(NV12) returned VA_INVALID_ID".to_string());
        }
    }

    let _image_guard = ImageGuard { inner: &ctx.inner, id: image.image_id };

    if !derived_ok {
        let get_status =
            unsafe { (lib.va_get_image)(display, surface.id(), 0, 0, w, h, image.image_id) };
        if get_status != VA_STATUS_SUCCESS {
            return Err(lib.status_err("vaGetImage(NV12)", get_status));
        }
        if image.format.fourcc != VA_FOURCC_NV12
            || image.num_planes < 2
            || (image.width as u32) < w
            || (image.height as u32) < h
        {
            return Err("vaCreateImage/vaGetImage returned invalid NV12 image metadata".to_string());
        }
    }

    if image.buf == VA_INVALID_ID {
        return Err("NV12 VAImage has VA_INVALID_ID buffer".to_string());
    }
    if image.pitches[0] < w || image.pitches[1] < w {
        return Err(format!(
            "NV12 VAImage pitches ({}, {}) smaller than surface width {w}",
            image.pitches[0], image.pitches[1]
        ));
    }

    let data_size = image.data_size as u64;
    let w64 = w as u64;
    let h64 = h as u64;
    let y_end = (image.offsets[0] as u64)
        .checked_add((h64 - 1) * (image.pitches[0] as u64))
        .and_then(|v| v.checked_add(w64));
    let uv_end = (image.offsets[1] as u64)
        .checked_add((h64 / 2 - 1) * (image.pitches[1] as u64))
        .and_then(|v| v.checked_add(w64));
    match (y_end, uv_end) {
        (Some(ye), Some(uve)) if ye <= data_size && uve <= data_size => {}
        _ => {
            return Err(format!(
                "NV12 VAImage bounds exceed data_size ({}): y_end={y_end:?}, uv_end={uv_end:?}",
                image.data_size
            ));
        }
    }

    let mut mapped_ptr: *mut libc::c_void = ptr::null_mut();
    let map_status = unsafe { (lib.va_map_buffer)(display, image.buf, &mut mapped_ptr) };
    if map_status != VA_STATUS_SUCCESS {
        return Err(lib.status_err("vaMapBuffer(NV12)", map_status));
    }
    let _mapped_guard = MappedBufferGuard { inner: &ctx.inner, buf_id: image.buf };
    if mapped_ptr.is_null() {
        return Err("vaMapBuffer(NV12) returned null pointer".to_string());
    }

    // SAFETY: `vaMapBuffer` succeeded with non-null `mapped_ptr` covering `image.data_size` bytes,
    // and both Y and UV plane byte ranges were verified against `image.data_size`.
    let src_bytes =
        unsafe { std::slice::from_raw_parts(mapped_ptr as *const u8, image.data_size as usize) };
    let w_usize = w as usize;
    let h_usize = h as usize;
    let y_offset = image.offsets[0] as usize;
    let y_pitch = image.pitches[0] as usize;
    let mut y_plane = Vec::with_capacity(w_usize * h_usize);
    for row in 0..h_usize {
        let start = y_offset + row * y_pitch;
        y_plane.extend_from_slice(&src_bytes[start..start + w_usize]);
    }

    let uv_offset = image.offsets[1] as usize;
    let uv_pitch = image.pitches[1] as usize;
    let uv_rows = h_usize / 2;
    let mut uv_plane = Vec::with_capacity(w_usize * uv_rows);
    for row in 0..uv_rows {
        let start = uv_offset + row * uv_pitch;
        uv_plane.extend_from_slice(&src_bytes[start..start + w_usize]);
    }

    Ok((y_plane, uv_plane))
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
            h264_profile: Some(VA_PROFILE_H264_MAIN),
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

    #[test]
    fn build_vpp_source_rect_clamps_to_even_dimensions() {
        assert_eq!(
            build_vpp_source_rect(1921, 1081, None),
            Ok(VaRectangle { x: 0, y: 0, width: 1920, height: 1080 })
        );
        assert_eq!(
            build_vpp_source_rect(
                1920,
                1080,
                Some(CropRect { x: 5, y: 3, width: 101, height: 51 }),
            ),
            Ok(VaRectangle { x: 5, y: 3, width: 100, height: 50 })
        );
        assert_eq!(
            build_vpp_source_rect(
                1920,
                1080,
                Some(CropRect { x: 1900, y: 1060, width: 100, height: 100 }),
            ),
            Ok(VaRectangle { x: 1900, y: 1060, width: 20, height: 20 })
        );
        assert_eq!(
            build_vpp_source_rect(
                i16::MAX as u32 + 4,
                100,
                Some(CropRect { x: i16::MAX as u32, y: 0, width: 4, height: 10 }),
            ),
            Ok(VaRectangle { x: i16::MAX, y: 0, width: 4, height: 10 })
        );
        assert_eq!(
            build_vpp_source_rect((u16::MAX & !1) as u32, 100, None),
            Ok(VaRectangle { x: 0, y: 0, width: u16::MAX & !1, height: 100 })
        );

        assert!(build_vpp_source_rect(1, 100, None).is_err());
        assert!(build_vpp_source_rect(
            100,
            100,
            Some(CropRect { x: 99, y: 0, width: 10, height: 10 }),
        )
        .is_err());
        assert!(build_vpp_source_rect(
            i16::MAX as u32 + 10,
            100,
            Some(CropRect { x: i16::MAX as u32 + 1, y: 0, width: 4, height: 10 }),
        )
        .is_err());
        assert!(build_vpp_source_rect(
            100,
            i16::MAX as u32 + 10,
            Some(CropRect { x: 0, y: i16::MAX as u32 + 1, width: 10, height: 4 }),
        )
        .is_err());
        assert!(build_vpp_source_rect(u16::MAX as u32 + 1, 100, None).is_err());
        assert!(build_vpp_source_rect(100, u16::MAX as u32 + 1, None).is_err());
    }

    #[test]
    fn vpp_converts_bgra_surface_to_nv12_when_vaapi_available() {
        use crate::recorder::vaapi_ffi::{VA_FOURCC_BGRA, VA_RT_FORMAT_RGB32};

        let render_node = Path::new("/dev/dri/renderD128");
        let ctx = match VaapiContext::open_render_node(render_node) {
            Ok(ctx) => ctx,
            Err(err) => {
                eprintln!("skipping vpp_converts_bgra_surface_to_nv12_when_vaapi_available: {err}");
                return;
            }
        };
        if !ctx.capabilities().has_vpp {
            eprintln!(
                "skipping vpp_converts_bgra_surface_to_nv12_when_vaapi_available: driver lacks VPP"
            );
            return;
        }

        let src_w = 64u32;
        let src_h = 64u32;
        let out_w = 32u32;
        let out_h = 32u32;

        let mut attrib = VaSurfaceAttrib {
            type_: VA_SURFACE_ATTRIB_PIXEL_FORMAT,
            flags: VA_SURFACE_ATTRIB_SETTABLE,
            value: VaGenericValue {
                type_: VA_GENERIC_VALUE_TYPE_INTEGER,
                value: VaGenericValueUnion { i: VA_FOURCC_BGRA as i32 },
            },
        };
        let mut src_id: VaSurfaceId = VA_INVALID_SURFACE;
        let status = unsafe {
            (ctx.lib().va_create_surfaces)(
                ctx.display(),
                VA_RT_FORMAT_RGB32,
                src_w,
                src_h,
                &mut src_id,
                1,
                &mut attrib,
                1,
            )
        };
        assert_eq!(status, VA_STATUS_SUCCESS, "vaCreateSurfaces(BGRA) failed");
        assert_ne!(src_id, VA_INVALID_SURFACE);
        let src_surface = VaapiSurface {
            inner: Arc::clone(&ctx.inner),
            id: src_id,
            width: src_w,
            height: src_h,
            va_fourcc: VA_FOURCC_BGRA,
        };

        let dst_surface = ctx
            .create_nv12_surface(out_w, out_h)
            .expect("create NV12 target surface");
        let vpp = VaapiVpp::new(&ctx, out_w, out_h).expect("create VaapiVpp");
        vpp.convert_to_nv12(
            &src_surface,
            &dst_surface,
            Some(CropRect { x: 4, y: 2, width: out_w, height: out_h }),
            true,
        )
        .expect("VPP BGRA->NV12 crop conversion");

        let (y_plane, uv_plane) =
            readback_nv12_surface(&ctx, &dst_surface).expect("readback NV12 surface");
        assert_eq!(y_plane.len(), (out_w * out_h) as usize);
        assert_eq!(uv_plane.len(), (out_w * out_h / 2) as usize);
    }
}
