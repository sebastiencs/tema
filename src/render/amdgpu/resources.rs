//! AMDGPU linear and GFX11 tiled/DCC textures, render targets, buffer import/upload, and sync helpers.

#![allow(dead_code)]

use std::{
    any::Any,
    cell::RefCell,
    collections::HashSet,
    fmt,
    os::fd::{AsFd, AsRawFd, OwnedFd},
    rc::Rc,
};

use crate::{
    dmabuf::{
        export_sync_file, import_sync_file, sync_file_export_unsupported, DmaBuf, DmaBufPlane,
        DMA_BUF_SYNC_READ,
    },
    drm::Modifier,
    kms::DrmFourcc,
    region::RectI,
    render::{
        color_pipeline::{YUV_BT709_LIMITED_10, YUV_BT709_LIMITED_8},
        OffscreenTarget, RenderDeviceId, RenderTarget, RendererError, ShmImage, Texture,
        OUTPUT_BACKGROUND,
    },
    sync::wait_sync_file_cpu,
};

use super::{
    descriptors::{
        build_cb_color0_linear, build_cb_color0_tiled, build_sq_img_rsrc_linear,
        build_sq_img_rsrc_tiled, dcc_block_layout, decode_amd_gfx11_modifier,
        tiled_block_dimensions, AmdGfx11TileMode, CbColorTargetRegs, DccSurfaceDesc,
        DecodedAmdModifier, DecodedDccModifier, LinearColorFormat, LinearSurfaceDesc,
        LinearTexFormat, GFX11_LINEAR_ALIGN_BYTES, GFX11_MAX_DIM,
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
    pub meta_bo: Option<Rc<GpuBo>>,
    pub surface: LinearSurfaceDesc,
    pub format: LinearColorFormat, // Argb8888 placeholder for YUV (unused when yuv_mode != 0)
    pub img_rsrc: [u32; 8],
    pub chroma_img_rsrc: Option<[u32; 8]>,
    pub is_opaque_format: bool,
    pub yuv_mode: u32,
    pub yuv_size: [f32; 2],
    /// Deduplicated foreign dma-buf plane fds (empty for SHM/RGBA uploads).
    pub dmabuf_fds: Rc<Vec<OwnedFd>>,
    /// Sync file from the latest explicit-sync GPU submission that sampled this texture.
    pub last_gfx_use: Rc<RefCell<Option<Rc<OwnedFd>>>>,
}

impl AmdGpuTexture {
    pub(crate) fn set_last_gfx_use(&self, sync_fd: Option<Rc<OwnedFd>>) {
        *self.last_gfx_use.borrow_mut() = sync_fd;
    }

    /// Returns `Ok(Some(fd))` if `last_gfx_use` is present and still unsignaled
    /// (checked non-blockingly via `crate::sync::AcquireSync::SyncFile(...).is_ready_now()`).
    /// Clears `last_gfx_use` and returns `Ok(None)` when already signaled.
    /// Returns `Err` if `try_clone_to_owned()` fails (never silently treating an unsignaled
    /// BO as idle).
    pub(crate) fn unsignaled_gfx_use_fd(&self) -> std::io::Result<Option<OwnedFd>> {
        let maybe_fd = self.last_gfx_use.borrow().as_ref().map(Rc::clone);
        let Some(fd) = maybe_fd else {
            return Ok(None);
        };
        if crate::sync::AcquireSync::SyncFile(Rc::clone(&fd)).is_ready_now() {
            *self.last_gfx_use.borrow_mut() = None;
            return Ok(None);
        }
        fd.as_fd().try_clone_to_owned().map(Some)
    }

    /// Returns `(mapped_mut_ptr, mapped_len, stride_bytes)` for linear CPU-mapped non-YUV SHM BOs
    /// (deriving `mapped_len` from `self.bo.as_slice().map(|s| s.len())` so `Doorbell` is excluded).
    pub(crate) fn mapped_write_target(&self) -> Option<(*mut u8, usize, usize)> {
        if self.yuv_mode != 0 || self.bo.is_foreign() {
            return None;
        }
        let mapped_len = self.bo.as_slice()?.len();
        let ptr = self.bo.mapped_ptr()?;
        Some((ptr, mapped_len, self.surface.stride_bytes as usize))
    }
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
            .field("meta_bo_handle", &self.meta_bo.as_ref().map(|b| b.handle()))
            .field("yuv_mode", &self.yuv_mode)
            .field("yuv_size", &self.yuv_size)
            .field("has_last_gfx_use", &self.last_gfx_use.borrow().is_some())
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
    pub sample_img_rsrc: [u32; 8],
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
    pub sample_img_rsrc: [u32; 8],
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
    pub sample_img_rsrc: [u32; 8],
    pub default_clear_color: [f32; 4],
    pub dmabuf_fds: Option<Rc<Vec<OwnedFd>>>,
    pub is_external: bool,
}

pub(crate) fn target_sample_format(format: LinearColorFormat) -> LinearColorFormat {
    if format == LinearColorFormat::Xrgb8888 {
        LinearColorFormat::Argb8888
    } else {
        format
    }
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
            sample_img_rsrc: output.sample_img_rsrc,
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
            sample_img_rsrc: offscreen.sample_img_rsrc,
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
        DrmFourcc::Abgr8888 => Ok((LinearColorFormat::Abgr8888, false)),
        DrmFourcc::Xbgr8888 => Ok((LinearColorFormat::Xbgr8888, true)),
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

fn validate_tiled_plane_layout(
    plane: &DmaBufPlane,
    width: u32,
    height: u32,
    tile: AmdGfx11TileMode,
    bpp: u32,
    err_kind: &RendererError,
) -> Result<u64, RendererError> {
    let (block_w, block_h, block_bytes) =
        tiled_block_dimensions(tile, bpp).map_err(|_| RendererError::UnsupportedFormat)?;
    if width == 0
        || height == 0
        || width > GFX11_MAX_DIM
        || height > GFX11_MAX_DIM
        || u64::from(plane.offset) % block_bytes != 0
    {
        return Err(RendererError::UnsupportedFormat);
    }

    let expected_stride = width
        .checked_next_multiple_of(block_w)
        .and_then(|w| w.checked_mul(bpp))
        .ok_or(RendererError::UnsupportedFormat)?;
    if plane.stride != expected_stride {
        return Err(RendererError::UnsupportedFormat);
    }

    let tiles_x = u64::from(plane.stride) / (u64::from(block_w) * u64::from(bpp));
    let tiles_y = u64::from(height.div_ceil(block_h));
    let plane_bytes = tiles_x
        .checked_mul(tiles_y)
        .and_then(|t| t.checked_mul(block_bytes))
        .ok_or_else(|| err_kind.clone())?;
    u64::from(plane.offset)
        .checked_add(plane_bytes)
        .ok_or_else(|| err_kind.clone())
}

fn validate_dcc_plane_layout(
    plane: &DmaBufPlane,
    width: u32,
    height: u32,
    pipe_xor_bits: u8,
    packers: u8,
    pipe_aligned: bool,
    err_kind: &RendererError,
) -> Result<(u64, u64), RendererError> {
    if width == 0 || height == 0 || width > GFX11_MAX_DIM || height > GFX11_MAX_DIM {
        return Err(RendererError::UnsupportedFormat);
    }
    let (dcc_bw, dcc_bh, dcc_block_bytes) = dcc_block_layout(pipe_xor_bits, packers, pipe_aligned);
    if u64::from(plane.offset) % dcc_block_bytes != 0 {
        return Err(RendererError::UnsupportedFormat);
    }
    let min_stride = width
        .checked_next_multiple_of(dcc_bw)
        .ok_or(RendererError::UnsupportedFormat)?;
    if plane.stride < min_stride || plane.stride % dcc_bw != 0 {
        return Err(RendererError::UnsupportedFormat);
    }

    let blocks_x = u64::from(plane.stride) / u64::from(dcc_bw);
    let blocks_y = u64::from(height.div_ceil(dcc_bh));
    let dcc_bytes = blocks_x
        .checked_mul(blocks_y)
        .and_then(|b| b.checked_mul(dcc_block_bytes))
        .ok_or_else(|| err_kind.clone())?;
    let min_size = u64::from(plane.offset)
        .checked_add(dcc_bytes)
        .ok_or_else(|| err_kind.clone())?;
    Ok((min_size, dcc_block_bytes))
}

fn import_plane_bo_va(
    device: &Rc<AmdGpuDevice>,
    plane: &DmaBufPlane,
    min_size: u64,
    va_align: u64,
    err_kind: &RendererError,
) -> Result<(Rc<GpuBo>, u64), RendererError> {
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
    if surface_va % va_align != 0 {
        return Err(RendererError::UnsupportedFormat);
    }
    Ok((bo, surface_va))
}

fn import_plane_bo_surface(
    device: &Rc<AmdGpuDevice>,
    plane: &DmaBufPlane,
    width: u32,
    height: u32,
    min_size: u64,
    va_align: u64,
    err_kind: &RendererError,
) -> Result<(Rc<GpuBo>, LinearSurfaceDesc), RendererError> {
    let (bo, va) = import_plane_bo_va(device, plane, min_size, va_align, err_kind)?;
    Ok((bo, LinearSurfaceDesc { va, width, height, stride_bytes: plane.stride }))
}

fn dedup_dmabuf_fds(
    planes: &[DmaBufPlane],
    err_kind: &RendererError,
) -> Result<Rc<Vec<OwnedFd>>, RendererError> {
    distinct_plane_fds(planes).map(Rc::new).map_err(|e| {
        log::warn!("amdgpu dma-buf plane fd dedup failed: {e}");
        err_kind.clone()
    })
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
    let (bo, surface) = import_plane_bo_surface(
        device,
        &source.planes[0],
        w,
        h,
        min_size,
        GFX11_LINEAR_ALIGN_BYTES,
        &err_kind,
    )?;
    let dmabuf_fds = dedup_dmabuf_fds(&source.planes, &err_kind)?;

    Ok((bo, surface, dmabuf_fds))
}

fn import_yuv_dmabuf_texture(
    device: &Rc<AmdGpuDevice>,
    source: &DmaBuf,
    tile: Option<AmdGfx11TileMode>,
    yuv_mode: u32,
    luma_fmt: LinearTexFormat,
    chroma_fmt: LinearTexFormat,
) -> Result<AmdGpuTexture, RendererError> {
    if source.planes.len() != 2 || tile == Some(AmdGfx11TileMode::Sw64KbD) {
        return Err(RendererError::UnsupportedFormat);
    }
    if source.width <= 0 || source.height <= 0 {
        return Err(RendererError::UnsupportedFormat);
    }
    let w = source.width as u32;
    let h = source.height as u32;
    if w > GFX11_MAX_DIM || h > GFX11_MAX_DIM {
        return Err(RendererError::UnsupportedFormat);
    }
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);

    let (luma_min_size, chroma_min_size, va_align) = match tile {
        None => (
            validate_linear_plane_layout(
                &source.planes[0],
                w,
                h,
                luma_fmt.bytes_per_pixel(),
                &RendererError::ImportFailed,
            )?,
            validate_linear_plane_layout(
                &source.planes[1],
                cw,
                ch,
                chroma_fmt.bytes_per_pixel(),
                &RendererError::ImportFailed,
            )?,
            GFX11_LINEAR_ALIGN_BYTES,
        ),
        Some(tile_mode) => (
            validate_tiled_plane_layout(
                &source.planes[0],
                w,
                h,
                tile_mode,
                luma_fmt.bytes_per_pixel(),
                &RendererError::ImportFailed,
            )?,
            validate_tiled_plane_layout(
                &source.planes[1],
                cw,
                ch,
                tile_mode,
                chroma_fmt.bytes_per_pixel(),
                &RendererError::ImportFailed,
            )?,
            tile_mode.block_bytes(),
        ),
    };

    let (luma_bo, luma_surface) = import_plane_bo_surface(
        device,
        &source.planes[0],
        w,
        h,
        luma_min_size,
        va_align,
        &RendererError::ImportFailed,
    )?;
    let (chroma_bo, chroma_surface) = import_plane_bo_surface(
        device,
        &source.planes[1],
        cw,
        ch,
        chroma_min_size,
        va_align,
        &RendererError::ImportFailed,
    )?;

    let (luma_img_rsrc, chroma_img_rsrc) = match tile {
        None => (
            build_sq_img_rsrc_linear(luma_surface, luma_fmt)
                .map_err(|_| RendererError::UnsupportedFormat)?,
            build_sq_img_rsrc_linear(chroma_surface, chroma_fmt)
                .map_err(|_| RendererError::UnsupportedFormat)?,
        ),
        Some(tile_mode) => (
            build_sq_img_rsrc_tiled(luma_surface, tile_mode, None, luma_fmt)
                .map_err(|_| RendererError::UnsupportedFormat)?,
            build_sq_img_rsrc_tiled(chroma_surface, tile_mode, None, chroma_fmt)
                .map_err(|_| RendererError::UnsupportedFormat)?,
        ),
    };

    let dmabuf_fds = dedup_dmabuf_fds(&source.planes, &RendererError::ImportFailed)?;

    Ok(AmdGpuTexture {
        device_id: device.device_id(),
        bo: luma_bo,
        chroma_bo: Some(chroma_bo),
        meta_bo: None,
        surface: luma_surface,
        format: LinearColorFormat::Argb8888,
        img_rsrc: luma_img_rsrc,
        chroma_img_rsrc: Some(chroma_img_rsrc),
        is_opaque_format: true,
        yuv_mode,
        yuv_size: [w as f32, h as f32],
        dmabuf_fds,
        last_gfx_use: Rc::new(RefCell::new(None)),
    })
}

fn import_tiled_color_dmabuf_texture(
    device: &Rc<AmdGpuDevice>,
    source: &DmaBuf,
    tile: AmdGfx11TileMode,
    dcc: Option<DecodedDccModifier>,
) -> Result<AmdGpuTexture, RendererError> {
    let (format, _) = parse_m3b_color_fourcc(source.format.drm)?;
    let bpp = format.bytes_per_pixel();
    let w = source.width as u32;
    let h = source.height as u32;

    if tile == AmdGfx11TileMode::Sw64KbD && (bpp < 8 || dcc.is_some()) {
        return Err(RendererError::UnsupportedFormat);
    }

    match dcc {
        None => {
            if source.planes.len() != 1 {
                return Err(RendererError::UnsupportedFormat);
            }
            let min_size = validate_tiled_plane_layout(
                &source.planes[0],
                w,
                h,
                tile,
                bpp,
                &RendererError::ImportFailed,
            )?;
            let (bo, surface) = import_plane_bo_surface(
                device,
                &source.planes[0],
                w,
                h,
                min_size,
                tile.block_bytes(),
                &RendererError::ImportFailed,
            )?;
            let img_rsrc =
                build_sq_img_rsrc_tiled(surface, tile, None, LinearTexFormat::Color(format))
                    .map_err(|_| RendererError::UnsupportedFormat)?;
            let dmabuf_fds = dedup_dmabuf_fds(&source.planes, &RendererError::ImportFailed)?;

            Ok(AmdGpuTexture {
                device_id: device.device_id(),
                bo,
                chroma_bo: None,
                meta_bo: None,
                surface,
                format,
                img_rsrc,
                chroma_img_rsrc: None,
                is_opaque_format: !source.format.has_alpha,
                yuv_mode: 0,
                yuv_size: [0.0, 0.0],
                dmabuf_fds,
                last_gfx_use: Rc::new(RefCell::new(None)),
            })
        }
        Some(dcc_mod) => {
            if bpp != 4 {
                return Err(RendererError::UnsupportedFormat);
            }
            let expected_planes = if dcc_mod.retile { 3 } else { 2 };
            if source.planes.len() != expected_planes {
                return Err(RendererError::UnsupportedFormat);
            }

            let info = device.info();
            let plane0_min_size = validate_tiled_plane_layout(
                &source.planes[0],
                w,
                h,
                tile,
                4,
                &RendererError::ImportFailed,
            )?;

            let (
                bound_dcc_plane,
                bound_dcc_min_size,
                bound_dcc_block_bytes,
                retile_plane1_min_size,
            ) = if dcc_mod.retile {
                let (plane1_min_size, _) = validate_dcc_plane_layout(
                    &source.planes[1],
                    w,
                    h,
                    info.pipe_xor_bits,
                    info.packers,
                    false,
                    &RendererError::ImportFailed,
                )?;
                let (plane2_min_size, plane2_block_bytes) = validate_dcc_plane_layout(
                    &source.planes[2],
                    w,
                    h,
                    info.pipe_xor_bits,
                    info.packers,
                    true,
                    &RendererError::ImportFailed,
                )?;
                (&source.planes[2], plane2_min_size, plane2_block_bytes, Some(plane1_min_size))
            } else {
                let (plane1_min_size, plane1_block_bytes) = validate_dcc_plane_layout(
                    &source.planes[1],
                    w,
                    h,
                    info.pipe_xor_bits,
                    info.packers,
                    dcc_mod.pipe_aligned,
                    &RendererError::ImportFailed,
                )?;
                (&source.planes[1], plane1_min_size, plane1_block_bytes, None)
            };

            let (bo, surface) = import_plane_bo_surface(
                device,
                &source.planes[0],
                w,
                h,
                plane0_min_size,
                tile.block_bytes(),
                &RendererError::ImportFailed,
            )?;
            if let Some(plane1_min_size) = retile_plane1_min_size {
                // Validate plane 1 after importing plane 0 so the standard shared-BO layout
                // hits HandleTable's refcount fast path without a redundant VA map/unmap cycle.
                let _display_dcc_bo = device
                    .import_dmabuf_bo(source.planes[1].fd.as_fd(), plane1_min_size)
                    .map_err(|e| {
                        log::warn!("amdgpu DCC_RETILE plane 1 dma-buf validation failed: {e}");
                        RendererError::ImportFailed
                    })?;
            }
            let (meta_bo, dcc_va) = import_plane_bo_va(
                device,
                bound_dcc_plane,
                bound_dcc_min_size,
                bound_dcc_block_bytes,
                &RendererError::ImportFailed,
            )?;
            let img_rsrc = build_sq_img_rsrc_tiled(
                surface,
                tile,
                Some(DccSurfaceDesc {
                    dcc_va,
                    pipe_aligned: dcc_mod.pipe_aligned,
                    max_compressed_block: dcc_mod.max_compressed_block,
                }),
                LinearTexFormat::Color(format),
            )
            .map_err(|_| RendererError::UnsupportedFormat)?;
            let dmabuf_fds = dedup_dmabuf_fds(&source.planes, &RendererError::ImportFailed)?;

            Ok(AmdGpuTexture {
                device_id: device.device_id(),
                bo,
                chroma_bo: None,
                meta_bo: Some(meta_bo),
                surface,
                format,
                img_rsrc,
                chroma_img_rsrc: None,
                is_opaque_format: !source.format.has_alpha,
                yuv_mode: 0,
                yuv_size: [0.0, 0.0],
                dmabuf_fds,
                last_gfx_use: Rc::new(RefCell::new(None)),
            })
        }
    }
}

pub(crate) fn import_dmabuf_texture(
    device: &Rc<AmdGpuDevice>,
    source: &DmaBuf,
) -> Result<AmdGpuTexture, RendererError> {
    if source.width <= 0 || source.height <= 0 || source.planes.is_empty() {
        return Err(RendererError::ImportFailed);
    }
    let info = device.info();
    let decoded =
        decode_amd_gfx11_modifier(source.modifier.as_u64(), info.pipe_xor_bits, info.packers)
            .ok_or(RendererError::UnsupportedFormat)?;

    match decoded {
        DecodedAmdModifier::Linear => {
            match source.format.drm {
                DrmFourcc::Nv12 => {
                    return import_yuv_dmabuf_texture(
                        device,
                        source,
                        None,
                        YUV_BT709_LIMITED_8,
                        LinearTexFormat::R8Unorm,
                        LinearTexFormat::Rg88Unorm,
                    );
                }
                DrmFourcc::P010 => {
                    return import_yuv_dmabuf_texture(
                        device,
                        source,
                        None,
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
                meta_bo: None,
                surface,
                format,
                img_rsrc,
                chroma_img_rsrc: None,
                is_opaque_format: !source.format.has_alpha,
                yuv_mode: 0,
                yuv_size: [0.0, 0.0],
                dmabuf_fds,
                last_gfx_use: Rc::new(RefCell::new(None)),
            })
        }
        DecodedAmdModifier::Tiled { tile, dcc } => match source.format.drm {
            DrmFourcc::Nv12 => {
                if dcc.is_some() {
                    return Err(RendererError::UnsupportedFormat);
                }
                import_yuv_dmabuf_texture(
                    device,
                    source,
                    Some(tile),
                    YUV_BT709_LIMITED_8,
                    LinearTexFormat::R8Unorm,
                    LinearTexFormat::Rg88Unorm,
                )
            }
            DrmFourcc::P010 => {
                if dcc.is_some() {
                    return Err(RendererError::UnsupportedFormat);
                }
                import_yuv_dmabuf_texture(
                    device,
                    source,
                    Some(tile),
                    YUV_BT709_LIMITED_10,
                    LinearTexFormat::R16Unorm,
                    LinearTexFormat::Rg1616Unorm,
                )
            }
            _ => import_tiled_color_dmabuf_texture(device, source, tile, dcc),
        },
    }
}

pub(crate) fn import_dmabuf_output_target(
    device: &Rc<AmdGpuDevice>,
    source: &DmaBuf,
) -> Result<AmdGpuOutputTarget, RendererError> {
    if source.width <= 0 || source.height <= 0 || source.planes.is_empty() {
        return Err(RendererError::TargetFailed);
    }
    let info = device.info();
    let decoded =
        decode_amd_gfx11_modifier(source.modifier.as_u64(), info.pipe_xor_bits, info.packers)
            .ok_or(RendererError::UnsupportedFormat)?;

    match decoded {
        DecodedAmdModifier::Linear => {
            let format = parse_m3b_output_fourcc(source.format.drm)?;
            let (bo, surface, dmabuf_fds) =
                import_linear_dmabuf_common(device, source, format, RendererError::TargetFailed)?;

            // Keep FORCE_DST_ALPHA_1 = 0 on Xrgb8888 to match VulkanRenderer's B8G8R8A8_UNORM
            // rendering and raw byte-3 readback parity; KMS scanout ignores byte 3.
            let cb_format = target_sample_format(format);
            let cb_regs = build_cb_color0_linear(surface, cb_format)
                .map_err(|_| RendererError::UnsupportedFormat)?;
            let sample_img_rsrc =
                build_sq_img_rsrc_linear(surface, LinearTexFormat::Color(cb_format))
                    .map_err(|_| RendererError::UnsupportedFormat)?;

            Ok(AmdGpuOutputTarget {
                device_id: device.device_id(),
                bo,
                surface,
                format,
                cb_regs,
                sample_img_rsrc,
                dmabuf_fds,
            })
        }
        DecodedAmdModifier::Tiled { tile, dcc: None } => {
            let format = parse_m3b_output_fourcc(source.format.drm)?;
            if tile == AmdGfx11TileMode::Sw64KbD || source.planes.len() != 1 {
                return Err(RendererError::UnsupportedFormat);
            }
            let w = source.width as u32;
            let h = source.height as u32;
            let min_size = validate_tiled_plane_layout(
                &source.planes[0],
                w,
                h,
                tile,
                format.bytes_per_pixel(),
                &RendererError::TargetFailed,
            )?;
            let (bo, surface) = import_plane_bo_surface(
                device,
                &source.planes[0],
                w,
                h,
                min_size,
                tile.block_bytes(),
                &RendererError::TargetFailed,
            )?;
            let dmabuf_fds = dedup_dmabuf_fds(&source.planes, &RendererError::TargetFailed)?;

            // Keep FORCE_DST_ALPHA_1 = 0 on Xrgb8888 to match VulkanRenderer's B8G8R8A8_UNORM
            // rendering and raw byte-3 readback parity; KMS scanout ignores byte 3.
            let cb_format = target_sample_format(format);
            let cb_regs = build_cb_color0_tiled(surface, tile, cb_format)
                .map_err(|_| RendererError::UnsupportedFormat)?;
            let sample_img_rsrc =
                build_sq_img_rsrc_tiled(surface, tile, None, LinearTexFormat::Color(cb_format))
                    .map_err(|_| RendererError::UnsupportedFormat)?;

            Ok(AmdGpuOutputTarget {
                device_id: device.device_id(),
                bo,
                surface,
                format,
                cb_regs,
                sample_img_rsrc,
                dmabuf_fds,
            })
        }
        DecodedAmdModifier::Tiled { dcc: Some(_), .. } => Err(RendererError::UnsupportedFormat),
    }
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
    if stride < row_bytes {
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

fn alloc_linear_color_texture(
    device: &Rc<AmdGpuDevice>,
    w: u32,
    h: u32,
    row_bytes: usize,
    format: LinearColorFormat,
    is_opaque_format: bool,
) -> Result<AmdGpuTexture, RendererError> {
    let gpu_stride = u32::try_from((row_bytes as u64).next_multiple_of(GFX11_LINEAR_ALIGN_BYTES))
        .map_err(|_| RendererError::UploadFailed)?;
    let size = u64::from(gpu_stride)
        .checked_mul(u64::from(h))
        .ok_or(RendererError::UploadFailed)?
        .max(4096);

    let bo = device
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

    let surface = LinearSurfaceDesc { va, width: w, height: h, stride_bytes: gpu_stride };
    let img_rsrc = build_sq_img_rsrc_linear(surface, LinearTexFormat::Color(format))
        .map_err(|_| RendererError::UploadFailed)?;

    Ok(AmdGpuTexture {
        device_id: device.device_id(),
        bo: Rc::new(bo),
        chroma_bo: None,
        meta_bo: None,
        surface,
        format,
        img_rsrc,
        chroma_img_rsrc: None,
        is_opaque_format,
        yuv_mode: 0,
        yuv_size: [0.0, 0.0],
        dmabuf_fds: Rc::new(Vec::new()),
        last_gfx_use: Rc::new(RefCell::new(None)),
    })
}

/// Allocate an uninitialized, persistently-mapped `BoDomain::GttWriteCombined` linear
/// `AmdGpuTexture` for async SHM upload without copying any pixels on the main thread.
pub(crate) fn alloc_linear_shm_texture(
    device: &Rc<AmdGpuDevice>,
    width: i32,
    height: i32,
    fourcc: DrmFourcc,
) -> Result<AmdGpuTexture, RendererError> {
    let (format, is_opaque_format) = parse_m3b_color_fourcc(fourcc)?;
    if width <= 0 || height <= 0 {
        return Err(RendererError::UploadFailed);
    }
    let w = u32::try_from(width).map_err(|_| RendererError::UploadFailed)?;
    let h = u32::try_from(height).map_err(|_| RendererError::UploadFailed)?;
    if w > GFX11_MAX_DIM || h > GFX11_MAX_DIM {
        return Err(RendererError::UploadFailed);
    }
    let row_bytes = (w as usize)
        .checked_mul(format.bytes_per_pixel() as usize)
        .ok_or(RendererError::UploadFailed)?;
    alloc_linear_color_texture(device, w, h, row_bytes, format, is_opaque_format)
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
    let mut tex = alloc_linear_color_texture(device, w, h, row_bytes, format, is_opaque_format)?;
    {
        let bo = Rc::get_mut(&mut tex.bo).ok_or(RendererError::UploadFailed)?;
        let dst = bo.as_mut_slice().ok_or(RendererError::UploadFailed)?;
        let gpu_stride_usize = tex.surface.stride_bytes as usize;
        for y in 0..h as usize {
            let src_off = y * src_stride;
            let dst_off = y * gpu_stride_usize;
            dst[dst_off..dst_off + row_bytes].copy_from_slice(&bytes[src_off..src_off + row_bytes]);
        }
    }
    Ok(tex)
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

/// Pure row-copy helper shared by `update_shm_texture_subrects` and unit tests.
pub(crate) fn copy_shm_subrects_into_linear_slice(
    src: &[u8],
    src_stride: usize,
    width: i32,
    height: i32,
    bpp: usize,
    dst: &mut [u8],
    dst_stride: usize,
    rects: &[RectI],
) -> Result<(), RendererError> {
    checked_rows(width, height, src_stride, bpp, src.len())?;
    checked_rows(width, height, dst_stride, bpp, dst.len())?;
    let Some(bounds) = RectI::new(0, 0, width, height) else {
        return Err(RendererError::UploadFailed);
    };
    for &rect in rects {
        let Some(clamped) = rect.intersection(bounds) else {
            continue;
        };
        if clamped.is_empty() {
            continue;
        }
        let x_bytes = (clamped.x as usize) * bpp;
        let copy_bytes = (clamped.width as usize) * bpp;
        for row in 0..clamped.height as usize {
            let y = clamped.y as usize + row;
            let src_off = y * src_stride + x_bytes;
            let dst_off = y * dst_stride + x_bytes;
            dst[dst_off..dst_off + copy_bytes].copy_from_slice(&src[src_off..src_off + copy_bytes]);
        }
    }
    Ok(())
}

/// Copy only the clamped damaged sub-rects from `image` into an existing linear `AmdGpuTexture`'s
/// CPU-mapped BO. Caller MUST ensure `Rc::strong_count == 1 && Rc::weak_count == 0` on both `tex`
/// and `tex.bo` (no in-flight `PendingFrame` or other holder reading the BO).
pub(crate) fn update_shm_texture_subrects(
    tex: &mut AmdGpuTexture,
    image: ShmImage<'_>,
    rects: &[RectI],
) -> Result<(), RendererError> {
    let (format, _) = parse_m3b_color_fourcc(image.fourcc)?;
    let bpp = format.bytes_per_pixel() as usize;
    let (w, h, _) = checked_rows(image.width, image.height, image.stride, bpp, image.bytes.len())?;
    if tex.yuv_mode != 0
        || tex.format != format
        || tex.surface.width != w
        || tex.surface.height != h
    {
        return Err(RendererError::UploadFailed);
    }
    let bo = Rc::get_mut(&mut tex.bo).ok_or(RendererError::UploadFailed)?;
    let dst = bo.as_mut_slice().ok_or(RendererError::UploadFailed)?;
    let dst_stride = tex.surface.stride_bytes as usize;
    copy_shm_subrects_into_linear_slice(
        image.bytes,
        image.stride,
        image.width,
        image.height,
        bpp,
        dst,
        dst_stride,
        rects,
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
    let sample_img_rsrc =
        build_sq_img_rsrc_linear(surface, LinearTexFormat::Color(target_sample_format(format)))
            .map_err(|_| RendererError::TargetFailed)?;

    Ok(AmdGpuOffscreenTarget {
        device_id: device.device_id(),
        bo: Rc::new(bo),
        surface,
        format,
        cb_regs,
        sample_img_rsrc,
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
    use std::os::fd::BorrowedFd;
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

        let gem = crate::kms::GemHandle::new(handle)
            .ok_or_else(|| "gem_create returned zero handle".to_string())?;
        let borrowed = unsafe { BorrowedFd::borrow_raw(drm_fd) };
        crate::kms::KmsFd::new(&borrowed)
            .prime_handle_to_fd(gem, libc::O_CLOEXEC as u32)
            .map_err(|e| format!("prime_handle_to_fd failed (handle={handle}): {e}"))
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
    if width == 0 || height == 0 || width > GFX11_MAX_DIM || height > GFX11_MAX_DIM {
        return Err(format!("invalid YUV dimensions {width}x{height}"));
    }

    let cw = width.div_ceil(2);
    let ch = height.div_ceil(2);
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
            drm::{
                node::open_matching_render_node, DrmFd, ABGR16161616F, ARGB2101010, ARGB8888, NV12,
                P010, XRGB2101010, XRGB8888,
            },
            gbm::{GbmDevice, UseFlags},
            render::{
                amdgpu::{
                    descriptors::{
                        encode_amd_gfx11_modifier, AMD_FMT_MOD_DCC_BLOCK_128B,
                        AMD_FMT_MOD_DCC_BLOCK_64B,
                    },
                    open_test_navi31,
                },
                inert_texture,
            },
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
        assert_eq!(checked_rows(4, 4, 18, 4, 100), Ok((4, 4, 16)));
        assert_eq!(checked_rows(4, 4, 18, 4, 71), Err(RendererError::UploadFailed));
        assert_eq!(checked_rows(4, 4, 18, 4, 72), Ok((4, 4, 16)));
        assert_eq!(checked_rows(4, 4, 16, 4, 63), Err(RendererError::UploadFailed));
        assert_eq!(checked_rows(4, 4, 16, 4, 64), Ok((4, 4, 16)));

        assert_eq!(
            parse_m3b_color_fourcc(DrmFourcc::Abgr8888),
            Ok((LinearColorFormat::Abgr8888, false))
        );
        assert_eq!(
            parse_m3b_color_fourcc(DrmFourcc::Xbgr8888),
            Ok((LinearColorFormat::Xbgr8888, true))
        );
        assert_eq!(
            parse_m3b_color_fourcc(DrmFourcc::Rgba8888),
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

        // Pure tiled & DCC layout validation without needing live BO import:
        let (tiled_bw, _, tiled_blk) =
            tiled_block_dimensions(AmdGfx11TileMode::Sw256KbRX, 4).unwrap();
        let expected_tiled_stride = 256u32.next_multiple_of(tiled_bw) * 4;
        assert_eq!(
            validate_tiled_plane_layout(
                &DmaBufPlane {
                    offset: 0,
                    stride: expected_tiled_stride + 256,
                    fd: OwnedFd::from(File::open("/dev/null").expect("open /dev/null")),
                },
                256,
                256,
                AmdGfx11TileMode::Sw256KbRX,
                4,
                &RendererError::ImportFailed,
            ),
            Err(RendererError::UnsupportedFormat)
        );
        assert_eq!(
            validate_tiled_plane_layout(
                &DmaBufPlane {
                    offset: (tiled_blk as u32) / 2,
                    stride: expected_tiled_stride,
                    fd: OwnedFd::from(File::open("/dev/null").expect("open /dev/null")),
                },
                256,
                256,
                AmdGfx11TileMode::Sw256KbRX,
                4,
                &RendererError::ImportFailed,
            ),
            Err(RendererError::UnsupportedFormat)
        );
        for pipe_aligned in [false, true] {
            let (dcc_bw, _, dcc_blk) = dcc_block_layout(5, 5, pipe_aligned);
            let min_dcc_stride = (dcc_bw * 2).next_multiple_of(dcc_bw);
            assert_eq!(
                validate_dcc_plane_layout(
                    &DmaBufPlane {
                        offset: (dcc_blk as u32) / 2,
                        stride: min_dcc_stride,
                        fd: OwnedFd::from(File::open("/dev/null").expect("open /dev/null")),
                    },
                    dcc_bw * 2,
                    256,
                    5,
                    5,
                    pipe_aligned,
                    &RendererError::ImportFailed,
                ),
                Err(RendererError::UnsupportedFormat)
            );
            assert_eq!(
                validate_dcc_plane_layout(
                    &DmaBufPlane {
                        offset: 0,
                        stride: dcc_bw,
                        fd: OwnedFd::from(File::open("/dev/null").expect("open /dev/null")),
                    },
                    dcc_bw * 2,
                    256,
                    5,
                    5,
                    pipe_aligned,
                    &RendererError::ImportFailed,
                ),
                Err(RendererError::UnsupportedFormat)
            );
            assert_eq!(
                validate_dcc_plane_layout(
                    &DmaBufPlane {
                        offset: 0,
                        stride: min_dcc_stride + 64,
                        fd: OwnedFd::from(File::open("/dev/null").expect("open /dev/null")),
                    },
                    dcc_bw * 2,
                    256,
                    5,
                    5,
                    pipe_aligned,
                    &RendererError::ImportFailed,
                ),
                Err(RendererError::UnsupportedFormat)
            );
        }
        // Displayable non-pipe-aligned DCC uses 4096-byte block alignment.
        assert_eq!(dcc_block_layout(5, 5, false).2, 4096);
        assert_eq!(
            validate_dcc_plane_layout(
                &DmaBufPlane {
                    offset: 4096,
                    stride: 512,
                    fd: OwnedFd::from(File::open("/dev/null").expect("open /dev/null")),
                },
                256,
                256,
                5,
                5,
                false,
                &RendererError::ImportFailed,
            ),
            Ok((8192, 4096))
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

        // Invalid two-plane linear YUV dma-bufs: wrong plane count, unaligned chroma offset/stride.
        for (w, h, planes) in [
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

        // Tiled & DCC modifier / plane / format rejections.
        let info = dev1.info();
        let mod_256k = Modifier(encode_amd_gfx11_modifier(
            AmdGfx11TileMode::Sw256KbRX,
            None,
            info.pipe_xor_bits,
            info.packers,
        ));
        let mod_wrong_xor = Modifier(encode_amd_gfx11_modifier(
            AmdGfx11TileMode::Sw256KbRX,
            None,
            info.pipe_xor_bits ^ 1,
            info.packers,
        ));
        let mod_64k_d = Modifier(encode_amd_gfx11_modifier(AmdGfx11TileMode::Sw64KbD, None, 0, 0));
        let dcc_pipe_align = DecodedDccModifier {
            retile: false,
            pipe_aligned: true,
            independent_64b: false,
            independent_128b: true,
            max_compressed_block: AMD_FMT_MOD_DCC_BLOCK_128B,
        };
        let dcc_retile = DecodedDccModifier {
            retile: true,
            pipe_aligned: true,
            independent_64b: false,
            independent_128b: true,
            max_compressed_block: AMD_FMT_MOD_DCC_BLOCK_128B,
        };
        let mod_256k_dcc_pipe_align = Modifier(encode_amd_gfx11_modifier(
            AmdGfx11TileMode::Sw256KbRX,
            Some(dcc_pipe_align),
            info.pipe_xor_bits,
            info.packers,
        ));
        let mod_256k_dcc_retile = Modifier(encode_amd_gfx11_modifier(
            AmdGfx11TileMode::Sw256KbRX,
            Some(dcc_retile),
            info.pipe_xor_bits,
            info.packers,
        ));

        let wrong_xor_dmabuf =
            make_dummy_dmabuf(256, 256, ARGB8888, mod_wrong_xor, vec![(0, 1024)]);
        assert_eq!(
            import_dmabuf_texture(&dev1, &wrong_xor_dmabuf).unwrap_err(),
            RendererError::UnsupportedFormat
        );
        assert_eq!(
            import_dmabuf_output_target(&dev1, &wrong_xor_dmabuf).unwrap_err(),
            RendererError::UnsupportedFormat
        );

        let d64_argb = make_dummy_dmabuf(128, 128, ARGB8888, mod_64k_d, vec![(0, 512)]);
        assert_eq!(
            import_dmabuf_texture(&dev1, &d64_argb).unwrap_err(),
            RendererError::UnsupportedFormat
        );
        assert_eq!(
            import_dmabuf_output_target(&dev1, &d64_argb).unwrap_err(),
            RendererError::UnsupportedFormat
        );

        let dcc_nv12 =
            make_dummy_dmabuf(256, 256, NV12, mod_256k_dcc_pipe_align, vec![(0, 512), (0, 512)]);
        assert_eq!(
            import_dmabuf_texture(&dev1, &dcc_nv12).unwrap_err(),
            RendererError::UnsupportedFormat
        );

        let dcc_fp16 = make_dummy_dmabuf(
            256,
            256,
            ABGR16161616F,
            mod_256k_dcc_pipe_align,
            vec![(0, 2048), (0, 256)],
        );
        assert_eq!(
            import_dmabuf_texture(&dev1, &dcc_fp16).unwrap_err(),
            RendererError::UnsupportedFormat
        );

        let retile_out = make_dummy_dmabuf(
            256,
            256,
            XRGB8888,
            mod_256k_dcc_retile,
            vec![(0, 1024), (0, 256), (0, 1024)],
        );
        assert_eq!(
            import_dmabuf_output_target(&dev1, &retile_out).unwrap_err(),
            RendererError::UnsupportedFormat
        );

        // Wrong plane counts & truncated DCC_RETILE plane 1 BO size.
        let one_plane_pipe_align =
            make_dummy_dmabuf(256, 256, ARGB8888, mod_256k_dcc_pipe_align, vec![(0, 1024)]);
        assert_eq!(
            import_dmabuf_texture(&dev1, &one_plane_pipe_align).unwrap_err(),
            RendererError::UnsupportedFormat
        );
        let two_plane_retile =
            make_dummy_dmabuf(256, 256, XRGB8888, mod_256k_dcc_retile, vec![(0, 1024), (0, 256)]);
        assert_eq!(
            import_dmabuf_texture(&dev1, &two_plane_retile).unwrap_err(),
            RendererError::UnsupportedFormat
        );
        let two_plane_non_dcc =
            make_dummy_dmabuf(256, 256, ARGB8888, mod_256k, vec![(0, 1024), (0, 1024)]);
        assert_eq!(
            import_dmabuf_texture(&dev1, &two_plane_non_dcc).unwrap_err(),
            RendererError::UnsupportedFormat
        );
        let one_plane_tiled_nv12 = make_dummy_dmabuf(256, 256, NV12, mod_256k, vec![(0, 512)]);
        assert_eq!(
            import_dmabuf_texture(&dev1, &one_plane_tiled_nv12).unwrap_err(),
            RendererError::UnsupportedFormat
        );

        let dcc_bw_disp = dcc_block_layout(info.pipe_xor_bits, info.packers, false).0;
        let (dcc_bw_pipe, _, dcc_blk_pipe) =
            dcc_block_layout(info.pipe_xor_bits, info.packers, true);
        let truncated_retile = make_dummy_dmabuf(
            256,
            256,
            XRGB8888,
            mod_256k_dcc_retile,
            vec![(0, 1024), (0, dcc_bw_disp), (0, dcc_bw_pipe)],
        );
        assert_eq!(
            import_dmabuf_texture(&dev1, &truncated_retile).unwrap_err(),
            RendererError::ImportFailed
        );

        // Over-padded tiled stride and unaligned tiled offset rejected for both texture and output target.
        let overpadded_tiled = make_dummy_dmabuf(256, 256, ARGB8888, mod_256k, vec![(0, 2048)]);
        assert_eq!(
            import_dmabuf_texture(&dev1, &overpadded_tiled).unwrap_err(),
            RendererError::UnsupportedFormat
        );
        assert_eq!(
            import_dmabuf_output_target(&dev1, &overpadded_tiled).unwrap_err(),
            RendererError::UnsupportedFormat
        );

        let unaligned_tiled_offset =
            make_dummy_dmabuf(256, 256, ARGB8888, mod_256k, vec![(4096, 1024)]);
        assert_eq!(
            import_dmabuf_texture(&dev1, &unaligned_tiled_offset).unwrap_err(),
            RendererError::UnsupportedFormat
        );
        assert_eq!(
            import_dmabuf_output_target(&dev1, &unaligned_tiled_offset).unwrap_err(),
            RendererError::UnsupportedFormat
        );

        // Unaligned DCC offset, undersized DCC stride (< min_stride), and non-multiple DCC stride.
        let dcc_min_stride_256 = 256u32.next_multiple_of(dcc_bw_pipe);
        let unaligned_dcc_offset = make_dummy_dmabuf(
            256,
            256,
            ARGB8888,
            mod_256k_dcc_pipe_align,
            vec![(0, 1024), ((dcc_blk_pipe as u32) / 2, dcc_min_stride_256)],
        );
        assert_eq!(
            import_dmabuf_texture(&dev1, &unaligned_dcc_offset).unwrap_err(),
            RendererError::UnsupportedFormat
        );

        let wide_w = dcc_bw_pipe * 2;
        let wide_tiled_stride = wide_w.next_multiple_of(tiled_bw) * 4;
        let undersized_dcc_stride = make_dummy_dmabuf(
            wide_w as i32,
            256,
            ARGB8888,
            mod_256k_dcc_pipe_align,
            vec![(0, wide_tiled_stride), (0, dcc_bw_pipe)],
        );
        assert_eq!(
            import_dmabuf_texture(&dev1, &undersized_dcc_stride).unwrap_err(),
            RendererError::UnsupportedFormat
        );

        let non_multiple_dcc_stride = make_dummy_dmabuf(
            256,
            256,
            ARGB8888,
            mod_256k_dcc_pipe_align,
            vec![(0, 1024), (0, dcc_min_stride_256 + 64)],
        );
        assert_eq!(
            import_dmabuf_texture(&dev1, &non_multiple_dcc_stride).unwrap_err(),
            RendererError::UnsupportedFormat
        );

        // Invalid SHM / RGBA uploads.
        for bad_fourcc in [DrmFourcc::Rgba8888, DrmFourcc::Nv12, DrmFourcc::P010] {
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

    #[test]
    fn resources_checked_rows_accepts_non_bpp_aligned_stride() {
        assert_eq!(checked_rows(4, 4, 18, 4, 100), Ok((4, 4, 16)));
        assert_eq!(checked_rows(4, 4, 18, 4, 71), Err(RendererError::UploadFailed));
        assert_eq!(checked_rows(4, 4, 18, 4, 72), Ok((4, 4, 16)));

        let Some(dev) = open_test_navi31() else {
            return;
        };
        let w = 5usize;
        let h = 3usize;
        let stride = w * 4 + 2;
        let mut bytes = vec![0u8; stride * h];
        for y in 0..h {
            for x in 0..(w * 4) {
                bytes[y * stride + x] = ((y * 31 + x + 1) & 0xFF) as u8;
            }
        }
        let tex = import_shm_texture(
            &dev,
            ShmImage {
                bytes: &bytes,
                width: w as i32,
                height: h as i32,
                stride,
                fourcc: DrmFourcc::Argb8888,
            },
        )
        .expect("import_shm_texture with non-bpp-aligned stride");
        assert_eq!(tex.surface.width, w as u32);
        assert_eq!(tex.surface.height, h as u32);
        let bo_bytes = tex.bo.as_slice().expect("SHM upload BO is CPU mapped");
        let gpu_stride = tex.surface.stride_bytes as usize;
        for y in 0..h {
            assert_eq!(
                &bo_bytes[y * gpu_stride..y * gpu_stride + w * 4],
                &bytes[y * stride..y * stride + w * 4]
            );
        }
    }

    #[test]
    fn odd_dimension_yuv_dmabuf_imports_cleanly() {
        let Some(dev) = open_test_navi31() else {
            return;
        };

        let w = 63u32;
        let h = 65u32;
        let cw = w.div_ceil(2);
        let ch = h.div_ceil(2);
        assert_eq!((cw, ch), (32, 33));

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

        for (fourcc, expected_yuv_mode, luma_fmt, chroma_fmt, luma_rows, chroma_rows) in [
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
        ] {
            let dmabuf = make_test_linear_yuv_dmabuf(
                dev.raw_fd(),
                fourcc,
                w,
                h,
                luma_rows,
                chroma_rows,
                false,
            )
            .unwrap_or_else(|e| panic!("make_test_linear_yuv_dmabuf({fourcc:?}) failed: {e}"));

            let tex = import_dmabuf_texture(&dev, &dmabuf)
                .unwrap_or_else(|e| panic!("import_dmabuf_texture({fourcc:?}) failed: {e}"));

            assert_eq!(tex.yuv_mode(), expected_yuv_mode);
            assert_eq!(tex.surface.width, 63);
            assert_eq!(tex.surface.height, 65);
            assert_eq!(tex.yuv_size(), [63.0, 65.0]);
            assert_eq!(tex.img_rsrc, build_sq_img_rsrc_linear(tex.surface, luma_fmt).unwrap());

            let chroma_bo = tex.chroma_bo.as_ref().expect("YUV texture has chroma_bo");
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
        }
    }

    #[test]
    fn live_import_tiled_and_dcc_dmabufs_on_navi31() {
        let Some(dev) = open_test_navi31() else {
            return;
        };
        let info = dev.info();
        let gbm_fd = open_matching_render_node(dev.raw_fd()).expect("open render node for GBM");
        let gbm = GbmDevice::new(&DrmFd::from_owned(gbm_fd)).expect("create GbmDevice");

        let dcc_retile_128b = DecodedDccModifier {
            retile: true,
            pipe_aligned: true,
            independent_64b: false,
            independent_128b: true,
            max_compressed_block: AMD_FMT_MOD_DCC_BLOCK_128B,
        };
        let dcc_retile_64b = DecodedDccModifier {
            retile: true,
            pipe_aligned: true,
            independent_64b: true,
            independent_128b: true,
            max_compressed_block: AMD_FMT_MOD_DCC_BLOCK_64B,
        };
        let dcc_pipe_align_128b = DecodedDccModifier {
            retile: false,
            pipe_aligned: true,
            independent_64b: false,
            independent_128b: true,
            max_compressed_block: AMD_FMT_MOD_DCC_BLOCK_128B,
        };

        struct GbmCase {
            name: &'static str,
            format: &'static crate::drm::Format,
            expected_fmt: LinearColorFormat,
            expected_opaque: bool,
            width: u32,
            height: u32,
            flags: UseFlags,
            tile: AmdGfx11TileMode,
            dcc: Option<DecodedDccModifier>,
            is_output_supported: bool,
        }

        let scanout = UseFlags::RENDERING | UseFlags::SCANOUT;
        let render_only = UseFlags::RENDERING;

        let cases = [
            GbmCase {
                name: "Xrgb8888 256K_R_X 300x200",
                format: XRGB8888,
                expected_fmt: LinearColorFormat::Xrgb8888,
                expected_opaque: true,
                width: 300,
                height: 200,
                flags: scanout,
                tile: AmdGfx11TileMode::Sw256KbRX,
                dcc: None,
                is_output_supported: true,
            },
            GbmCase {
                name: "Xrgb8888 256K_R_X 1366x768",
                format: XRGB8888,
                expected_fmt: LinearColorFormat::Xrgb8888,
                expected_opaque: true,
                width: 1366,
                height: 768,
                flags: scanout,
                tile: AmdGfx11TileMode::Sw256KbRX,
                dcc: None,
                is_output_supported: true,
            },
            GbmCase {
                name: "Argb8888 64K_R_X 300x200",
                format: ARGB8888,
                expected_fmt: LinearColorFormat::Argb8888,
                expected_opaque: false,
                width: 300,
                height: 200,
                flags: scanout,
                tile: AmdGfx11TileMode::Sw64KbRX,
                dcc: None,
                is_output_supported: true,
            },
            GbmCase {
                name: "Xrgb8888 256K_R_X + DCC_RETILE 128B 300x200",
                format: XRGB8888,
                expected_fmt: LinearColorFormat::Xrgb8888,
                expected_opaque: true,
                width: 300,
                height: 200,
                flags: scanout,
                tile: AmdGfx11TileMode::Sw256KbRX,
                dcc: Some(dcc_retile_128b),
                is_output_supported: false,
            },
            GbmCase {
                name: "Xrgb8888 256K_R_X + DCC_RETILE 64B 300x200",
                format: XRGB8888,
                expected_fmt: LinearColorFormat::Xrgb8888,
                expected_opaque: true,
                width: 300,
                height: 200,
                flags: scanout,
                tile: AmdGfx11TileMode::Sw256KbRX,
                dcc: Some(dcc_retile_64b),
                is_output_supported: false,
            },
            GbmCase {
                name: "Xrgb2101010 64K_R_X + DCC_RETILE 128B 256x256",
                format: XRGB2101010,
                expected_fmt: LinearColorFormat::Xrgb2101010,
                expected_opaque: true,
                width: 256,
                height: 256,
                flags: scanout,
                tile: AmdGfx11TileMode::Sw64KbRX,
                dcc: Some(dcc_retile_128b),
                is_output_supported: false,
            },
            GbmCase {
                name: "Argb8888 256K_R_X + DCC_PIPE_ALIGN 128B 256x256",
                format: ARGB8888,
                expected_fmt: LinearColorFormat::Argb8888,
                expected_opaque: false,
                width: 256,
                height: 256,
                flags: render_only,
                tile: AmdGfx11TileMode::Sw256KbRX,
                dcc: Some(dcc_pipe_align_128b),
                is_output_supported: false,
            },
            GbmCase {
                name: "Abgr16161616f 64K_D 128x128",
                format: ABGR16161616F,
                expected_fmt: LinearColorFormat::Abgr16161616F,
                expected_opaque: false,
                width: 128,
                height: 128,
                flags: render_only,
                tile: AmdGfx11TileMode::Sw64KbD,
                dcc: None,
                is_output_supported: false,
            },
            GbmCase {
                name: "Abgr16161616f 256K_R_X 128x128",
                format: ABGR16161616F,
                expected_fmt: LinearColorFormat::Abgr16161616F,
                expected_opaque: false,
                width: 128,
                height: 128,
                flags: render_only,
                tile: AmdGfx11TileMode::Sw256KbRX,
                dcc: None,
                is_output_supported: false,
            },
        ];

        for case in cases {
            let modifier = Modifier(encode_amd_gfx11_modifier(
                case.tile,
                case.dcc,
                info.pipe_xor_bits,
                info.packers,
            ));
            let gbm_bo = gbm
                .try_create_bo_with_modifiers(
                    case.width,
                    case.height,
                    case.format.drm,
                    case.flags,
                    &[modifier],
                )
                .unwrap_or_else(|| {
                    panic!(
                        "GBM allocation failed for {} (mod={:#018x})",
                        case.name,
                        modifier.as_u64()
                    )
                });
            let dmabuf = gbm_bo
                .dmabuf()
                .unwrap_or_else(|| panic!("export dmabuf failed for {}", case.name));
            assert_eq!(dmabuf.modifier, modifier, "unexpected modifier for {}", case.name);

            let tex = import_dmabuf_texture(&dev, &dmabuf)
                .unwrap_or_else(|e| panic!("import_dmabuf_texture({}) failed: {e}", case.name));
            assert_eq!(tex.device_id, dev.device_id());
            assert!(tex.bo.is_foreign());
            assert_eq!(tex.format, case.expected_fmt);
            assert_eq!(tex.is_opaque_format, case.expected_opaque);
            assert_eq!(tex.surface.va % case.tile.block_bytes(), 0, "{}", case.name);
            assert_eq!(
                (tex.img_rsrc[3] >> 20) & 0x1F,
                u32::from(case.tile.sw_mode()),
                "{}",
                case.name
            );
            assert_eq!(tex.img_rsrc[4], 0, "tiled w4 must be 0 for {}", case.name);

            if let Some(dcc) = case.dcc {
                let meta_bo = tex
                    .meta_bo
                    .as_ref()
                    .unwrap_or_else(|| panic!("{} expected meta_bo", case.name));
                assert!(meta_bo.is_foreign());
                let bound_idx = if dcc.retile { 2 } else { 1 };
                let dcc_va =
                    meta_bo.va().expect("meta_bo VA") + u64::from(dmabuf.planes[bound_idx].offset);
                let expected_w6 = ((((dcc_va >> 8) & 0xFF) as u32) << 24)
                    | (2 << 20)
                    | (u32::from(dcc.pipe_aligned) << 19)
                    | ((u32::from(dcc.max_compressed_block) & 0x3) << 17)
                    | (1 << 16);
                let expected_w7 = (dcc_va >> 16) as u32;
                assert_eq!(tex.img_rsrc[6], expected_w6, "w6 mismatch for {}", case.name);
                assert_eq!(tex.img_rsrc[7], expected_w7, "w7 mismatch for {}", case.name);
            } else {
                assert!(tex.meta_bo.is_none(), "{} should have meta_bo: None", case.name);
                assert_eq!(tex.img_rsrc[6], 0, "{}", case.name);
                assert_eq!(tex.img_rsrc[7], 0, "{}", case.name);
            }

            if case.is_output_supported {
                let out_target = import_dmabuf_output_target(&dev, &dmabuf).unwrap_or_else(|e| {
                    panic!("import_dmabuf_output_target({}) failed: {e}", case.name)
                });
                assert!(out_target.bo.is_foreign());
                assert_eq!(out_target.format, case.expected_fmt);
                assert_eq!(out_target.surface.va % case.tile.block_bytes(), 0, "{}", case.name);
                assert_eq!(
                    (out_target.cb_regs.attrib3 >> 14) & 0x1F,
                    u32::from(case.tile.sw_mode()),
                    "{}",
                    case.name
                );
                assert_eq!(
                    (out_target.sample_img_rsrc[3] >> 20) & 0x1F,
                    u32::from(case.tile.sw_mode()),
                    "{}",
                    case.name
                );
                assert_eq!(out_target.sample_img_rsrc[4], 0, "{}", case.name);
                let view =
                    resolve_target(&out_target, dev.device_id(), RendererError::RenderFailed)
                        .expect("resolve tiled output target");
                assert_eq!(view.sample_img_rsrc, out_target.sample_img_rsrc);
            } else {
                assert_eq!(
                    import_dmabuf_output_target(&dev, &dmabuf).unwrap_err(),
                    RendererError::UnsupportedFormat,
                    "output target must reject {}",
                    case.name
                );
            }
        }

        // Tiled Nv12 import check (64K_R_X).
        let nv12_tile = AmdGfx11TileMode::Sw64KbRX;
        let nv12_mod =
            Modifier(encode_amd_gfx11_modifier(nv12_tile, None, info.pipe_xor_bits, info.packers));
        let (luma_bw, luma_bh, luma_blk) = tiled_block_dimensions(nv12_tile, 1).unwrap();
        let (chroma_bw, chroma_bh, chroma_blk) = tiled_block_dimensions(nv12_tile, 2).unwrap();
        let w = 256u32;
        let h = 256u32;
        let luma_stride = w.next_multiple_of(luma_bw);
        let chroma_stride = (w / 2).next_multiple_of(chroma_bw) * 2;
        let luma_bytes = (u64::from(luma_stride) / u64::from(luma_bw))
            * u64::from(h.div_ceil(luma_bh))
            * luma_blk;
        let chroma_bytes = (u64::from(chroma_stride) / (u64::from(chroma_bw) * 2))
            * u64::from((h / 2).div_ceil(chroma_bh))
            * chroma_blk;
        let fd0 = alloc_exportable_gtt_bo(dev.raw_fd(), luma_bytes, |_| {}).expect("nv12 luma bo");
        let fd1 =
            alloc_exportable_gtt_bo(dev.raw_fd(), chroma_bytes, |_| {}).expect("nv12 chroma bo");
        let tiled_nv12 = DmaBuf {
            id: DmaBufId::next(),
            width: w as i32,
            height: h as i32,
            format: NV12,
            modifier: nv12_mod,
            planes: vec![
                DmaBufPlane { offset: 0, stride: luma_stride, fd: fd0 },
                DmaBufPlane { offset: 0, stride: chroma_stride, fd: fd1 },
            ]
            .into_boxed_slice(),
            sampling_device: None,
        };
        let nv12_tex = import_dmabuf_texture(&dev, &tiled_nv12).expect("import tiled Nv12");
        assert_eq!(nv12_tex.yuv_mode(), YUV_BT709_LIMITED_8);
        assert!(nv12_tex.meta_bo.is_none());
        assert_eq!(nv12_tex.surface.va % nv12_tile.block_bytes(), 0);
        assert_eq!((nv12_tex.img_rsrc[3] >> 20) & 0x1F, u32::from(nv12_tile.sw_mode()));
        assert_eq!(nv12_tex.img_rsrc[4], 0);
        let chroma_rsrc = nv12_tex.chroma_img_rsrc.expect("chroma_img_rsrc");
        assert_eq!((chroma_rsrc[3] >> 20) & 0x1F, u32::from(nv12_tile.sw_mode()));
        assert_eq!(chroma_rsrc[4], 0);
    }

    #[test]
    fn dcc_retile_rejects_non_dmabuf_plane1() {
        let Some(dev) = open_test_navi31() else {
            return;
        };
        let info = dev.info();
        let tile = AmdGfx11TileMode::Sw256KbRX;
        let dcc_retile = DecodedDccModifier {
            retile: true,
            pipe_aligned: true,
            independent_64b: false,
            independent_128b: true,
            max_compressed_block: AMD_FMT_MOD_DCC_BLOCK_128B,
        };
        let modifier = Modifier(encode_amd_gfx11_modifier(
            tile,
            Some(dcc_retile),
            info.pipe_xor_bits,
            info.packers,
        ));

        let w = 256u32;
        let h = 256u32;
        let (bw0, bh0, blk0) = tiled_block_dimensions(tile, 4).unwrap();
        let stride0 = w.next_multiple_of(bw0) * 4;
        let size0 = u64::from(stride0 / (bw0 * 4)) * u64::from(h.div_ceil(bh0)) * blk0;

        let (bw1, bh1, blk1) = dcc_block_layout(info.pipe_xor_bits, info.packers, false);
        let stride1 = w.next_multiple_of(bw1);
        let size1 = u64::from(stride1 / bw1) * u64::from(h.div_ceil(bh1)) * blk1;

        let (bw2, bh2, blk2) = dcc_block_layout(info.pipe_xor_bits, info.packers, true);
        let stride2 = w.next_multiple_of(bw2);
        let size2 = u64::from(stride2 / bw2) * u64::from(h.div_ceil(bh2)) * blk2;

        let fd0 = alloc_exportable_gtt_bo(dev.raw_fd(), size0, |_| {}).expect("plane 0 bo");
        let fd2 = alloc_exportable_gtt_bo(dev.raw_fd(), size2, |_| {}).expect("plane 2 bo");

        let memfd_raw = unsafe {
            libc::memfd_create(b"dcc-retile-plane1\0".as_ptr().cast(), libc::MFD_CLOEXEC)
        };
        assert!(memfd_raw >= 0, "memfd_create failed");
        let memfd = unsafe { OwnedFd::from_raw_fd(memfd_raw) };
        let memfd_size = size1.next_multiple_of(4096);
        assert_eq!(unsafe { libc::ftruncate(memfd.as_raw_fd(), memfd_size as libc::off_t) }, 0);

        let dmabuf = DmaBuf {
            id: DmaBufId::next(),
            width: w as i32,
            height: h as i32,
            format: XRGB8888,
            modifier,
            planes: vec![
                DmaBufPlane { offset: 0, stride: stride0, fd: fd0 },
                DmaBufPlane { offset: 0, stride: stride1, fd: memfd },
                DmaBufPlane { offset: 0, stride: stride2, fd: fd2 },
            ]
            .into_boxed_slice(),
            sampling_device: None,
        };

        assert_eq!(import_dmabuf_texture(&dev, &dmabuf).unwrap_err(), RendererError::ImportFailed);
    }

    #[test]
    fn live_import_displayable_non_pipe_aligned_dcc_on_navi31() {
        let Some(dev) = open_test_navi31() else {
            return;
        };
        let info = dev.info();
        let tile = AmdGfx11TileMode::Sw256KbRX;
        let dcc_disp = DecodedDccModifier {
            retile: false,
            pipe_aligned: false,
            independent_64b: false,
            independent_128b: true,
            max_compressed_block: AMD_FMT_MOD_DCC_BLOCK_128B,
        };
        let modifier = Modifier(encode_amd_gfx11_modifier(
            tile,
            Some(dcc_disp),
            info.pipe_xor_bits,
            info.packers,
        ));

        let w = 256u32;
        let h = 256u32;
        let (bw0, bh0, blk0) = tiled_block_dimensions(tile, 4).unwrap();
        let stride0 = w.next_multiple_of(bw0) * 4;
        let size0 = u64::from(stride0 / (bw0 * 4)) * u64::from(h.div_ceil(bh0)) * blk0;

        let (dcc_bw, dcc_bh, dcc_blk) = dcc_block_layout(info.pipe_xor_bits, info.packers, false);
        assert_eq!(dcc_blk, 4096);
        let dcc_stride = w.next_multiple_of(dcc_bw);
        let dcc_bytes = u64::from(dcc_stride / dcc_bw) * u64::from(h.div_ceil(dcc_bh)) * dcc_blk;

        let fd0 = alloc_exportable_gtt_bo(dev.raw_fd(), size0, |_| {}).expect("plane 0 bo");
        let fd1 =
            alloc_exportable_gtt_bo(dev.raw_fd(), 4096 + dcc_bytes, |_| {}).expect("plane 1 bo");

        let bad_offset_dmabuf = DmaBuf {
            id: DmaBufId::next(),
            width: w as i32,
            height: h as i32,
            format: ARGB8888,
            modifier,
            planes: vec![
                DmaBufPlane {
                    offset: 0,
                    stride: stride0,
                    fd: fd0.try_clone().expect("dup fd0"),
                },
                DmaBufPlane {
                    offset: 2048,
                    stride: dcc_stride,
                    fd: fd1.try_clone().expect("dup fd1"),
                },
            ]
            .into_boxed_slice(),
            sampling_device: None,
        };
        assert_eq!(
            import_dmabuf_texture(&dev, &bad_offset_dmabuf).unwrap_err(),
            RendererError::UnsupportedFormat
        );

        let dmabuf = DmaBuf {
            id: DmaBufId::next(),
            width: w as i32,
            height: h as i32,
            format: ARGB8888,
            modifier,
            planes: vec![
                DmaBufPlane { offset: 0, stride: stride0, fd: fd0 },
                DmaBufPlane { offset: 4096, stride: dcc_stride, fd: fd1 },
            ]
            .into_boxed_slice(),
            sampling_device: None,
        };
        let tex = import_dmabuf_texture(&dev, &dmabuf)
            .expect("import 2-plane non-pipe-aligned displayable DCC");
        let meta_bo = tex.meta_bo.as_ref().expect("displayable DCC has meta_bo");
        let dcc_va = meta_bo.va().expect("meta_bo VA") + 4096;
        assert_eq!(dcc_va % 4096, 0);
        assert_eq!((tex.img_rsrc[6] >> 19) & 1, 0, "pipe_aligned bit 19 must be 0");
        let expected_w6 = ((((dcc_va >> 8) & 0xFF) as u32) << 24)
            | (2 << 20)
            | ((u32::from(dcc_disp.max_compressed_block) & 0x3) << 17)
            | (1 << 16);
        let expected_w7 = (dcc_va >> 16) as u32;
        assert_eq!(tex.img_rsrc[6], expected_w6);
        assert_eq!(tex.img_rsrc[7], expected_w7);
        assert_eq!(
            import_dmabuf_output_target(&dev, &dmabuf).unwrap_err(),
            RendererError::UnsupportedFormat
        );
    }

    #[test]
    fn copy_shm_subrects_into_linear_slice_updates_only_damaged_subrects_with_aligned_dst_stride() {
        let width = 6;
        let height = 4;
        let bpp = 4;
        let src_stride = 32;
        let dst_stride = 256;

        let mut src = vec![0xAAu8; src_stride * height as usize];
        for y in 0..height as usize {
            for x in 0..width as usize {
                let off = y * src_stride + x * bpp;
                src[off..off + 4].copy_from_slice(&[x as u8 + 1, y as u8 + 1, 0xCC, 0xFF]);
            }
        }
        let mut dst = vec![0x55u8; dst_stride * height as usize];

        let rects = [
            // Partially negative origin -> clamps to (0, 1, 2, 2)
            RectI::new(-1, 1, 3, 2).unwrap(),
            // Partially past right/bottom -> clamps to (4, 2, 2, 2)
            RectI::new(4, 2, 4, 3).unwrap(),
            // Completely out-of-bounds -> skipped
            RectI::new(10, 10, 2, 2).unwrap(),
        ];

        copy_shm_subrects_into_linear_slice(
            &src, src_stride, width, height, bpp, &mut dst, dst_stride, &rects,
        )
        .expect("partial copy");

        for y in 0..height as usize {
            for x in 0..width as usize {
                let dst_off = y * dst_stride + x * bpp;
                let in_rect1 = x < 2 && (1..3).contains(&y);
                let in_rect2 = (4..6).contains(&x) && (2..4).contains(&y);
                if in_rect1 || in_rect2 {
                    assert_eq!(
                        &dst[dst_off..dst_off + 4],
                        &[x as u8 + 1, y as u8 + 1, 0xCC, 0xFF],
                        "damaged pixel ({x}, {y}) must be updated"
                    );
                } else {
                    assert_eq!(
                        &dst[dst_off..dst_off + 4],
                        &[0x55, 0x55, 0x55, 0x55],
                        "undamaged pixel ({x}, {y}) must stay untouched"
                    );
                }
            }
            // Linear 256-byte stride padding must stay untouched
            let pad_start = y * dst_stride + (width as usize) * bpp;
            assert!(
                dst[pad_start..(y + 1) * dst_stride]
                    .iter()
                    .all(|&b| b == 0x55),
                "row {y} stride padding must stay untouched"
            );
        }

        // Validation error paths
        assert_eq!(
            copy_shm_subrects_into_linear_slice(
                &src, 20, width, height, bpp, &mut dst, dst_stride, &rects,
            ),
            Err(RendererError::UploadFailed)
        );
        assert_eq!(
            copy_shm_subrects_into_linear_slice(
                &src, src_stride, width, height, bpp, &mut dst, 20, &rects,
            ),
            Err(RendererError::UploadFailed)
        );
        assert_eq!(
            copy_shm_subrects_into_linear_slice(
                &src, src_stride, 0, height, bpp, &mut dst, dst_stride, &rects,
            ),
            Err(RendererError::UploadFailed)
        );
    }
}
