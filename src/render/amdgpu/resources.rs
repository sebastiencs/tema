//! AMDGPU linear textures, render targets, buffer import/upload, and sync helpers.

#![allow(dead_code)]

use std::{
    any::Any,
    collections::HashSet,
    fmt,
    os::fd::{AsFd, AsRawFd, OwnedFd},
    rc::Rc,
};

use drm::buffer::DrmFourcc;

use crate::{
    dmabuf::{
        export_sync_file, import_sync_file, sync_file_export_unsupported, DmaBuf, DmaBufPlane,
        DMA_BUF_SYNC_READ,
    },
    drm::Modifier,
    render::{
        color_pipeline::{YUV_BT709_LIMITED_10, YUV_BT709_LIMITED_8},
        OffscreenTarget, RenderDeviceId, RenderTarget, RendererError, ShmImage, Texture,
        OUTPUT_BACKGROUND,
    },
    sync::wait_sync_file_cpu,
};

use super::{
    descriptors::{
        build_cb_color0_linear, build_sq_img_rsrc_linear, CbColorTargetRegs, LinearColorFormat,
        LinearSurfaceDesc, LinearTexFormat, GFX11_LINEAR_ALIGN_BYTES, GFX11_MAX_DIM,
    },
    device::AmdGpuDevice,
    memory::{BoDomain, GpuBo},
    sync::SyncObj,
    va::VaZone,
};

#[derive(Clone)]
pub(crate) struct AmdGpuTexture {
    pub device_id: RenderDeviceId,
    pub bo: Rc<GpuBo>,
    pub chroma_bo: Option<Rc<GpuBo>>,
    pub surface: LinearSurfaceDesc,
    pub format: LinearColorFormat, // Argb8888 placeholder for YUV (unused when yuv_mode != 0)
    pub img_rsrc: [u32; 8],
    pub chroma_img_rsrc: Option<[u32; 8]>,
    pub is_opaque_format: bool,
    pub yuv_mode: u32,
    pub yuv_size: [f32; 2],
    /// Deduplicated foreign dma-buf plane fds (empty for SHM/RGBA uploads).
    pub dmabuf_fds: Rc<Vec<OwnedFd>>,
}

impl fmt::Debug for AmdGpuTexture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AmdGpuTexture")
            .field("device_id", &self.device_id)
            .field("surface", &self.surface)
            .field("format", &self.format)
            .field("is_opaque_format", &self.is_opaque_format)
            .field("bo_handle", &self.bo.handle())
            .field("bo_va", &self.bo.va())
            .field("chroma_bo_handle", &self.chroma_bo.as_ref().map(|b| b.handle()))
            .field("yuv_mode", &self.yuv_mode)
            .field("yuv_size", &self.yuv_size)
            .finish()
    }
}

impl Texture for AmdGpuTexture {
    fn yuv_mode(&self) -> u32 {
        self.yuv_mode
    }

    fn yuv_size(&self) -> [f32; 2] {
        self.yuv_size
    }
}

pub(crate) struct AmdGpuOutputTarget {
    pub device_id: RenderDeviceId,
    pub bo: Rc<GpuBo>,
    pub surface: LinearSurfaceDesc,
    pub format: LinearColorFormat,
    pub cb_regs: CbColorTargetRegs,
    pub dmabuf_fds: Rc<Vec<OwnedFd>>,
}

impl fmt::Debug for AmdGpuOutputTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AmdGpuOutputTarget")
            .field("device_id", &self.device_id)
            .field("surface", &self.surface)
            .field("format", &self.format)
            .field("bo_handle", &self.bo.handle())
            .field("bo_va", &self.bo.va())
            .finish()
    }
}

impl RenderTarget for AmdGpuOutputTarget {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn width(&self) -> i32 {
        self.surface.width as i32
    }

    fn height(&self) -> i32 {
        self.surface.height as i32
    }
}

pub(crate) struct AmdGpuOffscreenTarget {
    pub device_id: RenderDeviceId,
    pub bo: Rc<GpuBo>,
    pub surface: LinearSurfaceDesc,
    pub format: LinearColorFormat,
    pub cb_regs: CbColorTargetRegs,
}

impl fmt::Debug for AmdGpuOffscreenTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AmdGpuOffscreenTarget")
            .field("device_id", &self.device_id)
            .field("surface", &self.surface)
            .field("format", &self.format)
            .field("bo_handle", &self.bo.handle())
            .field("bo_va", &self.bo.va())
            .finish()
    }
}

impl RenderTarget for AmdGpuOffscreenTarget {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn width(&self) -> i32 {
        self.surface.width as i32
    }

    fn height(&self) -> i32 {
        self.surface.height as i32
    }
}

impl OffscreenTarget for AmdGpuOffscreenTarget {}

pub(crate) struct TargetView {
    pub bo: Rc<GpuBo>,
    pub surface: LinearSurfaceDesc,
    pub format: LinearColorFormat,
    pub cb_regs: CbColorTargetRegs,
    pub default_clear_color: [f32; 4],
    pub dmabuf_fds: Option<Rc<Vec<OwnedFd>>>,
    pub is_external: bool,
}

pub(crate) fn downcast_texture(
    tex: &dyn Texture,
    expected_device: RenderDeviceId,
) -> Option<&AmdGpuTexture> {
    let Some(texture) = (tex as &dyn Any).downcast_ref::<AmdGpuTexture>() else {
        log::error!("amdgpu renderer received a texture from a different backend");
        return None;
    };
    if texture.device_id != expected_device {
        log::error!("amdgpu renderer received a texture from a different device");
        return None;
    }
    Some(texture)
}

pub(crate) fn resolve_target(
    target: &dyn RenderTarget,
    expected_device: RenderDeviceId,
    err: RendererError,
) -> Result<TargetView, RendererError> {
    let any = target.as_any();
    if let Some(output) = any.downcast_ref::<AmdGpuOutputTarget>() {
        if output.device_id != expected_device {
            log::error!("amdgpu renderer received an output target from a different device");
            return Err(err);
        }
        return Ok(TargetView {
            bo: Rc::clone(&output.bo),
            surface: output.surface,
            format: output.format,
            cb_regs: output.cb_regs,
            default_clear_color: OUTPUT_BACKGROUND,
            dmabuf_fds: Some(Rc::clone(&output.dmabuf_fds)),
            is_external: true,
        });
    }
    if let Some(offscreen) = any.downcast_ref::<AmdGpuOffscreenTarget>() {
        if offscreen.device_id != expected_device {
            log::error!("amdgpu renderer received an offscreen target from a different device");
            return Err(err);
        }
        return Ok(TargetView {
            bo: Rc::clone(&offscreen.bo),
            surface: offscreen.surface,
            format: offscreen.format,
            cb_regs: offscreen.cb_regs,
            default_clear_color: [0.0, 0.0, 0.0, 0.0],
            dmabuf_fds: None,
            is_external: false,
        });
    }
    log::error!("amdgpu renderer received a render target from a different backend");
    Err(err)
}

pub(crate) fn distinct_plane_fds(planes: &[DmaBufPlane]) -> Result<Vec<OwnedFd>, String> {
    let mut seen = HashSet::with_capacity(planes.len());
    let mut fds = Vec::with_capacity(planes.len());
    for plane in planes {
        let stat = nix::sys::stat::fstat(plane.fd.as_fd())
            .map_err(|e| format!("fstat on dma-buf plane fd failed: {e}"))?;
        if seen.insert((stat.st_dev, stat.st_ino)) {
            let cloned = plane
                .fd
                .try_clone()
                .map_err(|e| format!("dup on dma-buf plane fd failed: {e}"))?;
            fds.push(cloned);
        }
    }
    Ok(fds)
}

fn parse_m3b_color_fourcc(fourcc: DrmFourcc) -> Result<(LinearColorFormat, bool), RendererError> {
    match fourcc {
        DrmFourcc::Argb8888 => Ok((LinearColorFormat::Argb8888, false)),
        DrmFourcc::Xrgb8888 => Ok((LinearColorFormat::Xrgb8888, true)),
        DrmFourcc::Argb2101010 => Ok((LinearColorFormat::Argb2101010, false)),
        DrmFourcc::Xrgb2101010 => Ok((LinearColorFormat::Xrgb2101010, true)),
        DrmFourcc::Abgr2101010 => Ok((LinearColorFormat::Abgr2101010, false)),
        DrmFourcc::Xbgr2101010 => Ok((LinearColorFormat::Xbgr2101010, true)),
        DrmFourcc::Abgr16161616f => Ok((LinearColorFormat::Abgr16161616F, false)),
        DrmFourcc::Xbgr16161616f => Ok((LinearColorFormat::Xbgr16161616F, true)),
        _ => Err(RendererError::UnsupportedFormat),
    }
}

fn parse_m3b_output_fourcc(fourcc: DrmFourcc) -> Result<LinearColorFormat, RendererError> {
    match fourcc {
        DrmFourcc::Argb8888 => Ok(LinearColorFormat::Argb8888),
        DrmFourcc::Xrgb8888 => Ok(LinearColorFormat::Xrgb8888),
        DrmFourcc::Xrgb2101010 => Ok(LinearColorFormat::Xrgb2101010),
        DrmFourcc::Xbgr2101010 => Ok(LinearColorFormat::Xbgr2101010),
        _ => Err(RendererError::UnsupportedFormat),
    }
}

fn validate_linear_plane_layout(
    plane: &DmaBufPlane,
    width: u32,
    height: u32,
    bpp: u32,
    err_kind: &RendererError,
) -> Result<u64, RendererError> {
    if width == 0
        || height == 0
        || width > GFX11_MAX_DIM
        || height > GFX11_MAX_DIM
        || u64::from(plane.offset) % GFX11_LINEAR_ALIGN_BYTES != 0
        || u64::from(plane.stride) % GFX11_LINEAR_ALIGN_BYTES != 0
        || plane.stride % bpp != 0
        || plane.stride / bpp < width
        || plane.stride / bpp > GFX11_MAX_DIM
    {
        return Err(RendererError::UnsupportedFormat);
    }

    let row_bytes = u64::from(plane.stride)
        .checked_mul(u64::from(height))
        .ok_or_else(|| err_kind.clone())?;
    u64::from(plane.offset)
        .checked_add(row_bytes)
        .ok_or_else(|| err_kind.clone())
}

fn validate_linear_dmabuf_layout(
    source: &DmaBuf,
    format: LinearColorFormat,
    err_kind: &RendererError,
) -> Result<(u32, u32, u64), RendererError> {
    if source.planes.len() != 1 {
        return Err(RendererError::UnsupportedFormat);
    }

    let w = source.width as u32;
    let h = source.height as u32;
    let min_size =
        validate_linear_plane_layout(&source.planes[0], w, h, format.bytes_per_pixel(), err_kind)?;

    Ok((w, h, min_size))
}

fn import_linear_dmabuf_common(
    device: &Rc<AmdGpuDevice>,
    source: &DmaBuf,
    format: LinearColorFormat,
    err_kind: RendererError,
) -> Result<(Rc<GpuBo>, LinearSurfaceDesc, Rc<Vec<OwnedFd>>), RendererError> {
    if source.width <= 0 || source.height <= 0 || source.planes.is_empty() {
        return Err(err_kind);
    }
    if source.modifier != Modifier::LINEAR {
        return Err(RendererError::UnsupportedFormat);
    }

    let (w, h, min_size) = validate_linear_dmabuf_layout(source, format, &err_kind)?;
    let plane = &source.planes[0];

    let bo = Rc::new(
        device
            .import_dmabuf_bo(plane.fd.as_fd(), min_size)
            .map_err(|e| {
                log::warn!("amdgpu dma-buf BO import failed: {e}");
                err_kind.clone()
            })?,
    );
    let base_va = bo.va().ok_or_else(|| err_kind.clone())?;
    let surface_va = base_va
        .checked_add(u64::from(plane.offset))
        .ok_or_else(|| err_kind.clone())?;
    let surface = LinearSurfaceDesc {
        va: surface_va,
        width: w,
        height: h,
        stride_bytes: plane.stride,
    };

    let dmabuf_fds = Rc::new(distinct_plane_fds(&source.planes).map_err(|e| {
        log::warn!("amdgpu dma-buf plane fd dedup failed: {e}");
        err_kind
    })?);

    Ok((bo, surface, dmabuf_fds))
}

fn import_linear_yuv_plane(
    device: &Rc<AmdGpuDevice>,
    plane: &DmaBufPlane,
    width: u32,
    height: u32,
    tex_fmt: LinearTexFormat,
    min_size: u64,
) -> Result<(Rc<GpuBo>, LinearSurfaceDesc, [u32; 8]), RendererError> {
    let bo = Rc::new(
        device
            .import_dmabuf_bo(plane.fd.as_fd(), min_size)
            .map_err(|e| {
                log::warn!("amdgpu YUV dma-buf plane BO import failed: {e}");
                RendererError::ImportFailed
            })?,
    );
    let base_va = bo.va().ok_or(RendererError::ImportFailed)?;
    let surface_va = base_va
        .checked_add(u64::from(plane.offset))
        .ok_or(RendererError::ImportFailed)?;
    let surface = LinearSurfaceDesc { va: surface_va, width, height, stride_bytes: plane.stride };
    let img_rsrc =
        build_sq_img_rsrc_linear(surface, tex_fmt).map_err(|_| RendererError::UnsupportedFormat)?;
    Ok((bo, surface, img_rsrc))
}

fn import_linear_yuv_dmabuf_texture(
    device: &Rc<AmdGpuDevice>,
    source: &DmaBuf,
    yuv_mode: u32,
    luma_fmt: LinearTexFormat,
    chroma_fmt: LinearTexFormat,
) -> Result<AmdGpuTexture, RendererError> {
    if source.planes.len() != 2 {
        return Err(RendererError::UnsupportedFormat);
    }
    let w = source.width as u32;
    let h = source.height as u32;
    if w % 2 != 0 || h % 2 != 0 || w > GFX11_MAX_DIM || h > GFX11_MAX_DIM {
        return Err(RendererError::UnsupportedFormat);
    }
    let cw = w / 2;
    let ch = h / 2;

    let luma_min_size = validate_linear_plane_layout(
        &source.planes[0],
        w,
        h,
        luma_fmt.bytes_per_pixel(),
        &RendererError::ImportFailed,
    )?;
    let chroma_min_size = validate_linear_plane_layout(
        &source.planes[1],
        cw,
        ch,
        chroma_fmt.bytes_per_pixel(),
        &RendererError::ImportFailed,
    )?;

    let (luma_bo, luma_surface, luma_img_rsrc) =
        import_linear_yuv_plane(device, &source.planes[0], w, h, luma_fmt, luma_min_size)?;
    let (chroma_bo, _, chroma_img_rsrc) =
        import_linear_yuv_plane(device, &source.planes[1], cw, ch, chroma_fmt, chroma_min_size)?;

    let dmabuf_fds = Rc::new(distinct_plane_fds(&source.planes).map_err(|e| {
        log::warn!("amdgpu YUV dma-buf plane fd dedup failed: {e}");
        RendererError::ImportFailed
    })?);

    Ok(AmdGpuTexture {
        device_id: device.device_id(),
        bo: luma_bo,
        chroma_bo: Some(chroma_bo),
        surface: luma_surface,
        format: LinearColorFormat::Argb8888,
        img_rsrc: luma_img_rsrc,
        chroma_img_rsrc: Some(chroma_img_rsrc),
        is_opaque_format: true,
        yuv_mode,
        yuv_size: [w as f32, h as f32],
        dmabuf_fds,
    })
}

pub(crate) fn import_dmabuf_texture(
    device: &Rc<AmdGpuDevice>,
    source: &DmaBuf,
) -> Result<AmdGpuTexture, RendererError> {
    if source.width <= 0 || source.height <= 0 || source.planes.is_empty() {
        return Err(RendererError::ImportFailed);
    }
    if source.modifier != Modifier::LINEAR {
        return Err(RendererError::UnsupportedFormat);
    }

    match source.format.drm {
        DrmFourcc::Nv12 => {
            return import_linear_yuv_dmabuf_texture(
                device,
                source,
                YUV_BT709_LIMITED_8,
                LinearTexFormat::R8Unorm,
                LinearTexFormat::Rg88Unorm,
            );
        }
        DrmFourcc::P010 => {
            return import_linear_yuv_dmabuf_texture(
                device,
                source,
                YUV_BT709_LIMITED_10,
                LinearTexFormat::R16Unorm,
                LinearTexFormat::Rg1616Unorm,
            );
        }
        _ => {}
    }

    let (format, _) = parse_m3b_color_fourcc(source.format.drm)?;
    let (bo, surface, dmabuf_fds) =
        import_linear_dmabuf_common(device, source, format, RendererError::ImportFailed)?;
    let img_rsrc = build_sq_img_rsrc_linear(surface, LinearTexFormat::Color(format))
        .map_err(|_| RendererError::UnsupportedFormat)?;

    Ok(AmdGpuTexture {
        device_id: device.device_id(),
        bo,
        chroma_bo: None,
        surface,
        format,
        img_rsrc,
        chroma_img_rsrc: None,
        is_opaque_format: !source.format.has_alpha,
        yuv_mode: 0,
        yuv_size: [0.0, 0.0],
        dmabuf_fds,
    })
}

pub(crate) fn import_dmabuf_output_target(
    device: &Rc<AmdGpuDevice>,
    source: &DmaBuf,
) -> Result<AmdGpuOutputTarget, RendererError> {
    if source.width <= 0 || source.height <= 0 || source.planes.is_empty() {
        return Err(RendererError::TargetFailed);
    }
    if source.modifier != Modifier::LINEAR {
        return Err(RendererError::UnsupportedFormat);
    }
    let format = parse_m3b_output_fourcc(source.format.drm)?;
    let (bo, surface, dmabuf_fds) =
        import_linear_dmabuf_common(device, source, format, RendererError::TargetFailed)?;

    // Keep FORCE_DST_ALPHA_1 = 0 on Xrgb8888 to match VulkanRenderer's B8G8R8A8_UNORM
    // rendering and raw byte-3 readback parity; KMS scanout ignores byte 3.
    let cb_format =
        if format == LinearColorFormat::Xrgb8888 { LinearColorFormat::Argb8888 } else { format };
    let cb_regs =
        build_cb_color0_linear(surface, cb_format).map_err(|_| RendererError::UnsupportedFormat)?;

    Ok(AmdGpuOutputTarget {
        device_id: device.device_id(),
        bo,
        surface,
        format,
        cb_regs,
        dmabuf_fds,
    })
}

pub(crate) fn checked_rows(
    width: i32,
    height: i32,
    stride: usize,
    bpp: usize,
    bytes_len: usize,
) -> Result<(u32, u32, usize), RendererError> {
    if width <= 0 || height <= 0 || bpp == 0 {
        return Err(RendererError::UploadFailed);
    }
    let w = width as u32;
    let h = height as u32;
    if w > GFX11_MAX_DIM || h > GFX11_MAX_DIM {
        return Err(RendererError::UploadFailed);
    }
    let row_bytes = (w as usize)
        .checked_mul(bpp)
        .ok_or(RendererError::UploadFailed)?;
    if stride < row_bytes || stride % bpp != 0 {
        return Err(RendererError::UploadFailed);
    }
    let needed = (h as usize)
        .checked_mul(stride)
        .ok_or(RendererError::UploadFailed)?;
    if bytes_len < needed {
        return Err(RendererError::UploadFailed);
    }
    Ok((w, h, row_bytes))
}

fn upload_linear_texture(
    device: &Rc<AmdGpuDevice>,
    bytes: &[u8],
    w: u32,
    h: u32,
    src_stride: usize,
    row_bytes: usize,
    format: LinearColorFormat,
    is_opaque_format: bool,
) -> Result<AmdGpuTexture, RendererError> {
    let gpu_stride = (row_bytes as u64).next_multiple_of(GFX11_LINEAR_ALIGN_BYTES) as u32;
    let size = (u64::from(gpu_stride) * u64::from(h)).max(4096);

    let mut bo = device
        .alloc_bo(
            BoDomain::GttWriteCombined,
            VaZone::Main,
            size,
            GFX11_LINEAR_ALIGN_BYTES,
            true,
            false,
        )
        .map_err(|e| {
            log::warn!("amdgpu linear upload BO allocation failed: {e}");
            RendererError::UploadFailed
        })?;
    let va = bo.va().ok_or(RendererError::UploadFailed)?;

    {
        let dst = bo.as_mut_slice().ok_or(RendererError::UploadFailed)?;
        let gpu_stride_usize = gpu_stride as usize;
        for y in 0..h as usize {
            let src_off = y * src_stride;
            let dst_off = y * gpu_stride_usize;
            dst[dst_off..dst_off + row_bytes].copy_from_slice(&bytes[src_off..src_off + row_bytes]);
        }
    }

    let surface = LinearSurfaceDesc { va, width: w, height: h, stride_bytes: gpu_stride };
    let img_rsrc = build_sq_img_rsrc_linear(surface, LinearTexFormat::Color(format))
        .map_err(|_| RendererError::UploadFailed)?;

    Ok(AmdGpuTexture {
        device_id: device.device_id(),
        bo: Rc::new(bo),
        chroma_bo: None,
        surface,
        format,
        img_rsrc,
        chroma_img_rsrc: None,
        is_opaque_format,
        yuv_mode: 0,
        yuv_size: [0.0, 0.0],
        dmabuf_fds: Rc::new(Vec::new()),
    })
}

pub(crate) fn import_shm_texture(
    device: &Rc<AmdGpuDevice>,
    image: ShmImage<'_>,
) -> Result<AmdGpuTexture, RendererError> {
    let (format, is_opaque_format) = parse_m3b_color_fourcc(image.fourcc)?;
    let (w, h, row_bytes) = checked_rows(
        image.width,
        image.height,
        image.stride,
        format.bytes_per_pixel() as usize,
        image.bytes.len(),
    )?;
    upload_linear_texture(
        device,
        image.bytes,
        w,
        h,
        image.stride,
        row_bytes,
        format,
        is_opaque_format,
    )
}

pub(crate) fn upload_rgba_texture(
    device: &Rc<AmdGpuDevice>,
    pixels: &[u8],
    width: i32,
    height: i32,
) -> Result<AmdGpuTexture, RendererError> {
    let row_bytes = usize::try_from(width)
        .ok()
        .and_then(|w| w.checked_mul(4))
        .ok_or(RendererError::UploadFailed)?;
    let (w, h, row_bytes) = checked_rows(width, height, row_bytes, 4, pixels.len())?;
    upload_linear_texture(
        device,
        pixels,
        w,
        h,
        row_bytes,
        row_bytes,
        LinearColorFormat::Abgr8888,
        false,
    )
}

pub(crate) fn create_offscreen_target(
    device: &Rc<AmdGpuDevice>,
    width: i32,
    height: i32,
) -> Result<AmdGpuOffscreenTarget, RendererError> {
    if width <= 0
        || height <= 0
        || (width as u32) > GFX11_MAX_DIM
        || (height as u32) > GFX11_MAX_DIM
    {
        return Err(RendererError::TargetFailed);
    }

    let w = width as u32;
    let h = height as u32;
    let gpu_stride = (u64::from(w) * 4).next_multiple_of(GFX11_LINEAR_ALIGN_BYTES) as u32;
    let size = (u64::from(gpu_stride) * u64::from(h)).max(4096);

    let bo = device
        .alloc_bo(BoDomain::Vram, VaZone::Main, size, GFX11_LINEAR_ALIGN_BYTES, false, false)
        .map_err(|e| {
            log::warn!("amdgpu offscreen target BO allocation failed: {e}");
            RendererError::TargetFailed
        })?;
    let va = bo.va().ok_or(RendererError::TargetFailed)?;

    let surface = LinearSurfaceDesc { va, width: w, height: h, stride_bytes: gpu_stride };
    let format = LinearColorFormat::Argb8888;
    let cb_regs =
        build_cb_color0_linear(surface, format).map_err(|_| RendererError::TargetFailed)?;

    Ok(AmdGpuOffscreenTarget {
        device_id: device.device_id(),
        bo: Rc::new(bo),
        surface,
        format,
        cb_regs,
    })
}

fn poll_dmabuf_fd(fd: &OwnedFd, err: &RendererError) -> Result<(), RendererError> {
    let mut polled = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    let ready = unsafe { libc::poll(&mut polled, 1, 1000) };
    if ready < 0 {
        log::error!("dma-buf poll failed: {}", std::io::Error::last_os_error());
        return Err(err.clone());
    }
    if ready == 0 {
        log::error!("timed out waiting for a dma-buf fence");
        return Err(err.clone());
    }
    if polled.revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
        log::error!("dma-buf poll returned error revents={:#x}", polled.revents);
        return Err(err.clone());
    }
    Ok(())
}

pub(crate) fn export_implicit_read_waits(
    device: &Rc<AmdGpuDevice>,
    fds: &[&OwnedFd],
    implicit_sync_supported: &mut bool,
    err: RendererError,
) -> Result<Vec<SyncObj>, RendererError> {
    if fds.is_empty() {
        return Ok(Vec::new());
    }
    if !*implicit_sync_supported {
        for &fd in fds {
            poll_dmabuf_fd(fd, &err)?;
        }
        return Ok(Vec::new());
    }

    let mut waits = Vec::with_capacity(fds.len());
    for (idx, &fd) in fds.iter().enumerate() {
        match export_sync_file(fd, DMA_BUF_SYNC_READ) {
            Ok(sync_file) => match SyncObj::from_sync_file(device, sync_file.as_fd()) {
                Ok(obj) => waits.push(obj),
                Err(import_err) => {
                    log::warn!(
                        "amdgpu syncobj import of dma-buf sync_file failed, falling back to CPU wait: {import_err}"
                    );
                    wait_sync_file_cpu(sync_file.as_fd()).map_err(|cpu_err| {
                        log::error!("amdgpu CPU wait on dma-buf sync_file failed: {cpu_err}");
                        err.clone()
                    })?;
                }
            },
            Err(io_err) if sync_file_export_unsupported(&io_err) => {
                *implicit_sync_supported = false;
                for &rem_fd in &fds[idx..] {
                    poll_dmabuf_fd(rem_fd, &err)?;
                }
                return Ok(waits);
            }
            Err(io_err) => {
                log::error!("dma-buf sync-file export failed: {io_err}");
                return Err(err);
            }
        }
    }
    Ok(waits)
}

pub(crate) fn attach_implicit_fence(
    fds: &[&OwnedFd],
    flags: u32,
    sync_file: &OwnedFd,
    implicit_sync_supported: &mut bool,
) {
    if fds.is_empty() || !*implicit_sync_supported {
        return;
    }
    for &fd in fds {
        if let Err(err) = import_sync_file(fd, flags, sync_file) {
            if sync_file_export_unsupported(&err) {
                *implicit_sync_supported = false;
                break;
            }
            log::warn!("dma-buf sync-file import failed (flags={flags}): {err}");
        }
    }
}

#[cfg(test)]
fn copy_plane_rows(
    dst: &mut [u8],
    offset: usize,
    stride: usize,
    rows: &[u8],
    row_bytes: usize,
    height: usize,
) {
    for y in 0..height {
        let src_off = y * row_bytes;
        let dst_off = offset + y * stride;
        dst[dst_off..dst_off + row_bytes].copy_from_slice(&rows[src_off..src_off + row_bytes]);
    }
}

#[cfg(test)]
fn alloc_exportable_gtt_bo(
    drm_fd: std::os::fd::RawFd,
    bo_size: u64,
    write_fn: impl FnOnce(&mut [u8]),
) -> Result<OwnedFd, String> {
    use std::os::fd::{BorrowedFd, FromRawFd};
    let map_len =
        usize::try_from(bo_size).map_err(|_| format!("bo_size {bo_size} overflows usize"))?;
    let handle = super::ioctl::gem_create(
        drm_fd,
        bo_size,
        4096,
        super::ioctl::AMDGPU_GEM_DOMAIN_GTT,
        super::ioctl::AMDGPU_GEM_CREATE_CPU_GTT_USWC,
    )?;

    let res = (|| -> Result<OwnedFd, String> {
        let mmap_offset = super::ioctl::gem_mmap_offset(drm_fd, handle)?;
        let off = libc::off_t::try_from(mmap_offset).map_err(|_| {
            format!("mmap offset {mmap_offset:#x} overflows libc::off_t for handle={handle}")
        })?;
        let ptr = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                map_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                drm_fd,
                off,
            )
        };
        if ptr == libc::MAP_FAILED || ptr.is_null() {
            return Err(format!(
                "mmap failed for handle={handle}: {}",
                std::io::Error::last_os_error()
            ));
        }
        {
            let buf = unsafe { core::slice::from_raw_parts_mut(ptr.cast::<u8>(), map_len) };
            buf.fill(0);
            write_fn(buf);
        }
        if unsafe { libc::munmap(ptr, map_len) } != 0 {
            return Err(format!(
                "munmap failed for handle={handle}: {}",
                std::io::Error::last_os_error()
            ));
        }

        let prime = unsafe {
            drm_ffi::gem::handle_to_fd(
                BorrowedFd::borrow_raw(drm_fd),
                handle,
                libc::O_CLOEXEC as u32,
            )
        }
        .map_err(|e| format!("drm_ffi::gem::handle_to_fd failed (handle={handle}): {e}"))?;
        if prime.fd < 0 {
            return Err(format!("handle_to_fd returned invalid fd {}", prime.fd));
        }
        Ok(unsafe { OwnedFd::from_raw_fd(prime.fd) })
    })();

    let _ = super::ioctl::gem_close(drm_fd, handle);
    res
}

/// Allocates exportable linear GTT BO(s) on `/dev/dri/renderD*` and wraps them in a two-plane YUV `DmaBuf`.
#[cfg(test)]
pub(crate) fn make_test_linear_yuv_dmabuf(
    drm_fd: std::os::fd::RawFd,
    fourcc: DrmFourcc,
    width: u32,
    height: u32,
    luma_rows: &[u8],
    chroma_rows: &[u8],
    disjoint: bool,
) -> Result<DmaBuf, String> {
    let (format, luma_bpp, chroma_bpp) = match fourcc {
        DrmFourcc::Nv12 => (crate::drm::NV12, 1u32, 2u32),
        DrmFourcc::P010 => (crate::drm::P010, 2u32, 4u32),
        _ => return Err(format!("unsupported test YUV fourcc: {fourcc:?}")),
    };
    if width == 0
        || height == 0
        || width % 2 != 0
        || height % 2 != 0
        || width > GFX11_MAX_DIM
        || height > GFX11_MAX_DIM
    {
        return Err(format!("invalid YUV dimensions {width}x{height}"));
    }

    let cw = width / 2;
    let ch = height / 2;
    let luma_row_bytes = (width * luma_bpp) as usize;
    let chroma_row_bytes = (cw * chroma_bpp) as usize;
    let expected_luma_len = luma_row_bytes * height as usize;
    let expected_chroma_len = chroma_row_bytes * ch as usize;
    if luma_rows.len() != expected_luma_len {
        return Err(format!(
            "luma_rows length {} does not match expected {}",
            luma_rows.len(),
            expected_luma_len
        ));
    }
    if chroma_rows.len() != expected_chroma_len {
        return Err(format!(
            "chroma_rows length {} does not match expected {}",
            chroma_rows.len(),
            expected_chroma_len
        ));
    }

    let luma_stride = (width * luma_bpp).next_multiple_of(256);
    let chroma_stride = (cw * chroma_bpp).next_multiple_of(256);
    let luma_plane_bytes = u64::from(luma_stride) * u64::from(height);
    let chroma_plane_bytes = u64::from(chroma_stride) * u64::from(ch);

    let planes = if disjoint {
        let luma_bo_size = luma_plane_bytes.next_multiple_of(4096);
        let chroma_bo_size = chroma_plane_bytes.next_multiple_of(4096);
        let fd0 = alloc_exportable_gtt_bo(drm_fd, luma_bo_size, |buf| {
            copy_plane_rows(
                buf,
                0,
                luma_stride as usize,
                luma_rows,
                luma_row_bytes,
                height as usize,
            );
        })?;
        let fd1 = alloc_exportable_gtt_bo(drm_fd, chroma_bo_size, |buf| {
            copy_plane_rows(
                buf,
                0,
                chroma_stride as usize,
                chroma_rows,
                chroma_row_bytes,
                ch as usize,
            );
        })?;
        vec![
            DmaBufPlane { offset: 0, stride: luma_stride, fd: fd0 },
            DmaBufPlane { offset: 0, stride: chroma_stride, fd: fd1 },
        ]
    } else {
        let chroma_offset = luma_plane_bytes.next_multiple_of(256);
        let chroma_offset_u32 = u32::try_from(chroma_offset)
            .map_err(|_| format!("chroma offset {chroma_offset} overflows u32"))?;
        let bo_size = (chroma_offset + chroma_plane_bytes).next_multiple_of(4096);
        let fd0 = alloc_exportable_gtt_bo(drm_fd, bo_size, |buf| {
            copy_plane_rows(
                buf,
                0,
                luma_stride as usize,
                luma_rows,
                luma_row_bytes,
                height as usize,
            );
            copy_plane_rows(
                buf,
                chroma_offset as usize,
                chroma_stride as usize,
                chroma_rows,
                chroma_row_bytes,
                ch as usize,
            );
        })?;
        let fd1 = fd0
            .try_clone()
            .map_err(|e| format!("dup dma-buf fd failed: {e}"))?;
        vec![
            DmaBufPlane { offset: 0, stride: luma_stride, fd: fd0 },
            DmaBufPlane { offset: chroma_offset_u32, stride: chroma_stride, fd: fd1 },
        ]
    };

    Ok(DmaBuf {
        id: crate::dmabuf::DmaBufId::next(),
        width: width as i32,
        height: height as i32,
        format,
        modifier: Modifier::LINEAR,
        planes: planes.into_boxed_slice(),
        sampling_device: None,
    })
}

#[cfg(test)]
mod tests {
    use std::{fs::File, os::fd::FromRawFd};

    use {
        super::*,
        crate::{
            dmabuf::DmaBufId,
            drm::{node::open_matching_render_node, DrmFd, ARGB2101010, ARGB8888, NV12, P010},
            gbm::{GbmDevice, UseFlags},
            render::{amdgpu::open_test_navi31, inert_texture},
        },
    };

    #[derive(Debug)]
    struct ForeignTestTarget;

    impl RenderTarget for ForeignTestTarget {
        fn as_any(&self) -> &dyn Any {
            self
        }

        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }

        fn width(&self) -> i32 {
            64
        }

        fn height(&self) -> i32 {
            64
        }
    }

    fn make_dummy_dmabuf(
        width: i32,
        height: i32,
        format: &'static crate::drm::Format,
        modifier: Modifier,
        planes: Vec<(u32, u32)>,
    ) -> DmaBuf {
        let planes = planes
            .into_iter()
            .map(|(offset, stride)| {
                let fd = OwnedFd::from(File::open("/dev/null").expect("open /dev/null"));
                DmaBufPlane { offset, stride, fd }
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        DmaBuf {
            id: DmaBufId::next(),
            width,
            height,
            format,
            modifier,
            planes,
            sampling_device: None,
        }
    }

    #[test]
    fn resources_reject_unaligned_dmabuf_nonlinear_and_foreign_device() {
        // Pure validation checks (run even without Navi 31 hardware).
        assert_eq!(checked_rows(0, 4, 16, 4, 64), Err(RendererError::UploadFailed));
        assert_eq!(checked_rows(4, -1, 16, 4, 64), Err(RendererError::UploadFailed));
        assert_eq!(checked_rows(4, 4, 16, 0, 64), Err(RendererError::UploadFailed));
        assert_eq!(checked_rows(16385, 1, 65540, 4, 65540), Err(RendererError::UploadFailed));
        assert_eq!(checked_rows(4, 16385, 16, 4, 16 * 16385), Err(RendererError::UploadFailed));
        assert_eq!(checked_rows(4, 4, 12, 4, 64), Err(RendererError::UploadFailed));
        assert_eq!(checked_rows(4, 4, 18, 4, 100), Err(RendererError::UploadFailed));
        assert_eq!(checked_rows(4, 4, 16, 4, 63), Err(RendererError::UploadFailed));
        assert_eq!(checked_rows(4, 4, 16, 4, 64), Ok((4, 4, 16)));

        assert_eq!(
            parse_m3b_color_fourcc(DrmFourcc::Abgr8888),
            Err(RendererError::UnsupportedFormat)
        );
        assert_eq!(parse_m3b_color_fourcc(DrmFourcc::Nv12), Err(RendererError::UnsupportedFormat));
        assert_eq!(parse_m3b_color_fourcc(DrmFourcc::P010), Err(RendererError::UnsupportedFormat));
        assert_eq!(
            parse_m3b_output_fourcc(DrmFourcc::Abgr2101010),
            Err(RendererError::UnsupportedFormat)
        );

        let foreign_tex = inert_texture();
        assert!(downcast_texture(foreign_tex.as_ref(), RenderDeviceId::next()).is_none());

        let foreign_target = ForeignTestTarget;
        assert!(matches!(
            resolve_target(&foreign_target, RenderDeviceId::next(), RendererError::RenderFailed),
            Err(RendererError::RenderFailed)
        ));
        assert!(matches!(
            resolve_target(&foreign_target, RenderDeviceId::next(), RendererError::ReadbackFailed),
            Err(RendererError::ReadbackFailed)
        ));

        // distinct_plane_fds deduplicates fds referencing the same underlying open file/inode.
        let mut pipe_a = [0; 2];
        let mut pipe_b = [0; 2];
        assert_eq!(unsafe { libc::pipe2(pipe_a.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        assert_eq!(unsafe { libc::pipe2(pipe_b.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let a_read = unsafe { OwnedFd::from_raw_fd(pipe_a[0]) };
        let _a_write = unsafe { OwnedFd::from_raw_fd(pipe_a[1]) };
        let a_dup = a_read.try_clone().expect("dup pipe fd");
        let b_read = unsafe { OwnedFd::from_raw_fd(pipe_b[0]) };
        let _b_write = unsafe { OwnedFd::from_raw_fd(pipe_b[1]) };
        let dedup = distinct_plane_fds(&[
            DmaBufPlane { offset: 0, stride: 256, fd: a_read },
            DmaBufPlane { offset: 256, stride: 256, fd: a_dup },
            DmaBufPlane { offset: 512, stride: 256, fd: b_read },
        ])
        .expect("distinct_plane_fds");
        assert_eq!(dedup.len(), 2);

        // Layout rejection without needing real dma-buf BO import:
        let bad_stride = make_dummy_dmabuf(64, 64, ARGB8888, Modifier::LINEAR, vec![(0, 260)]);
        assert_eq!(
            validate_linear_dmabuf_layout(
                &bad_stride,
                LinearColorFormat::Argb8888,
                &RendererError::ImportFailed
            ),
            Err(RendererError::UnsupportedFormat)
        );
        let bad_offset = make_dummy_dmabuf(64, 64, ARGB8888, Modifier::LINEAR, vec![(64, 256)]);
        assert_eq!(
            validate_linear_dmabuf_layout(
                &bad_offset,
                LinearColorFormat::Argb8888,
                &RendererError::ImportFailed
            ),
            Err(RendererError::UnsupportedFormat)
        );

        let Some(dev1) = open_test_navi31() else {
            return;
        };
        let dev2 =
            AmdGpuDevice::open_from_drm(dev1.raw_fd()).expect("open second isolated AmdGpuDevice");

        // Full entry-point rejection tests on live device.
        let nonlinear = make_dummy_dmabuf(64, 64, ARGB8888, Modifier(1), vec![(0, 256)]);
        assert_eq!(
            import_dmabuf_texture(&dev1, &nonlinear).unwrap_err(),
            RendererError::UnsupportedFormat
        );
        assert_eq!(
            import_dmabuf_output_target(&dev1, &nonlinear).unwrap_err(),
            RendererError::UnsupportedFormat
        );

        let unaligned_stride =
            make_dummy_dmabuf(64, 64, ARGB8888, Modifier::LINEAR, vec![(0, 260)]);
        assert_eq!(
            import_dmabuf_texture(&dev1, &unaligned_stride).unwrap_err(),
            RendererError::UnsupportedFormat
        );
        assert_eq!(
            import_dmabuf_output_target(&dev1, &unaligned_stride).unwrap_err(),
            RendererError::UnsupportedFormat
        );

        let unaligned_offset =
            make_dummy_dmabuf(64, 64, ARGB8888, Modifier::LINEAR, vec![(64, 256)]);
        assert_eq!(
            import_dmabuf_texture(&dev1, &unaligned_offset).unwrap_err(),
            RendererError::UnsupportedFormat
        );
        assert_eq!(
            import_dmabuf_output_target(&dev1, &unaligned_offset).unwrap_err(),
            RendererError::UnsupportedFormat
        );

        // Invalid two-plane linear YUV dma-bufs: odd dimensions, wrong plane count, unaligned chroma offset/stride.
        for (w, h, planes) in [
            (63, 64, vec![(0, 256), (16384, 256)]),
            (64, 63, vec![(0, 256), (16384, 256)]),
            (64, 64, vec![(0, 256)]),
            (64, 64, vec![(0, 256), (16384 + 128, 256)]),
            (64, 64, vec![(0, 256), (16384, 260)]),
        ] {
            let bad_nv12 = make_dummy_dmabuf(w, h, NV12, Modifier::LINEAR, planes.clone());
            assert_eq!(
                import_dmabuf_texture(&dev1, &bad_nv12).unwrap_err(),
                RendererError::UnsupportedFormat
            );
            let bad_p010 = make_dummy_dmabuf(w, h, P010, Modifier::LINEAR, planes);
            assert_eq!(
                import_dmabuf_texture(&dev1, &bad_p010).unwrap_err(),
                RendererError::UnsupportedFormat
            );
        }

        let unsupported_out =
            make_dummy_dmabuf(64, 64, ARGB2101010, Modifier::LINEAR, vec![(0, 256)]);
        assert_eq!(
            import_dmabuf_output_target(&dev1, &unsupported_out).unwrap_err(),
            RendererError::UnsupportedFormat
        );

        // Invalid SHM / RGBA uploads.
        for bad_fourcc in [DrmFourcc::Abgr8888, DrmFourcc::Nv12, DrmFourcc::P010] {
            let img = ShmImage {
                bytes: &[0u8; 64],
                width: 4,
                height: 4,
                stride: 16,
                fourcc: bad_fourcc,
            };
            assert_eq!(
                import_shm_texture(&dev1, img).unwrap_err(),
                RendererError::UnsupportedFormat
            );
        }
        let short_shm = ShmImage {
            bytes: &[0u8; 63],
            width: 4,
            height: 4,
            stride: 16,
            fourcc: DrmFourcc::Argb8888,
        };
        assert_eq!(import_shm_texture(&dev1, short_shm).unwrap_err(), RendererError::UploadFailed);
        assert_eq!(
            upload_rgba_texture(&dev1, &[0u8; 63], 4, 4).unwrap_err(),
            RendererError::UploadFailed
        );
        assert_eq!(
            upload_rgba_texture(&dev1, &[0u8; 64], 0, 4).unwrap_err(),
            RendererError::UploadFailed
        );
        assert_eq!(create_offscreen_target(&dev1, 0, 64).unwrap_err(), RendererError::TargetFailed);

        // Cross-device ownership checks.
        let tex_dev1 = upload_rgba_texture(&dev1, &[0xAAu8; 16], 2, 2).expect("upload rgba");
        assert!(downcast_texture(&tex_dev1, dev1.device_id()).is_some());
        assert!(downcast_texture(&tex_dev1, dev2.device_id()).is_none());

        let offscreen_dev1 = create_offscreen_target(&dev1, 32, 32).expect("create offscreen");
        assert!(
            resolve_target(&offscreen_dev1, dev1.device_id(), RendererError::RenderFailed).is_ok()
        );
        assert!(matches!(
            resolve_target(&offscreen_dev1, dev2.device_id(), RendererError::RenderFailed),
            Err(RendererError::RenderFailed)
        ));
        assert!(matches!(
            resolve_target(&offscreen_dev1, dev2.device_id(), RendererError::ReadbackFailed),
            Err(RendererError::ReadbackFailed)
        ));
    }

    #[test]
    fn live_import_shm_rgba_dmabuf_and_offscreen_on_navi31() {
        let Some(dev) = open_test_navi31() else {
            return;
        };

        // 1. All 8 M3b SHM formats with non-256B-aligned source stride.
        let shm_cases = [
            (DrmFourcc::Argb8888, LinearColorFormat::Argb8888, false, 4usize),
            (DrmFourcc::Xrgb8888, LinearColorFormat::Xrgb8888, true, 4),
            (DrmFourcc::Argb2101010, LinearColorFormat::Argb2101010, false, 4),
            (DrmFourcc::Xrgb2101010, LinearColorFormat::Xrgb2101010, true, 4),
            (DrmFourcc::Abgr2101010, LinearColorFormat::Abgr2101010, false, 4),
            (DrmFourcc::Xbgr2101010, LinearColorFormat::Xbgr2101010, true, 4),
            (DrmFourcc::Abgr16161616f, LinearColorFormat::Abgr16161616F, false, 8),
            (DrmFourcc::Xbgr16161616f, LinearColorFormat::Xbgr16161616F, true, 8),
        ];

        for (fourcc, expected_fmt, expected_opaque, bpp) in shm_cases {
            let w = 7usize;
            let h = 5usize;
            let src_stride = (w + 1) * bpp;
            let mut bytes = vec![0u8; src_stride * h];
            for y in 0..h {
                for x in 0..(w * bpp) {
                    bytes[y * src_stride + x] = ((y * 17 + x) & 0xFF) as u8;
                }
            }
            let tex = import_shm_texture(
                &dev,
                ShmImage {
                    bytes: &bytes,
                    width: w as i32,
                    height: h as i32,
                    stride: src_stride,
                    fourcc,
                },
            )
            .unwrap_or_else(|e| panic!("import_shm_texture({fourcc:?}) failed: {e}"));

            assert_eq!(tex.device_id, dev.device_id());
            assert_eq!(tex.format, expected_fmt);
            assert_eq!(tex.is_opaque_format, expected_opaque);
            assert_eq!(tex.surface.va % GFX11_LINEAR_ALIGN_BYTES, 0);
            assert_eq!(tex.surface.stride_bytes, 256);
            assert!(tex.dmabuf_fds.is_empty());
            assert_eq!(
                tex.img_rsrc,
                build_sq_img_rsrc_linear(tex.surface, LinearTexFormat::Color(expected_fmt))
                    .unwrap()
            );

            let bo_bytes = tex.bo.as_slice().expect("SHM upload BO is CPU mapped");
            for y in 0..h {
                assert_eq!(
                    &bo_bytes[y * 256..y * 256 + w * bpp],
                    &bytes[y * src_stride..y * src_stride + w * bpp]
                );
            }
        }

        // 2. upload_rgba_texture
        let rgba_pixels: Vec<u8> = (0..(5 * 3 * 4))
            .map(|i| (i as u8).wrapping_mul(3))
            .collect();
        let rgba_tex = upload_rgba_texture(&dev, &rgba_pixels, 5, 3).expect("upload_rgba_texture");
        assert_eq!(rgba_tex.format, LinearColorFormat::Abgr8888);
        assert!(!rgba_tex.is_opaque_format);
        assert_eq!(rgba_tex.surface.va % GFX11_LINEAR_ALIGN_BYTES, 0);
        assert_eq!(rgba_tex.surface.stride_bytes, 256);
        assert_eq!(
            rgba_tex.img_rsrc,
            build_sq_img_rsrc_linear(
                rgba_tex.surface,
                LinearTexFormat::Color(LinearColorFormat::Abgr8888)
            )
            .unwrap()
        );

        // 3. Linear GBM DmaBuf texture and output target (including Xrgb8888 CB parity).
        let gbm_fd = open_matching_render_node(dev.raw_fd()).expect("open render node for GBM");
        let gbm = GbmDevice::new(&DrmFd::from_owned(gbm_fd)).expect("create GbmDevice");
        for (fourcc, expected_fmt, expected_opaque) in [
            (DrmFourcc::Xrgb8888, LinearColorFormat::Xrgb8888, true),
            (DrmFourcc::Xrgb2101010, LinearColorFormat::Xrgb2101010, true),
        ] {
            let gbm_bo = gbm.create_bo_with_size(
                64,
                64,
                fourcc,
                UseFlags::RENDERING | UseFlags::SCANOUT,
                &[Modifier::LINEAR],
            );
            let dmabuf = gbm_bo.dmabuf().expect("linear scanout BO exports dmabuf");
            assert_eq!(dmabuf.modifier, Modifier::LINEAR);

            let dmabuf_tex = import_dmabuf_texture(&dev, &dmabuf).expect("import_dmabuf_texture");
            assert!(dmabuf_tex.bo.is_foreign());
            assert_eq!(dmabuf_tex.format, expected_fmt);
            assert_eq!(dmabuf_tex.is_opaque_format, expected_opaque);
            assert_eq!(dmabuf_tex.surface.va % GFX11_LINEAR_ALIGN_BYTES, 0);
            assert_eq!(dmabuf_tex.surface.stride_bytes % 256, 0);
            assert_eq!(dmabuf_tex.dmabuf_fds.len(), 1);
            assert!(downcast_texture(&dmabuf_tex, dev.device_id()).is_some());

            let out_target =
                import_dmabuf_output_target(&dev, &dmabuf).expect("import_dmabuf_output_target");
            assert!(out_target.bo.is_foreign());
            assert_eq!(out_target.format, expected_fmt);
            assert_eq!(out_target.surface.va % GFX11_LINEAR_ALIGN_BYTES, 0);
            assert_eq!(out_target.dmabuf_fds.len(), 1);
            if fourcc == DrmFourcc::Xrgb8888 {
                assert_eq!(out_target.cb_regs.attrib, 0);
            }
            let view = resolve_target(&out_target, dev.device_id(), RendererError::RenderFailed)
                .expect("resolve output target");
            assert!(view.is_external);
            assert_eq!(view.default_clear_color, OUTPUT_BACKGROUND);
            assert!(view.dmabuf_fds.is_some());
        }

        // 4. Offscreen target
        let offscreen = create_offscreen_target(&dev, 64, 32).expect("create_offscreen_target");
        assert!(!offscreen.bo.is_foreign());
        assert_eq!(offscreen.format, LinearColorFormat::Argb8888);
        assert_eq!(offscreen.width(), 64);
        assert_eq!(offscreen.height(), 32);
        assert_eq!(offscreen.surface.va % GFX11_LINEAR_ALIGN_BYTES, 0);
        assert_eq!(offscreen.surface.stride_bytes, 256);
        let view = resolve_target(&offscreen, dev.device_id(), RendererError::RenderFailed)
            .expect("resolve offscreen target");
        assert!(!view.is_external);
        assert_eq!(view.default_clear_color, [0.0, 0.0, 0.0, 0.0]);
        assert!(view.dmabuf_fds.is_none());
    }

    #[test]
    fn live_import_linear_nv12_and_p010_dmabuf_on_navi31() {
        let Some(dev) = open_test_navi31() else {
            return;
        };

        let w = 64u32;
        let h = 32u32;
        let cw = w / 2;
        let ch = h / 2;

        let nv12_luma: Vec<u8> = (0..(w * h) as usize)
            .map(|i| ((i * 7) & 0xFF) as u8)
            .collect();
        let nv12_chroma: Vec<u8> = (0..(cw * ch * 2) as usize)
            .map(|i| ((i * 11 + 3) & 0xFF) as u8)
            .collect();

        let mut p010_luma = Vec::with_capacity((w * h * 2) as usize);
        for i in 0..(w * h) as usize {
            let sample = (((i * 13) & 0x3FF) as u16) << 6;
            p010_luma.extend_from_slice(&sample.to_le_bytes());
        }
        let mut p010_chroma = Vec::with_capacity((cw * ch * 4) as usize);
        for i in 0..(cw * ch * 2) as usize {
            let sample = (((i * 19 + 5) & 0x3FF) as u16) << 6;
            p010_chroma.extend_from_slice(&sample.to_le_bytes());
        }

        let cases = [
            (
                DrmFourcc::Nv12,
                YUV_BT709_LIMITED_8,
                LinearTexFormat::R8Unorm,
                LinearTexFormat::Rg88Unorm,
                &nv12_luma[..],
                &nv12_chroma[..],
            ),
            (
                DrmFourcc::P010,
                YUV_BT709_LIMITED_10,
                LinearTexFormat::R16Unorm,
                LinearTexFormat::Rg1616Unorm,
                &p010_luma[..],
                &p010_chroma[..],
            ),
        ];

        for (fourcc, expected_yuv_mode, luma_fmt, chroma_fmt, luma_rows, chroma_rows) in cases {
            for disjoint in [false, true] {
                let dmabuf = make_test_linear_yuv_dmabuf(
                    dev.raw_fd(),
                    fourcc,
                    w,
                    h,
                    luma_rows,
                    chroma_rows,
                    disjoint,
                )
                .unwrap_or_else(|e| {
                    panic!(
                        "make_test_linear_yuv_dmabuf({fourcc:?}, disjoint={disjoint}) failed: {e}"
                    )
                });

                let tex = import_dmabuf_texture(&dev, &dmabuf).unwrap_or_else(|e| {
                    panic!("import_dmabuf_texture({fourcc:?}, disjoint={disjoint}) failed: {e}")
                });

                assert_eq!(tex.device_id, dev.device_id());
                assert!(tex.bo.is_foreign());
                assert!(tex.is_opaque_format);
                assert_eq!(tex.yuv_mode(), expected_yuv_mode);
                assert_eq!(tex.yuv_size(), [w as f32, h as f32]);
                assert_eq!(tex.dmabuf_fds.len(), if disjoint { 2 } else { 1 });
                assert_eq!(tex.surface.width, w);
                assert_eq!(tex.surface.height, h);
                assert_eq!(tex.surface.va % GFX11_LINEAR_ALIGN_BYTES, 0);
                assert_eq!(tex.surface.stride_bytes % 256, 0);
                assert_eq!(tex.img_rsrc, build_sq_img_rsrc_linear(tex.surface, luma_fmt).unwrap());

                let chroma_bo = tex.chroma_bo.as_ref().expect("YUV texture has chroma_bo");
                assert!(chroma_bo.is_foreign());
                if disjoint {
                    assert_ne!(tex.bo.handle(), chroma_bo.handle());
                } else {
                    assert_eq!(tex.bo.handle(), chroma_bo.handle());
                }
                let chroma_surface = LinearSurfaceDesc {
                    va: chroma_bo.va().expect("chroma_bo VA") + u64::from(dmabuf.planes[1].offset),
                    width: cw,
                    height: ch,
                    stride_bytes: dmabuf.planes[1].stride,
                };
                assert_eq!(
                    tex.chroma_img_rsrc,
                    Some(build_sq_img_rsrc_linear(chroma_surface, chroma_fmt).unwrap())
                );
                assert!(downcast_texture(&tex, dev.device_id()).is_some());
            }
        }
    }
}
