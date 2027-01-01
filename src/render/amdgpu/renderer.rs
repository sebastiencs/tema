//! GFX1100 `AmdGpuRenderer` implementing [`crate::render::Renderer`] for linear and tiled/DCC buffers.

use std::{
    collections::HashSet,
    fmt,
    os::fd::{AsFd, AsRawFd, OwnedFd, RawFd},
    rc::Rc,
    time::Duration,
};

use crate::{
    color::{ColorRepresentation, ColorTransform, TransferFunction, YuvConversion},
    dmabuf::{DmaBuf, DmaBufId, DMA_BUF_SYNC_READ, DMA_BUF_SYNC_WRITE},
    kms::DrmFourcc,
    region::{DamageRegion, RectI},
    render::{
        blend::{create_regions, encode_from_linear, intersect_damage, retarget_elements},
        color_pipeline::{
            color_uniforms, shader_tf, TexturePipelineKey, ALPHA_PREMUL_ELECTRICAL,
            YUV_BT709_LIMITED_10,
        },
        effective_alpha, AsyncShmError, AsyncShmEvent, AsyncShmStep, AsyncShmTransferId,
        AsyncShmUploadRequest, BoundedLruCache, FormatSupport, FrameElement, GraphicsApi,
        OffscreenTarget, OutputFrameRecipe, RenderCompletion, RenderFrame, RenderSyncMode,
        RenderTarget, Renderer, RendererCapabilities, RendererError, ShmImage, ShmTextureKey,
        ShmUploadDamage, Texture, TextureMask, MAX_DMABUF_CACHE_ENTRIES, MAX_SHM_CACHE_ENTRIES,
    },
    sync::{wait_sync_file_cpu, AcquireSync},
    transform::{output_projection, Mat3, OutputPresentationTransform},
};

use super::{
    async_shm::AmdAsyncShmState,
    descriptors::{
        build_cb_color0_linear, build_sq_img_rsrc_linear, build_sq_img_samp_2d,
        gfx11_render_modifiers, gfx11_sample_modifiers, CbColorTargetRegs, LinearColorFormat,
        LinearSurfaceDesc, LinearTexFormat, SamplerFilter, GFX11_LINEAR_ALIGN_BYTES, GFX11_MAX_DIM,
    },
    device::AmdGpuDevice,
    effects::{
        emit_blur_op, emit_gs_user_data_ubo, emit_ps_img_ubo_user_data, emit_ps_tex_user_data,
        make_quad_uniforms, masked_texture_ps_uniforms, prepare_effect, upload_quad_ubo_with_va,
        upload_ubo_bytes_with_va, BlurScratchPool, BlurScratchPyramid, BoundedKeyedPool,
        PreparedColorTexturedDraw, PreparedEffectDraw, PreparedTexturedDraw, RenderOp, UboArena,
        MAX_FREE_UBO_SLABS,
    },
    ioctl::monotonic_deadline_nsec,
    memory::{BoDomain, GpuBo},
    pipeline::{
        emit_3d_preamble, emit_bind_color_target, emit_bind_shaders, emit_blend_mode,
        emit_draw_quad, emit_gs_user_data, emit_ps_user_data, emit_scissor, GpuShader, ScissorRect,
    },
    pm4::Pm4Builder,
    regs::BlendMode,
    resources::{
        alloc_linear_shm_texture, attach_implicit_fence, create_offscreen_target, downcast_texture,
        export_implicit_read_waits, import_dmabuf_output_target, import_dmabuf_texture,
        import_shm_texture, resolve_target, update_shm_texture_subrects, upload_rgba_texture,
        AmdGpuTexture, TargetView,
    },
    shaders_basic::{Basic3dContext, QuadVertexUniforms},
    shaders_color::{ColorShaderCache, ColorShaderKey, ColorTexturePsUniforms},
    shaders_effects::{
        DownsamplePsUniforms, DownsampleShaderCache, DownsampleShaderKey, EffectShaders,
    },
    submit::{PendingFrame, SubmitRequest},
    sync::{SyncObj, SyncPollStatus, SyncWaitError},
    va::VaZone,
};

const DROP_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const SYNC_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const ACQUIRE_CPU_WAIT_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_IB_POOL_ENTRIES: usize = 8;
const MIN_IB_POOL_BYTES: u64 = 64 * 1024;
const MAX_BLEND_TARGET_POOL: usize = 8;

struct BlendTarget {
    bo: Rc<GpuBo>,
    surface: LinearSurfaceDesc,
    cb_regs: CbColorTargetRegs,
    img_rsrc: [u32; 8],
}

struct BlendTargetPool(BoundedKeyedPool<(u32, u32), BlendTarget>);

impl Default for BlendTargetPool {
    fn default() -> Self {
        Self(BoundedKeyedPool::new(MAX_BLEND_TARGET_POOL))
    }
}

impl BlendTargetPool {
    fn take(&mut self, width: u32, height: u32) -> Option<BlendTarget> {
        self.0.take(&(width, height))
    }

    fn put(&mut self, target: BlendTarget) {
        let key = (target.surface.width, target.surface.height);
        self.0.put(key, target);
    }

    fn clear(&mut self) {
        self.0.clear();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.0.len()
    }
}

struct RetainedSubmitResources {
    ib_bo: Option<GpuBo>,
    ubo_slabs: Vec<GpuBo>,
    blur_scratches: Vec<BlurScratchPyramid>,
    blend_targets: Vec<BlendTarget>,
    _sampled_bos: Vec<Rc<GpuBo>>,
    _target_bo: Rc<GpuBo>,
    _wait_objs: Vec<SyncObj>,
}

struct FrameResources {
    ubo_arena: UboArena,
    blur_scratches: Vec<BlurScratchPyramid>,
    sampled_bos: Vec<Rc<GpuBo>>,
    foreign_read_bos: Vec<u32>,
    sampled_dmabuf_fds: Vec<Rc<Vec<OwnedFd>>>,
    seen_raw_fds: HashSet<RawFd>,
    sampled_shm_syncs: Vec<Rc<std::cell::RefCell<Option<Rc<OwnedFd>>>>>,
}

fn should_record_implicit_dmabuf_fds(explicit_sync: bool) -> bool {
    !explicit_sync
}

impl FrameResources {
    fn with_capacity(element_count: usize) -> Self {
        Self {
            ubo_arena: UboArena::new(),
            blur_scratches: Vec::new(),
            sampled_bos: Vec::with_capacity(element_count),
            foreign_read_bos: Vec::new(),
            sampled_dmabuf_fds: Vec::new(),
            seen_raw_fds: HashSet::new(),
            sampled_shm_syncs: Vec::new(),
        }
    }

    fn record_texture(&mut self, tex: &AmdGpuTexture, explicit_sync: bool) {
        self.sampled_bos.push(Rc::clone(&tex.bo));
        if tex.bo.is_foreign() {
            self.foreign_read_bos.push(tex.bo.handle());
        } else {
            self.sampled_shm_syncs.push(Rc::clone(&tex.last_gfx_use));
        }
        if let Some(ref chroma_bo) = tex.chroma_bo {
            self.sampled_bos.push(Rc::clone(chroma_bo));
            if chroma_bo.is_foreign() {
                self.foreign_read_bos.push(chroma_bo.handle());
            }
        }
        if let Some(ref meta_bo) = tex.meta_bo {
            self.sampled_bos.push(Rc::clone(meta_bo));
            if meta_bo.is_foreign() {
                self.foreign_read_bos.push(meta_bo.handle());
            }
        }
        if should_record_implicit_dmabuf_fds(explicit_sync) {
            let mut has_new_fd = false;
            for fd in tex.dmabuf_fds.iter() {
                if self.seen_raw_fds.insert(fd.as_raw_fd()) {
                    has_new_fd = true;
                }
            }
            if has_new_fd {
                self.sampled_dmabuf_fds.push(Rc::clone(&tex.dmabuf_fds));
            }
        }
    }
}

fn collect_sampled_fd_refs(sampled_dmabuf_fds: &[Rc<Vec<OwnedFd>>]) -> Vec<&OwnedFd> {
    let mut seen = HashSet::new();
    let mut refs = Vec::new();
    for fds in sampled_dmabuf_fds {
        for fd in fds.iter() {
            if seen.insert(fd.as_raw_fd()) {
                refs.push(fd);
            }
        }
    }
    refs
}

struct CachedAmdShm {
    texture: Rc<AmdGpuTexture>,
    revision: u64,
    width: i32,
    height: i32,
    fourcc: DrmFourcc,
}

pub struct AmdGpuRenderer {
    // Field order matters for Drop! `pending_frames` and pools drop BEFORE `ctx`, `effect_shaders`,
    // `color_shaders`, and `downsample_shaders` (and we also drain/clear in Drop::drop).
    pending_frames: Vec<PendingFrame>,
    pending_acquires: Vec<SyncObj>,
    dmabuf_textures: BoundedLruCache<DmaBufId, Rc<dyn Texture>>,
    shm_textures: BoundedLruCache<ShmTextureKey, CachedAmdShm>,
    async_shm: AmdAsyncShmState,
    capabilities: RendererCapabilities,
    implicit_sync_supported: bool,
    device_lost: bool,
    ubo_pool: Vec<GpuBo>,
    ib_pool: Vec<GpuBo>,
    blur_scratch_pool: BlurScratchPool,
    blend_target_pool: BlendTargetPool,
    ctx: Basic3dContext,
    effect_shaders: EffectShaders,
    color_shaders: ColorShaderCache,
    downsample_shaders: DownsampleShaderCache,
}

impl Drop for AmdGpuRenderer {
    fn drop(&mut self) {
        let mut lost = self.device_lost;
        for frame in self.pending_frames.drain(..) {
            if lost {
                frame.abandon();
                continue;
            }
            if let Err(err) = frame.wait_cpu_typed(DROP_WAIT_TIMEOUT) {
                log::warn!("amdgpu renderer drop wait failed: {err}");
                if matches!(err, SyncWaitError::DeviceLost(_) | SyncWaitError::Timeout(_)) {
                    lost = true;
                }
                frame.abandon();
            }
        }
        self.dmabuf_textures.clear();
        self.shm_textures.clear();
        self.async_shm.cancel_all();
        self.ubo_pool.clear();
        self.ib_pool.clear();
        self.blur_scratch_pool.clear();
        self.blend_target_pool.clear();
        self.ctx.submitter.clear_syncobj_pool();
        if lost {
            self.ctx.submitter.mark_lost();
        }
    }
}

impl fmt::Debug for AmdGpuRenderer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AmdGpuRenderer")
            .field("api", &GraphicsApi::AmdGpu)
            .field("capabilities", &self.capabilities)
            .finish()
    }
}

impl AmdGpuRenderer {
    pub fn from_drm(drm: &impl AsFd) -> Result<Self, String> {
        let device = AmdGpuDevice::open_from_drm(drm.as_fd().as_raw_fd())?;
        let ctx = Basic3dContext::new(device)?;
        let effect_shaders = EffectShaders::compile_and_upload(&ctx.device)?;
        let color_shaders = ColorShaderCache::new(Rc::clone(&ctx.device));
        let downsample_shaders = DownsampleShaderCache::new(Rc::clone(&ctx.device));
        let info = ctx.device.info();
        let sample_format_list = |fourccs: &[DrmFourcc]| -> Vec<FormatSupport> {
            fourccs
                .iter()
                .map(|&fourcc| FormatSupport {
                    fourcc,
                    modifiers: gfx11_sample_modifiers(fourcc, info.pipe_xor_bits, info.packers),
                })
                .collect()
        };
        let render_format_list = |fourccs: &[DrmFourcc]| -> Vec<FormatSupport> {
            fourccs
                .iter()
                .map(|&fourcc| FormatSupport {
                    fourcc,
                    modifiers: gfx11_render_modifiers(fourcc, info.pipe_xor_bits, info.packers),
                })
                .collect()
        };
        let capabilities = RendererCapabilities {
            sample_formats: sample_format_list(&[
                DrmFourcc::Argb8888,
                DrmFourcc::Xrgb8888,
                DrmFourcc::Abgr8888,
                DrmFourcc::Xbgr8888,
                DrmFourcc::Argb2101010,
                DrmFourcc::Xrgb2101010,
                DrmFourcc::Abgr2101010,
                DrmFourcc::Xbgr2101010,
                DrmFourcc::Abgr16161616f,
                DrmFourcc::Xbgr16161616f,
                DrmFourcc::Nv12,
                DrmFourcc::P010,
            ]),
            render_formats: render_format_list(&[
                DrmFourcc::Argb8888,
                DrmFourcc::Xrgb8888,
                DrmFourcc::Xrgb2101010,
                DrmFourcc::Xbgr2101010,
            ]),
            explicit_sync: true,
            max_render_target_size: GFX11_MAX_DIM,
            supports_gpu_supersample: true,
        };

        Ok(Self {
            pending_frames: Vec::new(),
            pending_acquires: Vec::new(),
            dmabuf_textures: BoundedLruCache::new(MAX_DMABUF_CACHE_ENTRIES),
            shm_textures: BoundedLruCache::new(MAX_SHM_CACHE_ENTRIES),
            async_shm: AmdAsyncShmState::new(MAX_SHM_CACHE_ENTRIES),
            capabilities,
            implicit_sync_supported: true,
            device_lost: false,
            ubo_pool: Vec::new(),
            ib_pool: Vec::new(),
            blur_scratch_pool: BlurScratchPool::default(),
            blend_target_pool: BlendTargetPool::default(),
            ctx,
            effect_shaders,
            color_shaders,
            downsample_shaders,
        })
    }

    fn mark_device_lost(&mut self, reason: &str) {
        if !self.device_lost {
            log::error!("amdgpu renderer device lost: {reason}");
            self.device_lost = true;
        }
        self.ctx.submitter.mark_lost();
        self.pending_acquires.clear();
        self.dmabuf_textures.clear();
        self.shm_textures.clear();
        self.async_shm.on_device_lost();
        self.ubo_pool.clear();
        self.ib_pool.clear();
        self.blur_scratch_pool.clear();
        self.blend_target_pool.clear();
        for frame in self.pending_frames.drain(..) {
            frame.abandon();
        }
    }

    fn finish_frame_blocking(
        &mut self,
        pending: PendingFrame,
        sampled_shm_syncs: &[Rc<std::cell::RefCell<Option<Rc<OwnedFd>>>>],
        context: &str,
    ) -> Result<RenderCompletion, RendererError> {
        if let Err(err) = pending.wait_cpu_typed(SYNC_WAIT_TIMEOUT) {
            return match err {
                SyncWaitError::DeviceLost(msg) | SyncWaitError::Timeout(msg) => {
                    pending.abandon();
                    self.mark_device_lost(&msg);
                    Err(RendererError::DeviceLost)
                }
                SyncWaitError::Other(msg) => {
                    log::warn!("{context}: {msg}");
                    Err(RendererError::RenderFailed)
                }
            };
        }
        for cell in sampled_shm_syncs {
            *cell.borrow_mut() = None;
        }
        self.recycle_completed_frame(pending);
        Ok(RenderCompletion::blocking_fallback())
    }

    fn ensure_not_lost(&self) -> Result<(), RendererError> {
        if self.device_lost {
            Err(RendererError::DeviceLost)
        } else {
            Ok(())
        }
    }

    fn recycle_completed_frame(&mut self, frame: PendingFrame) {
        let (completion, resources) = frame.into_completed();
        if self.device_lost {
            return;
        }
        if let Some(syncobj) = completion {
            self.ctx.submitter.recycle_syncobj(syncobj);
        }
        if let Some(boxed) = resources {
            if let Ok(retained) = boxed.downcast::<RetainedSubmitResources>() {
                if let Some(ib_bo) = retained.ib_bo {
                    if self.ib_pool.len() < MAX_IB_POOL_ENTRIES {
                        self.ib_pool.push(ib_bo);
                    }
                }
                for slab in retained.ubo_slabs {
                    if self.ubo_pool.len() >= MAX_FREE_UBO_SLABS {
                        break;
                    }
                    self.ubo_pool.push(slab);
                }
                for pyramid in retained.blur_scratches {
                    self.blur_scratch_pool.put(pyramid);
                }
                for bt in retained.blend_targets {
                    self.blend_target_pool.put(bt);
                }
            }
        }
    }

    fn reap(&mut self) {
        let mut lost_errno = None;
        let frames = std::mem::take(&mut self.pending_frames);
        for frame in frames {
            match frame.poll_status() {
                SyncPollStatus::Signaled => {
                    if lost_errno.is_none() && !self.device_lost {
                        self.recycle_completed_frame(frame);
                    } else {
                        self.pending_frames.push(frame);
                    }
                }
                SyncPollStatus::Pending => {
                    self.pending_frames.push(frame);
                }
                SyncPollStatus::DeviceLost(errno) => {
                    lost_errno.get_or_insert(errno);
                    self.pending_frames.push(frame);
                }
            }
        }
        if let Some(errno) = lost_errno {
            self.mark_device_lost(&format!("syncobj poll errno={errno}"));
        }
    }

    fn checkout_blend_target(
        &mut self,
        width: u32,
        height: u32,
    ) -> Result<BlendTarget, RendererError> {
        if let Some(bt) = self.blend_target_pool.take(width, height) {
            return Ok(bt);
        }
        allocate_blend_target(&self.ctx.device, width, height)
    }

    fn submit_pm4_with_sync(
        &mut self,
        pm4: &mut Pm4Builder,
        foreign_read_bos: &[u32],
        foreign_write_bos: &[u32],
        wait_syncobjs: &[u32],
        mut retained: RetainedSubmitResources,
        err: RendererError,
    ) -> Result<PendingFrame, RendererError> {
        if pm4.is_empty() {
            return Err(err);
        }
        pm4.pad_to_dwords(8);

        let byte_len = pm4.len().checked_mul(4).ok_or_else(|| err.clone())? as u64;
        let mut best_idx: Option<usize> = None;
        for (idx, bo) in self.ib_pool.iter().enumerate() {
            let size = bo.size();
            if size >= byte_len && best_idx.map_or(true, |best| size < self.ib_pool[best].size()) {
                best_idx = Some(idx);
            }
        }
        let mut ib_bo = if let Some(idx) = best_idx {
            self.ib_pool.swap_remove(idx)
        } else {
            self.ctx
                .device
                .alloc_bo(
                    BoDomain::GttWriteCombined,
                    VaZone::Main,
                    byte_len.max(MIN_IB_POOL_BYTES),
                    32,
                    true,
                    true,
                )
                .map_err(|e| {
                    log::warn!("amdgpu IB BO allocation failed: {e}");
                    err.clone()
                })?
        };
        let ib_va = ib_bo.va().ok_or_else(|| err.clone())?;
        let dst = ib_bo.as_mut_slice().ok_or_else(|| err.clone())?;
        if dst.len() < byte_len as usize {
            return Err(err);
        }
        for (i, &dword) in pm4.as_slice().iter().enumerate() {
            let off = i * 4;
            dst[off..off + 4].copy_from_slice(&dword.to_le_bytes());
        }

        let ib_dwords = u32::try_from(pm4.len()).map_err(|_| err.clone())?;
        let request = SubmitRequest {
            ib_va,
            ib_dwords,
            foreign_read_bos,
            foreign_write_bos,
            wait_syncobjs,
            vm_timeline_point: self.ctx.device.latest_vm_timeline_point(),
        };
        retained.ib_bo = Some(ib_bo);
        self.ctx
            .submitter
            .submit_typed(&request, Box::new(retained))
            .map_err(|e| {
                if e.is_terminal_loss() {
                    self.mark_device_lost(&e.to_string());
                    RendererError::DeviceLost
                } else {
                    log::warn!("amdgpu queue submission failed: {e}");
                    err
                }
            })
    }
}

impl Renderer for AmdGpuRenderer {
    fn api(&self) -> GraphicsApi {
        GraphicsApi::AmdGpu
    }

    fn capabilities(&self) -> &RendererCapabilities {
        &self.capabilities
    }

    fn import_dmabuf(&mut self, source: &DmaBuf) -> Result<Rc<dyn Texture>, RendererError> {
        self.ensure_not_lost()?;
        self.reap();
        self.ensure_not_lost()?;
        if let Some(existing) = self.dmabuf_textures.get(&source.id) {
            return Ok(Rc::clone(existing));
        }
        let tex = import_dmabuf_texture(&self.ctx.device, source)?;
        let tex: Rc<dyn Texture> = Rc::new(tex);
        self.dmabuf_textures.insert(source.id, Rc::clone(&tex));
        Ok(tex)
    }

    fn test_import_dmabuf(&mut self, source: &DmaBuf) -> Result<(), RendererError> {
        self.ensure_not_lost()?;
        self.reap();
        self.ensure_not_lost()?;
        import_dmabuf_texture(&self.ctx.device, source).map(drop)
    }

    fn import_shm(&mut self, image: ShmImage<'_>) -> Result<Rc<dyn Texture>, RendererError> {
        self.ensure_not_lost()?;
        self.reap();
        self.ensure_not_lost()?;
        import_shm_texture(&self.ctx.device, image).map(|tex| Rc::new(tex) as Rc<dyn Texture>)
    }

    fn cached_shm_revision(&self, key: ShmTextureKey) -> Option<u64> {
        self.shm_textures.peek(&key).map(|entry| entry.revision)
    }

    fn import_shm_cached(
        &mut self,
        key: ShmTextureKey,
        revision: u64,
        image: ShmImage<'_>,
        damage: ShmUploadDamage<'_>,
    ) -> Result<Rc<dyn Texture>, RendererError> {
        self.ensure_not_lost()?;
        self.reap();
        self.ensure_not_lost()?;

        if let Some(entry) = self.shm_textures.get_mut(&key) {
            if entry.width == image.width
                && entry.height == image.height
                && entry.fourcc == image.fourcc
            {
                match damage {
                    ShmUploadDamage::None => {
                        entry.revision = revision;
                        return Ok(Rc::clone(&entry.texture) as Rc<dyn Texture>);
                    }
                    ShmUploadDamage::Partial(rects) => {
                        if !entry.texture.bo.is_foreign()
                            && Rc::strong_count(&entry.texture) == 1
                            && Rc::weak_count(&entry.texture) == 0
                            && Rc::strong_count(&entry.texture.bo) == 1
                            && Rc::weak_count(&entry.texture.bo) == 0
                        {
                            self.async_shm.surfaces.remove(&key);
                            self.async_shm.pending_zero_copy.remove(&key);
                            let tex_mut = Rc::get_mut(&mut entry.texture)
                                .expect("unique AmdGpuTexture checked above");
                            update_shm_texture_subrects(tex_mut, image, rects)?;
                            entry.revision = revision;
                            return Ok(Rc::clone(&entry.texture) as Rc<dyn Texture>);
                        }
                    }
                    ShmUploadDamage::Full => {}
                }
            }
        }

        self.async_shm.surfaces.remove(&key);
        self.async_shm.pending_zero_copy.remove(&key);
        let width = image.width;
        let height = image.height;
        let fourcc = image.fourcc;
        let tex = Rc::new(import_shm_texture(&self.ctx.device, image)?);
        self.shm_textures.insert(
            key,
            CachedAmdShm { texture: Rc::clone(&tex), revision, width, height, fourcc },
        );
        Ok(tex as Rc<dyn Texture>)
    }

    fn invalidate_shm(&mut self, key: ShmTextureKey) {
        self.shm_textures.remove(&key);
        self.async_shm.surfaces.remove(&key);
        self.async_shm.pending_zero_copy.remove(&key);
    }

    fn invalidate_dmabuf(&mut self, id: DmaBufId) {
        self.dmabuf_textures.remove(&id);
    }

    fn upload_rgba(
        &mut self,
        pixels: &[u8],
        width: i32,
        height: i32,
    ) -> Result<Rc<dyn Texture>, RendererError> {
        self.ensure_not_lost()?;
        self.reap();
        self.ensure_not_lost()?;
        upload_rgba_texture(&self.ctx.device, pixels, width, height)
            .map(|tex| Rc::new(tex) as Rc<dyn Texture>)
    }

    fn import_output_target(
        &mut self,
        source: &DmaBuf,
    ) -> Result<Box<dyn RenderTarget>, RendererError> {
        self.ensure_not_lost()?;
        self.reap();
        self.ensure_not_lost()?;
        import_dmabuf_output_target(&self.ctx.device, source)
            .map(|target| Box::new(target) as Box<dyn RenderTarget>)
    }

    fn create_offscreen_target(
        &mut self,
        width: i32,
        height: i32,
    ) -> Result<Box<dyn OffscreenTarget>, RendererError> {
        self.ensure_not_lost()?;
        self.reap();
        self.ensure_not_lost()?;
        create_offscreen_target(&self.ctx.device, width, height)
            .map(|target| Box::new(target) as Box<dyn OffscreenTarget>)
    }

    fn render(
        &mut self,
        target: &mut dyn RenderTarget,
        frame: RenderFrame<'_>,
    ) -> Result<RenderCompletion, RendererError> {
        self.ensure_not_lost()?;
        self.reap();
        self.ensure_not_lost()?;
        // Drain pending acquires immediately so an early error never leaves stale acquires blocking a later frame.
        let mut wait_objs = std::mem::take(&mut self.pending_acquires);

        let target_view =
            resolve_target(target, self.ctx.device.device_id(), RendererError::RenderFailed)?;
        let w = target_view.surface.width;
        let h = target_view.surface.height;
        let h_i32 = h as i32;
        let Some(output_bounds) = RectI::new(0, 0, w as i32, h_i32) else {
            return Err(RendererError::RenderFailed);
        };
        let effective_damage = crate::render::effective_frame_damage(
            frame.damage,
            output_bounds,
            frame.preserve_contents,
        );

        let clear_scissors = compute_clear_scissors(
            w,
            h,
            output_bounds,
            &effective_damage,
            frame.preserve_contents,
            frame.presentation_transform,
        );
        let clear_color = frame.clear_color.unwrap_or(target_view.default_clear_color);

        let mut resources = FrameResources::with_capacity(frame.recipe.elements.len());
        let mut frame_blend_targets: Vec<BlendTarget> = Vec::new();
        let mut pm4 = Pm4Builder::new();
        emit_3d_preamble(&mut pm4, &self.ctx.attr_ring);

        let sync_mode = frame.sync_mode;
        let use_linear_blend =
            matches!(frame.linear_blend, Some(tf) if tf != TransferFunction::ExtLinear);

        if let Some(ss) = frame.supersample {
            let Some(full_bounds) = RectI::new(0, 0, ss.render_width, ss.render_height) else {
                return Err(RendererError::RenderFailed);
            };
            let Some((scene_damage, horiz_scissors, phys_scissors, partial)) =
                supersample_pass_damage_and_scissors(
                    &frame,
                    ss.render_width,
                    ss.render_height,
                    w as i32,
                    h_i32,
                )
            else {
                return Err(RendererError::RenderFailed);
            };
            let rw = ss.render_width as u32;
            let rh = ss.render_height as u32;

            let full_bt = self.checkout_blend_target(rw, rh)?;
            let horiz_bt = self.checkout_blend_target(w, rh)?;
            let full_view = TargetView {
                bo: Rc::clone(&full_bt.bo),
                surface: full_bt.surface,
                format: LinearColorFormat::Abgr16161616F,
                cb_regs: full_bt.cb_regs,
                sample_img_rsrc: full_bt.img_rsrc,
                default_clear_color: [0.0; 4],
                dmabuf_fds: None,
                is_external: false,
            };
            let full_img_rsrc = full_bt.img_rsrc;
            let horiz_cb_regs = horiz_bt.cb_regs;
            let horiz_img_rsrc = horiz_bt.img_rsrc;
            frame_blend_targets.push(full_bt);
            frame_blend_targets.push(horiz_bt);

            let linear_clear = [
                ss.output_tf.decode(f64::from(clear_color[0])) as f32,
                ss.output_tf.decode(f64::from(clear_color[1])) as f32,
                ss.output_tf.decode(f64::from(clear_color[2])) as f32,
                clear_color[3],
            ];
            let retargeted = retarget_elements(&frame.recipe.elements, ss.output_tf);
            let scene_recipe = OutputFrameRecipe { elements: retargeted };
            let scene_clear_scissors = compute_clear_scissors(
                rw,
                rh,
                full_bounds,
                &scene_damage,
                partial,
                frame.presentation_transform,
            );
            let scene_frame = RenderFrame {
                recipe: &scene_recipe,
                damage: &scene_damage,
                preserve_contents: partial,
                presentation_transform: frame.presentation_transform,
                sync_mode,
                clear_color: Some(linear_clear),
                blur_reference: frame.blur_reference,
                linear_blend: Some(ss.output_tf),
                supersample: None,
                supersample_damage: None,
            };
            prepare_and_emit_pass(
                &self.ctx,
                &self.effect_shaders,
                &mut self.color_shaders,
                &mut pm4,
                &full_view,
                &scene_frame,
                &scene_clear_scissors,
                linear_clear,
                &mut resources,
                &mut self.ubo_pool,
                &mut self.blur_scratch_pool,
                false,
            )?;

            if !horiz_scissors.is_empty() || !phys_scissors.is_empty() {
                let quad_ubo_va = upload_quad_ubo_with_va(
                    &self.ctx.device,
                    &mut resources.ubo_arena,
                    &mut self.ubo_pool,
                    &QuadVertexUniforms::fullscreen(),
                    "supersample quad",
                )?;
                let attr_rsrc = self.ctx.attr_ring.buf_rsrc();
                let samp_nearest = build_sq_img_samp_2d(SamplerFilter::Nearest);

                if !horiz_scissors.is_empty() {
                    pm4.pws_cb_flush_and_wait(false, false);

                    let h_ps = self
                        .downsample_shaders
                        .get_or_compile(DownsampleShaderKey { filter: ss.filter, encode_tf: None })
                        .map_err(|e| {
                            log::warn!("amdgpu downsample H shader failed: {e}");
                            RendererError::RenderFailed
                        })?;
                    let h_ubo = DownsamplePsUniforms {
                        src_size: [rw as f32, rh as f32],
                        dst_size: [w as f32, rh as f32],
                        axis: [1.0, 0.0],
                        dst_bt1886_lb_over_lw: 0.0,
                        dst_power_exponent: 1.0,
                    };
                    let h_ubo_va = upload_ubo_bytes_with_va(
                        &self.ctx.device,
                        &mut resources.ubo_arena,
                        &mut self.ubo_pool,
                        &h_ubo.to_le_bytes(),
                        "supersample H ps",
                    )?;
                    emit_bind_color_target(&mut pm4, &horiz_cb_regs, w, rh);
                    emit_bind_shaders(&mut pm4, &self.ctx.gs_1_param, &h_ps);
                    emit_blend_mode(&mut pm4, BlendMode::None);
                    emit_gs_user_data_ubo(&mut pm4, &attr_rsrc, quad_ubo_va);
                    emit_ps_img_ubo_user_data(&mut pm4, &full_img_rsrc, &samp_nearest, h_ubo_va);
                    for &scissor in &horiz_scissors {
                        emit_scissor(&mut pm4, scissor);
                        emit_draw_quad(&mut pm4);
                    }
                    pm4.pws_cb_flush_and_wait(false, false);
                }

                if !phys_scissors.is_empty() {
                    let tf_id = shader_tf(ss.output_tf);
                    let encode_xform = encode_from_linear(ss.output_tf);
                    let color_u = color_uniforms(Some(&encode_xform));
                    let v_ps = self
                        .downsample_shaders
                        .get_or_compile(DownsampleShaderKey {
                            filter: ss.filter,
                            encode_tf: Some(tf_id),
                        })
                        .map_err(|e| {
                            log::warn!("amdgpu downsample V shader failed: {e}");
                            RendererError::RenderFailed
                        })?;
                    let v_ubo = DownsamplePsUniforms {
                        src_size: [w as f32, rh as f32],
                        dst_size: [w as f32, h as f32],
                        axis: [0.0, 1.0],
                        dst_bt1886_lb_over_lw: color_u.dst_bt1886_lb_over_lw,
                        dst_power_exponent: color_u.dst_power_exponent,
                    };
                    let v_ubo_va = upload_ubo_bytes_with_va(
                        &self.ctx.device,
                        &mut resources.ubo_arena,
                        &mut self.ubo_pool,
                        &v_ubo.to_le_bytes(),
                        "supersample V ps",
                    )?;
                    emit_bind_color_target(&mut pm4, &target_view.cb_regs, w, h);
                    emit_bind_shaders(&mut pm4, &self.ctx.gs_1_param, &v_ps);
                    emit_blend_mode(&mut pm4, BlendMode::None);
                    emit_gs_user_data_ubo(&mut pm4, &attr_rsrc, quad_ubo_va);
                    emit_ps_img_ubo_user_data(&mut pm4, &horiz_img_rsrc, &samp_nearest, v_ubo_va);
                    for &scissor in &phys_scissors {
                        emit_scissor(&mut pm4, scissor);
                        emit_draw_quad(&mut pm4);
                    }
                }
            }
        } else if use_linear_blend {
            let output_tf = frame.linear_blend.unwrap();
            let regions = create_regions(&frame.recipe.elements, output_bounds, true);
            let blend_damage = intersect_damage(&regions.blend, &effective_damage);

            if !blend_damage.is_empty() {
                let bt = self.checkout_blend_target(w, h)?;
                let blend_view = TargetView {
                    bo: Rc::clone(&bt.bo),
                    surface: bt.surface,
                    format: LinearColorFormat::Abgr16161616F,
                    cb_regs: bt.cb_regs,
                    sample_img_rsrc: bt.img_rsrc,
                    default_clear_color: [0.0; 4],
                    dmabuf_fds: None,
                    is_external: false,
                };
                let blend_img_rsrc = bt.img_rsrc;
                frame_blend_targets.push(bt);

                let mut blend_clipped = blend_damage.clone();
                blend_clipped.intersect_rect(output_bounds);
                let blend_clear_scissors: Vec<ScissorRect> = blend_clipped
                    .rects()
                    .iter()
                    .filter_map(|rect| framebuffer_rect(h_i32, *rect, frame.presentation_transform))
                    .filter_map(amdgpu_scissor)
                    .collect();

                let retargeted = retarget_elements(&frame.recipe.elements, output_tf);
                let blend_recipe = OutputFrameRecipe { elements: retargeted };
                let blend_frame = RenderFrame {
                    recipe: &blend_recipe,
                    damage: &blend_damage,
                    preserve_contents: true,
                    presentation_transform: frame.presentation_transform,
                    sync_mode,
                    clear_color: Some([0.0, 0.0, 0.0, 0.0]),
                    blur_reference: frame.blur_reference,
                    linear_blend: Some(output_tf),
                    supersample: None,
                    supersample_damage: None,
                };
                prepare_and_emit_pass(
                    &self.ctx,
                    &self.effect_shaders,
                    &mut self.color_shaders,
                    &mut pm4,
                    &blend_view,
                    &blend_frame,
                    &blend_clear_scissors,
                    [0.0, 0.0, 0.0, 0.0],
                    &mut resources,
                    &mut self.ubo_pool,
                    &mut self.blur_scratch_pool,
                    false,
                )?;
                pm4.pws_cb_flush_and_wait(false, false);

                let direct_damage = intersect_damage(&regions.direct, &effective_damage);
                let direct_frame = RenderFrame {
                    recipe: frame.recipe,
                    damage: &direct_damage,
                    preserve_contents: frame.preserve_contents,
                    presentation_transform: frame.presentation_transform,
                    sync_mode,
                    clear_color: frame.clear_color,
                    blur_reference: frame.blur_reference,
                    linear_blend: None,
                    supersample: None,
                    supersample_damage: None,
                };
                prepare_and_emit_pass(
                    &self.ctx,
                    &self.effect_shaders,
                    &mut self.color_shaders,
                    &mut pm4,
                    &target_view,
                    &direct_frame,
                    &clear_scissors,
                    clear_color,
                    &mut resources,
                    &mut self.ubo_pool,
                    &mut self.blur_scratch_pool,
                    true,
                )?;

                if !blend_clear_scissors.is_empty() {
                    let encode_ct = encode_from_linear(output_tf);
                    let mut transfer_pk = TexturePipelineKey::from_color(Some(&encode_ct), true);
                    transfer_pk.alpha_mode = ALPHA_PREMUL_ELECTRICAL;
                    let transfer_key = ColorShaderKey::from_pipeline_key(transfer_pk, false)
                        .map_err(|e| {
                            log::warn!("amdgpu transfer key failed: {e}");
                            RendererError::RenderFailed
                        })?;
                    let transfer_shader =
                        self.color_shaders
                            .get_or_compile(transfer_key)
                            .map_err(|e| {
                                log::warn!("amdgpu transfer shader failed: {e}");
                                RendererError::RenderFailed
                            })?;
                    let quad_ubo_va = upload_quad_ubo_with_va(
                        &self.ctx.device,
                        &mut resources.ubo_arena,
                        &mut self.ubo_pool,
                        &QuadVertexUniforms::fullscreen(),
                        "linear_blend transfer quad",
                    )?;
                    let ps_ubo = build_color_ps_uniforms(
                        &TextureMask::None,
                        1.0,
                        Some(&encode_ct),
                        [0.0, 0.0],
                        ColorRepresentation::default().yuv_conversion(false),
                        [0; 8],
                    );
                    let ps_ubo_va = upload_ubo_bytes_with_va(
                        &self.ctx.device,
                        &mut resources.ubo_arena,
                        &mut self.ubo_pool,
                        &ps_ubo.to_le_bytes(),
                        "linear_blend transfer ps",
                    )?;
                    let attr_rsrc = self.ctx.attr_ring.buf_rsrc();
                    let samp_linear = build_sq_img_samp_2d(SamplerFilter::Linear);

                    emit_bind_shaders(&mut pm4, &self.ctx.gs_1_param, &transfer_shader);
                    emit_blend_mode(&mut pm4, BlendMode::Premultiplied);
                    emit_gs_user_data_ubo(&mut pm4, &attr_rsrc, quad_ubo_va);
                    emit_ps_img_ubo_user_data(&mut pm4, &blend_img_rsrc, &samp_linear, ps_ubo_va);
                    for &scissor in &blend_clear_scissors {
                        emit_scissor(&mut pm4, scissor);
                        emit_draw_quad(&mut pm4);
                    }
                }
            } else {
                let elided_frame = RenderFrame {
                    recipe: frame.recipe,
                    damage: &effective_damage,
                    preserve_contents: frame.preserve_contents,
                    presentation_transform: frame.presentation_transform,
                    sync_mode,
                    clear_color: frame.clear_color,
                    blur_reference: frame.blur_reference,
                    linear_blend: None,
                    supersample: None,
                    supersample_damage: None,
                };
                prepare_and_emit_pass(
                    &self.ctx,
                    &self.effect_shaders,
                    &mut self.color_shaders,
                    &mut pm4,
                    &target_view,
                    &elided_frame,
                    &clear_scissors,
                    clear_color,
                    &mut resources,
                    &mut self.ubo_pool,
                    &mut self.blur_scratch_pool,
                    false,
                )?;
            }
        } else {
            let effective_frame = RenderFrame { damage: &effective_damage, ..frame };
            prepare_and_emit_pass(
                &self.ctx,
                &self.effect_shaders,
                &mut self.color_shaders,
                &mut pm4,
                &target_view,
                &effective_frame,
                &clear_scissors,
                clear_color,
                &mut resources,
                &mut self.ubo_pool,
                &mut self.blur_scratch_pool,
                false,
            )?;
        }

        pm4.pws_cb_flush_and_wait(false, false);

        let sampled_fd_refs = collect_sampled_fd_refs(&resources.sampled_dmabuf_fds);
        let implicit_waits = export_implicit_read_waits(
            &self.ctx.device,
            &sampled_fd_refs,
            &mut self.implicit_sync_supported,
            RendererError::RenderFailed,
        )?;
        wait_objs.extend(implicit_waits);

        let wait_handles: Vec<u32> = wait_objs.iter().map(SyncObj::handle).collect();
        let foreign_write_storage = [target_view.bo.handle()];
        let foreign_write_bos: &[u32] =
            if target_view.bo.is_foreign() { &foreign_write_storage } else { &[] };

        let target_dmabuf_fds = target_view.dmabuf_fds;
        let pending = self.submit_pm4_with_sync(
            &mut pm4,
            &resources.foreign_read_bos,
            foreign_write_bos,
            &wait_handles,
            RetainedSubmitResources {
                ib_bo: None,
                ubo_slabs: resources.ubo_arena.into_slabs(),
                blur_scratches: resources.blur_scratches,
                blend_targets: frame_blend_targets,
                _sampled_bos: resources.sampled_bos,
                _target_bo: target_view.bo,
                _wait_objs: wait_objs,
            },
            RendererError::RenderFailed,
        )?;

        match sync_mode {
            RenderSyncMode::BlockingFinishFallback => self.finish_frame_blocking(
                pending,
                &resources.sampled_shm_syncs,
                "amdgpu blocking finish wait failed",
            ),
            RenderSyncMode::ExplicitInFence => match pending.export_sync_file() {
                Ok(sync_fd) => {
                    let shm_sync_dup = if resources.sampled_shm_syncs.is_empty() {
                        Ok(None)
                    } else {
                        sync_fd.as_fd().try_clone_to_owned().map(Some)
                    };
                    match shm_sync_dup {
                        Ok(maybe_dup) => {
                            if let Some(dup) = maybe_dup {
                                let shared = Rc::new(dup);
                                for cell in &resources.sampled_shm_syncs {
                                    *cell.borrow_mut() = Some(Rc::clone(&shared));
                                }
                            }
                            attach_implicit_fence(
                                &sampled_fd_refs,
                                DMA_BUF_SYNC_READ,
                                &sync_fd,
                                &mut self.implicit_sync_supported,
                            );
                            if let Some(ref target_fds) = target_dmabuf_fds {
                                let target_fd_refs: Vec<&OwnedFd> = target_fds.iter().collect();
                                attach_implicit_fence(
                                    &target_fd_refs,
                                    DMA_BUF_SYNC_WRITE,
                                    &sync_fd,
                                    &mut self.implicit_sync_supported,
                                );
                            }
                            self.pending_frames.push(pending);
                            Ok(RenderCompletion::explicit(sync_fd))
                        }
                        Err(err) => {
                            log::warn!(
                                "amdgpu sync-file dup for SHM last_gfx_use failed ({err}); falling back to blocking wait"
                            );
                            self.finish_frame_blocking(
                                pending,
                                &resources.sampled_shm_syncs,
                                "amdgpu explicit fallback wait failed",
                            )
                        }
                    }
                }
                Err(err) => {
                    log::warn!(
                        "amdgpu explicit sync-file export failed ({err}); falling back to blocking wait"
                    );
                    self.finish_frame_blocking(
                        pending,
                        &resources.sampled_shm_syncs,
                        "amdgpu explicit fallback wait failed",
                    )
                }
            },
        }
    }

    fn readback(
        &mut self,
        target: &dyn RenderTarget,
        rect: RectI,
        stride: usize,
        dst: &mut [u8],
    ) -> Result<(), RendererError> {
        self.ensure_not_lost()?;
        self.reap();
        self.ensure_not_lost()?;
        let target_view =
            resolve_target(target, self.ctx.device.device_id(), RendererError::ReadbackFailed)?;
        let tw = target_view.surface.width as i32;
        let th = target_view.surface.height as i32;

        if rect.width <= 0 || rect.height <= 0 {
            return Err(RendererError::ReadbackFailed);
        }
        let row_bytes = (rect.width as usize).saturating_mul(4);
        if stride < row_bytes {
            return Err(RendererError::ReadbackFailed);
        }
        let Some(needed) = stride.checked_mul(rect.height as usize) else {
            return Err(RendererError::ReadbackFailed);
        };
        if dst.len() < needed
            || rect.x < 0
            || rect.y < 0
            || rect.x.saturating_add(rect.width) > tw
            || rect.y.saturating_add(rect.height) > th
        {
            return Err(RendererError::ReadbackFailed);
        }

        let wait_objs = if target_view.is_external {
            if let Some(ref target_fds) = target_view.dmabuf_fds {
                let fd_refs: Vec<&OwnedFd> = target_fds.iter().collect();
                export_implicit_read_waits(
                    &self.ctx.device,
                    &fd_refs,
                    &mut self.implicit_sync_supported,
                    RendererError::ReadbackFailed,
                )?
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        let wait_handles: Vec<u32> = wait_objs.iter().map(SyncObj::handle).collect();

        let src_img_rsrc = target_view.sample_img_rsrc;

        let dst_stride = u32::try_from(
            u64::from(rect.width as u32)
                .checked_mul(4)
                .ok_or(RendererError::ReadbackFailed)?
                .next_multiple_of(GFX11_LINEAR_ALIGN_BYTES),
        )
        .map_err(|_| RendererError::ReadbackFailed)?;
        let staging_bytes = u64::from(dst_stride)
            .checked_mul(u64::from(rect.height as u32))
            .ok_or(RendererError::ReadbackFailed)?
            .max(4096);

        // Declare `staging_bo` before `pending_frame` so `PendingFrame::drop` drains the GPU before freeing it.
        let staging_bo = self
            .ctx
            .device
            .alloc_bo(
                BoDomain::GttCacheable,
                VaZone::Main,
                staging_bytes,
                GFX11_LINEAR_ALIGN_BYTES,
                true,
                false,
            )
            .map_err(|e| {
                log::warn!("amdgpu readback staging BO allocation failed: {e}");
                RendererError::ReadbackFailed
            })?;
        let staging_va = staging_bo.va().ok_or(RendererError::ReadbackFailed)?;

        let dst_regs = build_cb_color0_linear(
            LinearSurfaceDesc {
                va: staging_va,
                width: rect.width as u32,
                height: rect.height as u32,
                stride_bytes: dst_stride,
            },
            LinearColorFormat::Argb8888,
        )
        .map_err(|_| RendererError::ReadbackFailed)?;

        let ubo = QuadVertexUniforms {
            transform_c0: [2.0, 0.0, 0.0, 0.0],
            transform_c1: [0.0, 2.0, 0.0, 0.0],
            transform_c2: [-1.0, -1.0, 0.0, 0.0],
            tex_c0: [rect.width as f32 / tw as f32, 0.0, 0.0, 0.0],
            tex_c1: [0.0, rect.height as f32 / th as f32, 0.0, 0.0],
            tex_c2: [rect.x as f32 / tw as f32, rect.y as f32 / th as f32, 0.0, 0.0],
            item_size: [rect.width as f32, rect.height as f32, 0.0, 0.0],
        };
        let mut readback_ubo_arena = UboArena::new();
        let ubo_va = upload_quad_ubo_with_va(
            &self.ctx.device,
            &mut readback_ubo_arena,
            &mut self.ubo_pool,
            &ubo,
            "readback",
        )
        .map_err(|_| RendererError::ReadbackFailed)?;

        let mut pm4 = Pm4Builder::new();
        emit_3d_preamble(&mut pm4, &self.ctx.attr_ring);
        emit_bind_color_target(&mut pm4, &dst_regs, rect.width as u32, rect.height as u32);
        emit_blend_mode(&mut pm4, BlendMode::None);
        emit_bind_shaders(&mut pm4, &self.ctx.gs_1_param, &self.ctx.ps_tex_fp16);

        let attr_rsrc = self.ctx.attr_ring.buf_rsrc();
        emit_gs_user_data(
            &mut pm4,
            0,
            &[
                attr_rsrc[0],
                attr_rsrc[1],
                attr_rsrc[2],
                attr_rsrc[3],
                ubo_va as u32,
                (ubo_va >> 32) as u32,
            ],
        );

        let samp = build_sq_img_samp_2d(SamplerFilter::Nearest);
        let mut ps_data = [0u32; 14];
        ps_data[..8].copy_from_slice(&src_img_rsrc);
        ps_data[8..12].copy_from_slice(&samp);
        ps_data[12] = 1.0f32.to_bits();
        ps_data[13] = 0u32;
        emit_ps_user_data(&mut pm4, 0, &ps_data);

        emit_draw_quad(&mut pm4);
        pm4.pws_cb_flush_and_wait(false, false);

        let foreign_read_storage = [target_view.bo.handle()];
        let foreign_read_bos: &[u32] =
            if target_view.bo.is_foreign() { &foreign_read_storage } else { &[] };

        let pending_frame = self.submit_pm4_with_sync(
            &mut pm4,
            foreign_read_bos,
            &[],
            &wait_handles,
            RetainedSubmitResources {
                ib_bo: None,
                ubo_slabs: readback_ubo_arena.into_slabs(),
                blur_scratches: Vec::new(),
                blend_targets: Vec::new(),
                _sampled_bos: Vec::new(),
                _target_bo: Rc::clone(&target_view.bo),
                _wait_objs: wait_objs,
            },
            RendererError::ReadbackFailed,
        )?;
        if let Err(err) = pending_frame.wait_cpu_typed(SYNC_WAIT_TIMEOUT) {
            return match err {
                SyncWaitError::DeviceLost(msg) | SyncWaitError::Timeout(msg) => {
                    pending_frame.abandon();
                    self.mark_device_lost(&msg);
                    Err(RendererError::DeviceLost)
                }
                SyncWaitError::Other(msg) => {
                    log::warn!("amdgpu readback wait failed: {msg}");
                    Err(RendererError::ReadbackFailed)
                }
            };
        }
        self.recycle_completed_frame(pending_frame);

        let mapped = staging_bo.as_slice().ok_or(RendererError::ReadbackFailed)?;
        let dst_stride_usize = dst_stride as usize;
        for y in 0..rect.height as usize {
            let src_off = y * dst_stride_usize;
            let dst_off = y * stride;
            dst[dst_off..dst_off + row_bytes]
                .copy_from_slice(&mapped[src_off..src_off + row_bytes]);
        }
        Ok(())
    }

    fn capture_transparent(
        &mut self,
        elements: &[FrameElement],
        width: i32,
        height: i32,
        blur_reference: (i32, i32),
        presentation_transform: OutputPresentationTransform,
    ) -> Result<Rc<dyn Texture>, RendererError> {
        self.ensure_not_lost()?;
        self.reap();
        self.ensure_not_lost()?;
        if width <= 0 || height <= 0 {
            self.pending_acquires.clear();
            return Err(RendererError::RenderFailed);
        }
        let mut target = create_offscreen_target(&self.ctx.device, width, height).map_err(|e| {
            self.pending_acquires.clear();
            e
        })?;
        let rect = RectI::new(0, 0, width, height).ok_or_else(|| {
            self.pending_acquires.clear();
            RendererError::RenderFailed
        })?;
        let recipe = OutputFrameRecipe { elements: elements.to_vec() };
        let damage = DamageRegion::from_rect(rect);
        self.render(
            &mut target,
            RenderFrame {
                recipe: &recipe,
                damage: &damage,
                preserve_contents: false,
                presentation_transform,
                sync_mode: RenderSyncMode::BlockingFinishFallback,
                clear_color: None,
                blur_reference: Some(blur_reference),
                linear_blend: None,
                supersample: None,
                supersample_damage: None,
            },
        )?;
        Ok(Rc::new(AmdGpuTexture {
            device_id: self.ctx.device.device_id(),
            bo: target.bo,
            chroma_bo: None,
            meta_bo: None,
            surface: target.surface,
            format: LinearColorFormat::Argb8888,
            img_rsrc: target.sample_img_rsrc,
            chroma_img_rsrc: None,
            is_opaque_format: false,
            yuv_mode: 0,
            yuv_size: [0.0, 0.0],
            dmabuf_fds: Rc::new(Vec::new()),
            last_gfx_use: Rc::new(std::cell::RefCell::new(None)),
        }))
    }

    fn wait_acquire(&mut self, acquire: &AcquireSync) -> Result<(), RendererError> {
        self.ensure_not_lost()?;
        let sync_file = match acquire.prepare_wait_fd() {
            Ok(None) => return Ok(()),
            Ok(Some(sync_file)) => sync_file,
            Err(error) => {
                log::warn!("amdgpu acquire sync-file export failed: {error}");
                return wait_acquire_on_cpu(acquire);
            }
        };
        match SyncObj::from_sync_file(&self.ctx.device, sync_file.as_fd()) {
            Ok(obj) => {
                self.pending_acquires.push(obj);
                Ok(())
            }
            Err(error) => {
                log::warn!("amdgpu acquire sync-file import failed: {error}");
                wait_sync_file_cpu(sync_file.as_fd()).map_err(|cpu_err| {
                    log::warn!("amdgpu acquire CPU wait failed: {cpu_err}");
                    RendererError::FenceWaitFailed
                })
            }
        }
    }

    fn make_current(&self) {}

    fn wait_fence(&mut self, fence: OwnedFd) -> Result<(), RendererError> {
        self.ensure_not_lost()?;
        wait_sync_file_cpu(fence.as_fd()).map_err(|error| {
            log::warn!("amdgpu fence wait failed: {error}");
            RendererError::FenceWaitFailed
        })
    }

    fn supports_async_shm(&self) -> bool {
        true
    }

    fn begin_async_shm_upload(
        &mut self,
        transfer_id: AsyncShmTransferId,
        request: AsyncShmUploadRequest,
    ) -> AsyncShmStep {
        self.reap();
        if self.device_lost {
            return AsyncShmStep::Failed(AsyncShmError::DeviceLost);
        }
        let device = &self.ctx.device;
        if let Some(step) = self
            .async_shm
            .try_stage_zero_copy(&request, |dmabuf| import_dmabuf_texture(device, dmabuf))
        {
            return step;
        }
        self.async_shm
            .begin_upload(transfer_id, request, |w, h, f| alloc_linear_shm_texture(device, w, h, f))
    }

    fn advance_async_shm_upload(
        &mut self,
        transfer_id: AsyncShmTransferId,
        event: AsyncShmEvent,
    ) -> AsyncShmStep {
        self.reap();
        self.async_shm
            .advance_upload(transfer_id, event, self.device_lost)
    }

    fn cancel_async_shm_upload(&mut self, transfer_id: AsyncShmTransferId) {
        self.async_shm.cancel_upload(transfer_id);
    }

    fn commit_async_shm_front(
        &mut self,
        key: ShmTextureKey,
        revision: u64,
        applied_damage: &[RectI],
        full_damage: bool,
    ) {
        if self.device_lost {
            return;
        }
        if let Some((texture, width, height, fourcc)) =
            self.async_shm
                .commit_front(key, revision, applied_damage, full_damage)
        {
            self.shm_textures
                .insert(key, CachedAmdShm { texture, revision, width, height, fourcc });
        }
    }

    fn cancel_all_async_shm(&mut self) {
        self.async_shm.cancel_all();
    }

    fn trim_caches(&mut self) {
        self.reap();
        self.ubo_pool.clear();
        self.ib_pool.clear();
        self.blur_scratch_pool.clear();
        self.blend_target_pool.clear();
        self.ctx.submitter.clear_syncobj_pool();
    }
}

fn wait_acquire_on_cpu(acquire: &AcquireSync) -> Result<(), RendererError> {
    match acquire {
        AcquireSync::None => Ok(()),
        AcquireSync::SyncFile(fd) => wait_sync_file_cpu(fd.as_fd()).map_err(|error| {
            log::warn!("amdgpu acquire CPU wait failed: {error}");
            RendererError::FenceWaitFailed
        }),
        AcquireSync::TimelinePoint { timeline, point } => {
            let deadline = monotonic_deadline_nsec(ACQUIRE_CPU_WAIT_TIMEOUT).map_err(|error| {
                log::warn!("amdgpu acquire clock read failed: {error}");
                RendererError::FenceWaitFailed
            })?;
            timeline
                .drm()
                .kms()
                .syncobj_timeline_wait(
                    &[timeline.handle()],
                    &[*point],
                    deadline,
                    crate::kms::SyncobjWaitFlags::WAIT_ALL
                        | crate::kms::SyncobjWaitFlags::WAIT_FOR_SUBMIT,
                )
                .map(|_| ())
                .map_err(|error| {
                    log::warn!("amdgpu acquire timeline wait failed: {error}");
                    RendererError::FenceWaitFailed
                })
        }
    }
}

fn allocate_blend_target(
    device: &Rc<AmdGpuDevice>,
    width: u32,
    height: u32,
) -> Result<BlendTarget, RendererError> {
    if width == 0 || height == 0 || width > GFX11_MAX_DIM || height > GFX11_MAX_DIM {
        return Err(RendererError::RenderFailed);
    }
    let stride_u64 = u64::from(width)
        .checked_mul(8)
        .ok_or(RendererError::RenderFailed)?
        .next_multiple_of(GFX11_LINEAR_ALIGN_BYTES);
    let stride_bytes = u32::try_from(stride_u64).map_err(|_| RendererError::RenderFailed)?;
    let size = u64::from(stride_bytes)
        .checked_mul(u64::from(height))
        .ok_or(RendererError::RenderFailed)?
        .max(4096);
    let bo = device
        .alloc_bo(BoDomain::Vram, VaZone::Main, size, GFX11_LINEAR_ALIGN_BYTES, false, false)
        .map_err(|e| {
            log::warn!("amdgpu blend target BO allocation failed: {e}");
            RendererError::RenderFailed
        })?;
    let va = bo.va().ok_or(RendererError::RenderFailed)?;
    let surface = LinearSurfaceDesc { va, width, height, stride_bytes };
    let cb_regs =
        build_cb_color0_linear(surface, LinearColorFormat::Abgr16161616F).map_err(|e| {
            log::warn!("amdgpu blend target CB descriptor failed: {e}");
            RendererError::RenderFailed
        })?;
    let img_rsrc =
        build_sq_img_rsrc_linear(surface, LinearTexFormat::Color(LinearColorFormat::Abgr16161616F))
            .map_err(|e| {
                log::warn!("amdgpu blend target SQ_IMG_RSRC failed: {e}");
                RendererError::RenderFailed
            })?;
    Ok(BlendTarget { bo: Rc::new(bo), surface, cb_regs, img_rsrc })
}

fn damage_to_scissors(
    damage: &DamageRegion,
    target_height: i32,
    presentation_transform: OutputPresentationTransform,
) -> Vec<ScissorRect> {
    damage
        .rects()
        .iter()
        .filter_map(|rect| framebuffer_rect(target_height, *rect, presentation_transform))
        .filter_map(amdgpu_scissor)
        .collect()
}

fn compute_clear_scissors(
    w: u32,
    h: u32,
    output_bounds: RectI,
    damage: &DamageRegion,
    preserve_contents: bool,
    presentation_transform: OutputPresentationTransform,
) -> Vec<ScissorRect> {
    let effective = crate::render::effective_frame_damage(damage, output_bounds, preserve_contents);
    if crate::render::should_full_clear(&effective, output_bounds, preserve_contents) {
        vec![ScissorRect { x: 0, y: 0, width: w, height: h }]
    } else {
        damage_to_scissors(&effective, h as i32, presentation_transform)
    }
}

/// Resolves per-pass damage and scissor rectangles for two-pass GPU supersampling.
fn supersample_pass_damage_and_scissors(
    frame: &RenderFrame<'_>,
    render_width: i32,
    render_height: i32,
    phys_width: i32,
    phys_height: i32,
) -> Option<(DamageRegion, Vec<ScissorRect>, Vec<ScissorRect>, bool)> {
    let full_bounds = RectI::new(0, 0, render_width, render_height)?;
    let _phys_bounds = RectI::new(0, 0, phys_width, phys_height)?;
    if let Some(ss_damage) = frame.supersample_damage.filter(|_| frame.preserve_contents) {
        let horiz_scissors = damage_to_scissors(
            &ss_damage.horiz_damage,
            render_height,
            frame.presentation_transform,
        );
        let phys_scissors =
            damage_to_scissors(&ss_damage.phys_damage, phys_height, frame.presentation_transform);
        Some((ss_damage.scene_damage.clone(), horiz_scissors, phys_scissors, true))
    } else {
        let horiz_scissors = vec![ScissorRect {
            x: 0,
            y: 0,
            width: phys_width as u32,
            height: render_height as u32,
        }];
        let phys_scissors = vec![ScissorRect {
            x: 0,
            y: 0,
            width: phys_width as u32,
            height: phys_height as u32,
        }];
        Some((DamageRegion::from_rect(full_bounds), horiz_scissors, phys_scissors, false))
    }
}

fn build_color_ps_uniforms(
    mask: &TextureMask,
    alpha: f32,
    color: Option<&ColorTransform>,
    yuv_size: [f32; 2],
    yuv_conversion: YuvConversion,
    chroma_img_rsrc: [u32; 8],
) -> ColorTexturePsUniforms {
    let mask_ubo = masked_texture_ps_uniforms(mask, alpha);
    let cu = color_uniforms(color);
    ColorTexturePsUniforms {
        outer_rect: mask_ubo.outer_rect,
        inner_rect: mask_ubo.inner_rect,
        radii_powers: mask_ubo.radii_powers,
        alpha_tonemap_peak_pad: [mask_ubo.params[0], cu.tonemap_dst_peak, 0.0, 0.0],
        clip_mode_pad: mask_ubo.clip_mode_pad,
        color_matrix: cu.matrix,
        tf_params: [
            cu.src_bt1886_lb_over_lw,
            cu.dst_bt1886_lb_over_lw,
            cu.src_power_exponent,
            cu.dst_power_exponent,
        ],
        tonemap_params: [
            cu.tonemap_max,
            cu.tonemap_dst_max,
            cu.tonemap_dst_min,
            cu.tonemap_dst_ref,
        ],
        tonemap_to_lms: cu.tonemap_to_lms,
        tonemap_from_lms: cu.tonemap_from_lms,
        yuv_size_site: [yuv_size[0], yuv_size[1], yuv_conversion.site[0], yuv_conversion.site[1]],
        yuv_rows: yuv_conversion.rows,
        chroma_img_rsrc,
    }
}

#[allow(clippy::too_many_arguments)]
fn prepare_and_emit_pass(
    ctx: &Basic3dContext,
    effect_shaders: &EffectShaders,
    color_shaders: &mut ColorShaderCache,
    pm4: &mut Pm4Builder,
    target_view: &TargetView,
    pass_frame: &RenderFrame<'_>,
    clear_scissors: &[ScissorRect],
    clear_color: [f32; 4],
    resources: &mut FrameResources,
    ubo_pool: &mut Vec<GpuBo>,
    blur_pool: &mut BlurScratchPool,
    skip_effects: bool,
) -> Result<(), RendererError> {
    let device_id = ctx.device.device_id();
    let w = target_view.surface.width;
    let h = target_view.surface.height;
    let w_i32 = w as i32;
    let h_i32 = h as i32;
    let Some(output_bounds) = RectI::new(0, 0, w_i32, h_i32) else {
        return Err(RendererError::RenderFailed);
    };
    let projection = output_projection(w as f32, h as f32, pass_frame.presentation_transform);
    let mut ops: Vec<RenderOp> = Vec::with_capacity(pass_frame.recipe.elements.len());

    for frame_elem in &pass_frame.recipe.elements {
        match frame_elem {
            FrameElement::Texture { element, .. } => {
                let Some(tex) = downcast_texture(element.texture.as_ref(), device_id) else {
                    continue;
                };
                let mut key = TexturePipelineKey::from_color(element.color.as_deref(), true);
                key.yuv_mode = tex.yuv_mode;
                if !tex.is_opaque_format {
                    key.alpha_mode = element.alpha_mode;
                }
                if !key.is_admitted() {
                    return Err(RendererError::RenderFailed);
                }

                let Some(item_bounds) =
                    RectI::new(element.x, element.y, element.width, element.height)
                else {
                    continue;
                };
                let elem_clipped = crate::render::clipped_element_damage(
                    pass_frame.damage,
                    Some(output_bounds),
                    item_bounds,
                    &element.damage,
                );
                if elem_clipped.is_empty() {
                    continue;
                }
                let scissors: Vec<ScissorRect> = elem_clipped
                    .rects()
                    .iter()
                    .filter_map(|rect| {
                        framebuffer_rect(h_i32, *rect, pass_frame.presentation_transform)
                    })
                    .filter_map(amdgpu_scissor)
                    .collect();
                if scissors.is_empty() {
                    continue;
                }

                let ubo = make_quad_uniforms(
                    element.x as f32,
                    element.y as f32,
                    element.width as f32,
                    element.height as f32,
                    projection,
                    element.tex_transform,
                );
                let quad_ubo_va = upload_quad_ubo_with_va(
                    &ctx.device,
                    &mut resources.ubo_arena,
                    ubo_pool,
                    &ubo,
                    "quad",
                )?;
                let alpha = effective_alpha(element.alpha, element.alpha_multiplier);

                if key.selects_current_shader() {
                    let ps_ubo_va = if element.mask != TextureMask::None {
                        let mask_ubo = masked_texture_ps_uniforms(&element.mask, alpha);
                        Some(upload_ubo_bytes_with_va(
                            &ctx.device,
                            &mut resources.ubo_arena,
                            ubo_pool,
                            &mask_ubo.to_le_bytes(),
                            "masked texture",
                        )?)
                    } else {
                        None
                    };
                    ops.push(RenderOp::Textured(PreparedTexturedDraw {
                        quad_ubo_va,
                        ps_ubo_va,
                        img_rsrc: tex.img_rsrc,
                        alpha,
                        scissors,
                    }));
                } else {
                    let color_key =
                        ColorShaderKey::from_pipeline_key(key, element.mask != TextureMask::None)
                            .map_err(|e| {
                            log::warn!("amdgpu invalid color shader key: {e}");
                            RendererError::RenderFailed
                        })?;
                    let shader = color_shaders.get_or_compile(color_key).map_err(|e| {
                        log::warn!("amdgpu color shader compile failed: {e}");
                        RendererError::RenderFailed
                    })?;
                    let yuv_conversion = element.yuv.unwrap_or_else(|| {
                        ColorRepresentation::default()
                            .yuv_conversion(tex.yuv_mode == YUV_BT709_LIMITED_10)
                    });
                    let ps_ubo = build_color_ps_uniforms(
                        &element.mask,
                        alpha,
                        element.color.as_deref(),
                        tex.yuv_size,
                        yuv_conversion,
                        tex.chroma_img_rsrc.unwrap_or([0; 8]),
                    );
                    let ps_ubo_va = upload_ubo_bytes_with_va(
                        &ctx.device,
                        &mut resources.ubo_arena,
                        ubo_pool,
                        &ps_ubo.to_le_bytes(),
                        "color texture",
                    )?;
                    ops.push(RenderOp::ColorTextured(PreparedColorTexturedDraw {
                        shader,
                        quad_ubo_va,
                        ps_ubo_va,
                        img_rsrc: tex.img_rsrc,
                        scissors,
                    }));
                }

                resources.record_texture(tex, element.explicit_sync);
            }
            FrameElement::Effect { .. } if skip_effects => {}
            FrameElement::Effect { element, .. } => {
                if let Some(op) = prepare_effect(
                    ctx,
                    target_view,
                    projection,
                    pass_frame,
                    element,
                    &mut resources.ubo_arena,
                    ubo_pool,
                    blur_pool,
                    &mut resources.blur_scratches,
                )? {
                    ops.push(op);
                }
            }
        }
    }

    emit_bind_color_target(pm4, &target_view.cb_regs, w, h);
    let attr_rsrc = ctx.attr_ring.buf_rsrc();

    if !clear_scissors.is_empty() {
        let clear_ubo_va = upload_quad_ubo_with_va(
            &ctx.device,
            &mut resources.ubo_arena,
            ubo_pool,
            &QuadVertexUniforms::fullscreen(),
            "clear",
        )?;

        emit_bind_shaders(pm4, &ctx.gs_no_param, &ctx.ps_solid_fp16);
        emit_blend_mode(pm4, BlendMode::None);
        emit_gs_user_data_ubo(pm4, &attr_rsrc, clear_ubo_va);
        emit_ps_user_data(
            pm4,
            0,
            &[
                clear_color[0].to_bits(),
                clear_color[1].to_bits(),
                clear_color[2].to_bits(),
                clear_color[3].to_bits(),
            ],
        );
        for &scissor in clear_scissors {
            emit_scissor(pm4, scissor);
            emit_draw_quad(pm4);
        }
    }

    if !ops.is_empty() {
        let samp_linear = build_sq_img_samp_2d(SamplerFilter::Linear);
        for op in &ops {
            match op {
                RenderOp::Textured(draw) => {
                    let ps = if draw.ps_ubo_va.is_some() {
                        &effect_shaders.ps_masked_tex
                    } else {
                        &ctx.ps_tex_fp16
                    };
                    emit_bind_shaders(pm4, &ctx.gs_1_param, ps);
                    emit_blend_mode(pm4, BlendMode::Premultiplied);
                    emit_gs_user_data_ubo(pm4, &attr_rsrc, draw.quad_ubo_va);
                    if let Some(ps_ubo_va) = draw.ps_ubo_va {
                        emit_ps_img_ubo_user_data(pm4, &draw.img_rsrc, &samp_linear, ps_ubo_va);
                    } else {
                        emit_ps_tex_user_data(pm4, &draw.img_rsrc, &samp_linear, draw.alpha, 0);
                    }
                    for &scissor in &draw.scissors {
                        emit_scissor(pm4, scissor);
                        emit_draw_quad(pm4);
                    }
                }
                RenderOp::ColorTextured(draw) => {
                    emit_bind_shaders(pm4, &ctx.gs_1_param, &draw.shader);
                    emit_blend_mode(pm4, BlendMode::Premultiplied);
                    emit_gs_user_data_ubo(pm4, &attr_rsrc, draw.quad_ubo_va);
                    emit_ps_img_ubo_user_data(pm4, &draw.img_rsrc, &samp_linear, draw.ps_ubo_va);
                    for &scissor in &draw.scissors {
                        emit_scissor(pm4, scissor);
                        emit_draw_quad(pm4);
                    }
                }
                RenderOp::Border(draw) => emit_solid_effect_draw(
                    pm4,
                    &ctx.gs_1_param,
                    &effect_shaders.ps_border,
                    &attr_rsrc,
                    draw,
                    BlendMode::Premultiplied,
                ),
                RenderOp::Shadow(draw) => emit_solid_effect_draw(
                    pm4,
                    &ctx.gs_1_param,
                    &effect_shaders.ps_shadow,
                    &attr_rsrc,
                    draw,
                    BlendMode::Premultiplied,
                ),
                RenderOp::Dim(draw) => emit_solid_effect_draw(
                    pm4,
                    &ctx.gs_1_param,
                    &effect_shaders.ps_dim,
                    &attr_rsrc,
                    draw,
                    BlendMode::Premultiplied,
                ),
                RenderOp::Cutout(draw) => emit_solid_effect_draw(
                    pm4,
                    &ctx.gs_1_param,
                    &effect_shaders.ps_dim,
                    &attr_rsrc,
                    draw,
                    BlendMode::DstOut,
                ),
                RenderOp::Blur(blur) => {
                    emit_blur_op(pm4, ctx, effect_shaders, target_view, blur);
                }
            }
        }
    }

    Ok(())
}

fn emit_solid_effect_draw(
    pm4: &mut Pm4Builder,
    gs: &GpuShader,
    ps: &GpuShader,
    attr_rsrc: &[u32; 4],
    draw: &PreparedEffectDraw,
    blend: BlendMode,
) {
    emit_bind_shaders(pm4, gs, ps);
    emit_blend_mode(pm4, blend);
    emit_gs_user_data_ubo(pm4, attr_rsrc, draw.quad_ubo_va);
    emit_ps_user_data(pm4, 0, &[draw.ps_ubo_va as u32, (draw.ps_ubo_va >> 32) as u32]);
    for &scissor in &draw.scissors {
        emit_scissor(pm4, scissor);
        emit_draw_quad(pm4);
    }
}

pub(super) fn framebuffer_rect(
    target_height: i32,
    rect: RectI,
    presentation: OutputPresentationTransform,
) -> Option<RectI> {
    RectI::new(
        rect.x,
        match presentation {
            OutputPresentationTransform::Normal => target_height - rect.y - rect.height,
            OutputPresentationTransform::FlipY => rect.y,
        },
        rect.width,
        rect.height,
    )
}

pub(super) fn amdgpu_scissor(rect: RectI) -> Option<ScissorRect> {
    if rect.width <= 0 || rect.height <= 0 || rect.x < 0 || rect.y < 0 {
        return None;
    }
    Some(ScissorRect {
        x: rect.x as u32,
        y: rect.y as u32,
        width: rect.width as u32,
        height: rect.height as u32,
    })
}

pub(super) fn mat3_columns(transform: Mat3) -> [[f32; 4]; 3] {
    let packed = transform.to_gl_array();
    [
        [packed[0], packed[1], packed[2], 0.0],
        [packed[3], packed[4], packed[5], 0.0],
        [packed[6], packed[7], packed[8], 0.0],
    ]
}

#[cfg(test)]
mod tests {
    use {
        super::{
            super::descriptors::{
                decode_amd_gfx11_modifier, encode_amd_gfx11_modifier, AmdGfx11TileMode,
                DecodedAmdModifier, DecodedDccModifier, AMD_FMT_MOD_DCC_BLOCK_128B,
                AMD_FMT_MOD_DCC_BLOCK_64B,
            },
            *,
        },
        crate::{
            color::{ColorTransform, TransferFunction},
            config::RoundingPower,
            drm::Modifier,
            region::DamageRegion,
            render::{
                amdgpu::open_test_navi31, AsyncShmDamage, BlurVisualStyle, EffectElement,
                FramePhase, OutputFrameRecipe, RoundedRing, TextureElement, TextureSource,
            },
            state::RootSurfaceClip,
            sync::AcquireSync,
        },
        std::time::Instant,
    };

    #[test]
    fn amdgpu_renderer_capabilities_api_and_all_formats_advertised() {
        let Some(dev) = open_test_navi31() else {
            return;
        };
        let mut renderer = AmdGpuRenderer::from_drm(&dev.fd()).expect("open AmdGpuRenderer");

        assert_eq!(renderer.api(), GraphicsApi::AmdGpu);
        assert!(format!("{renderer:?}").contains("AmdGpuRenderer"));

        let caps = renderer.capabilities().clone();
        assert!(caps.explicit_sync);
        assert!(caps.supports_gpu_supersample);
        let pipe_xor_bits = renderer.ctx.device.info().pipe_xor_bits;
        let packers = renderer.ctx.device.info().packers;
        let linear = Modifier::LINEAR.as_u64();
        let tile_order = if pipe_xor_bits > 4 {
            [AmdGfx11TileMode::Sw256KbRX, AmdGfx11TileMode::Sw64KbRX]
        } else {
            [AmdGfx11TileMode::Sw64KbRX, AmdGfx11TileMode::Sw256KbRX]
        };
        let enc = |tile, dcc| encode_amd_gfx11_modifier(tile, dcc, pipe_xor_bits, packers);
        let retile_128 = DecodedDccModifier {
            retile: true,
            pipe_aligned: true,
            independent_64b: false,
            independent_128b: true,
            max_compressed_block: AMD_FMT_MOD_DCC_BLOCK_128B,
        };
        let retile_64 = DecodedDccModifier {
            retile: true,
            pipe_aligned: true,
            independent_64b: true,
            independent_128b: true,
            max_compressed_block: AMD_FMT_MOD_DCC_BLOCK_64B,
        };
        let pipe_align_128 = DecodedDccModifier {
            retile: false,
            pipe_aligned: true,
            independent_64b: false,
            independent_128b: true,
            max_compressed_block: AMD_FMT_MOD_DCC_BLOCK_128B,
        };

        let sample_4bpp_mods: Vec<u64> = tile_order
            .into_iter()
            .flat_map(|tile| {
                [Some(retile_128), Some(retile_64), Some(pipe_align_128), None]
                    .into_iter()
                    .map(move |dcc| enc(tile, dcc))
            })
            .chain(std::iter::once(linear))
            .collect();
        let sample_fp16_mods: Vec<u64> = tile_order
            .into_iter()
            .map(|tile| enc(tile, None))
            .chain([enc(AmdGfx11TileMode::Sw64KbD, None), linear])
            .collect();
        let sample_yuv_mods: Vec<u64> = tile_order
            .into_iter()
            .map(|tile| enc(tile, None))
            .chain(std::iter::once(linear))
            .collect();
        let render_mods: Vec<u64> = tile_order
            .into_iter()
            .map(|tile| enc(tile, None))
            .chain(std::iter::once(linear))
            .collect();

        for entry in caps.sample_formats.iter().chain(caps.render_formats.iter()) {
            assert_eq!(
                entry.modifiers.last().copied(),
                Some(linear),
                "{:?} must end with Modifier::LINEAR",
                entry.fourcc
            );
            for &m in &entry.modifiers {
                assert!(
                    decode_amd_gfx11_modifier(m, pipe_xor_bits, packers).is_some(),
                    "advertised modifier {m:#x} for {:?} must decode cleanly",
                    entry.fourcc
                );
            }
        }
        for entry in &caps.render_formats {
            for &m in &entry.modifiers {
                assert!(
                    !matches!(
                        decode_amd_gfx11_modifier(m, pipe_xor_bits, packers),
                        Some(DecodedAmdModifier::Tiled { dcc: Some(_), .. })
                    ),
                    "render_formats {:?} must never advertise DCC ({m:#x})",
                    entry.fourcc
                );
            }
        }

        assert_eq!(
            caps.sample_formats,
            vec![
                FormatSupport {
                    fourcc: DrmFourcc::Argb8888,
                    modifiers: sample_4bpp_mods.clone()
                },
                FormatSupport {
                    fourcc: DrmFourcc::Xrgb8888,
                    modifiers: sample_4bpp_mods.clone()
                },
                FormatSupport {
                    fourcc: DrmFourcc::Abgr8888,
                    modifiers: sample_4bpp_mods.clone()
                },
                FormatSupport {
                    fourcc: DrmFourcc::Xbgr8888,
                    modifiers: sample_4bpp_mods.clone()
                },
                FormatSupport {
                    fourcc: DrmFourcc::Argb2101010,
                    modifiers: sample_4bpp_mods.clone()
                },
                FormatSupport {
                    fourcc: DrmFourcc::Xrgb2101010,
                    modifiers: sample_4bpp_mods.clone()
                },
                FormatSupport {
                    fourcc: DrmFourcc::Abgr2101010,
                    modifiers: sample_4bpp_mods.clone()
                },
                FormatSupport { fourcc: DrmFourcc::Xbgr2101010, modifiers: sample_4bpp_mods },
                FormatSupport {
                    fourcc: DrmFourcc::Abgr16161616f,
                    modifiers: sample_fp16_mods.clone()
                },
                FormatSupport {
                    fourcc: DrmFourcc::Xbgr16161616f,
                    modifiers: sample_fp16_mods
                },
                FormatSupport { fourcc: DrmFourcc::Nv12, modifiers: sample_yuv_mods.clone() },
                FormatSupport { fourcc: DrmFourcc::P010, modifiers: sample_yuv_mods },
            ]
        );
        assert_eq!(
            caps.render_formats,
            vec![
                FormatSupport { fourcc: DrmFourcc::Argb8888, modifiers: render_mods.clone() },
                FormatSupport { fourcc: DrmFourcc::Xrgb8888, modifiers: render_mods.clone() },
                FormatSupport {
                    fourcc: DrmFourcc::Xrgb2101010,
                    modifiers: render_mods.clone()
                },
                FormatSupport { fourcc: DrmFourcc::Xbgr2101010, modifiers: render_mods },
            ]
        );

        let captured = renderer
            .capture_transparent(&[], 4, 4, (4, 4), OutputPresentationTransform::FlipY)
            .expect("capture_transparent empty");
        assert!(matches!(
            renderer.capture_transparent(&[], 0, 4, (4, 4), OutputPresentationTransform::FlipY),
            Err(RendererError::RenderFailed)
        ));

        let mut target = renderer
            .create_offscreen_target(4, 4)
            .expect("offscreen target");
        let rect = RectI::new(0, 0, 4, 4).expect("rect");
        let damage = DamageRegion::from_rect(rect);

        let argb_tex = renderer
            .import_shm(ShmImage {
                bytes: &[0, 0, 0, 255],
                width: 1,
                height: 1,
                stride: 4,
                fourcc: DrmFourcc::Argb8888,
            })
            .expect("import ARGB8888 SHM");
        let xrgb_tex = renderer
            .import_shm(ShmImage {
                bytes: &[10, 20, 30, 0],
                width: 1,
                height: 1,
                stride: 4,
                fourcc: DrmFourcc::Xrgb8888,
            })
            .expect("import XRGB8888 SHM");

        let base_elem = |texture: Rc<dyn Texture>| TextureElement {
            source: TextureSource::Texture,
            texture,
            x: 0,
            y: 0,
            width: 4,
            height: 4,
            tex_transform: Mat3::identity(),
            damage: damage.clone(),
            blend: false,
            alpha: 255,
            alpha_multiplier: u32::MAX,
            color: None,
            alpha_mode: 0,
            yuv: None,
            mask: TextureMask::None,
            explicit_sync: false,
        };

        let mut render_recipe =
            |r: &mut AmdGpuRenderer, elements: Vec<FrameElement>, linear_blend| {
                let recipe = OutputFrameRecipe { elements };
                r.render(
                    &mut *target,
                    RenderFrame {
                        recipe: &recipe,
                        damage: &damage,
                        preserve_contents: false,
                        presentation_transform: OutputPresentationTransform::FlipY,
                        sync_mode: RenderSyncMode::BlockingFinishFallback,
                        clear_color: None,
                        blur_reference: None,
                        linear_blend,
                        supersample: None,
                        supersample_damage: None,
                    },
                )
            };

        // linear_blend -> succeeds in M5
        assert!(render_recipe(&mut renderer, Vec::new(), Some(TransferFunction::St2084Pq)).is_ok());

        // Effect (DimOverlay) -> succeeds
        let clip = RootSurfaceClip::new(rect, 0, RoundingPower::DEFAULT);
        assert!(render_recipe(
            &mut renderer,
            vec![FrameElement::Effect {
                phase: FramePhase::Overlay,
                element: EffectElement::DimOverlay { clip, alpha: 128 },
            }],
            None,
        )
        .is_ok());

        // Non-None TextureMask -> succeeds
        let mut masked = base_elem(Rc::clone(&argb_tex));
        masked.mask = TextureMask::RoundedClip { clip };
        assert!(render_recipe(
            &mut renderer,
            vec![FrameElement::Texture { phase: FramePhase::Content, element: masked }],
            None,
        )
        .is_ok());

        // capture_transparent with captured texture -> succeeds
        let captured_elem = base_elem(captured);
        assert!(render_recipe(
            &mut renderer,
            vec![FrameElement::Texture { phase: FramePhase::Content, element: captured_elem }],
            None,
        )
        .is_ok());

        // color -> succeeds in M5
        let mut colored = base_elem(Rc::clone(&argb_tex));
        colored.color = Some(Rc::new(ColorTransform::transfer(
            TransferFunction::CompoundPower24,
            TransferFunction::Gamma22,
        )));
        assert!(render_recipe(
            &mut renderer,
            vec![FrameElement::Texture { phase: FramePhase::Content, element: colored }],
            None,
        )
        .is_ok());

        // non-zero alpha_mode on ARGB8888 -> succeeds in M5
        let mut optical_alpha_mode = base_elem(Rc::clone(&argb_tex));
        optical_alpha_mode.alpha_mode = 1;
        assert!(render_recipe(
            &mut renderer,
            vec![FrameElement::Texture { phase: FramePhase::Content, element: optical_alpha_mode }],
            None,
        )
        .is_ok());

        // invalid alpha_mode (> ALPHA_STRAIGHT) -> RenderFailed
        let mut invalid_alpha_mode = base_elem(Rc::clone(&argb_tex));
        invalid_alpha_mode.alpha_mode = 3;
        assert!(matches!(
            render_recipe(
                &mut renderer,
                vec![FrameElement::Texture {
                    phase: FramePhase::Content,
                    element: invalid_alpha_mode,
                }],
                None,
            ),
            Err(RendererError::RenderFailed)
        ));

        // non-zero alpha_mode on opaque XRGB8888 -> allowed
        let mut opaque_alpha_mode = base_elem(xrgb_tex);
        opaque_alpha_mode.alpha_mode = 1;
        assert!(render_recipe(
            &mut renderer,
            vec![FrameElement::Texture { phase: FramePhase::Content, element: opaque_alpha_mode }],
            None,
        )
        .is_ok());
    }

    #[test]
    fn compute_clear_scissors_respects_disjoint_corners_and_preserve_contents() {
        let bounds = RectI::new(0, 0, 100, 100).expect("bounds");
        let corner_a = RectI::new(0, 0, 10, 10).expect("corner_a");
        let corner_b = RectI::new(90, 90, 10, 10).expect("corner_b");
        let mut disjoint = DamageRegion::from_rect(corner_a);
        disjoint.add_rect(corner_b);
        assert_eq!(disjoint.extents(), Some(bounds));

        let scissors = compute_clear_scissors(
            100,
            100,
            bounds,
            &disjoint,
            true,
            OutputPresentationTransform::FlipY,
        );
        assert_eq!(
            scissors,
            vec![
                ScissorRect { x: 0, y: 0, width: 10, height: 10 },
                ScissorRect { x: 90, y: 90, width: 10, height: 10 },
            ]
        );

        let left_half = RectI::new(0, 0, 50, 100).expect("left_half");
        let right_half = RectI::new(50, 0, 50, 100).expect("right_half");
        let mut full_halves = DamageRegion::from_rect(left_half);
        full_halves.add_rect(right_half);
        let scissors = compute_clear_scissors(
            100,
            100,
            bounds,
            &full_halves,
            true,
            OutputPresentationTransform::FlipY,
        );
        assert_eq!(scissors, vec![ScissorRect { x: 0, y: 0, width: 100, height: 100 }]);

        let partial = DamageRegion::from_rect(corner_a);
        let scissors = compute_clear_scissors(
            100,
            100,
            bounds,
            &partial,
            false,
            OutputPresentationTransform::FlipY,
        );
        assert_eq!(scissors, vec![ScissorRect { x: 0, y: 0, width: 100, height: 100 }]);
    }

    #[test]
    fn supersample_pass_damage_and_scissors_uses_partial_regions_and_skips_empty_or_unpreserved() {
        let recipe = OutputFrameRecipe::default();
        let accumulated = DamageRegion::from_rect(RectI::new(100, 100, 40, 40).unwrap());
        let ss_plan =
            crate::render::backend::supersample_damage_plan(&accumulated, (400, 200), (250, 125));
        let empty_damage = DamageRegion::new();

        // Preserved partial frame -> scissored horiz and phys passes.
        let partial_frame = RenderFrame {
            recipe: &recipe,
            damage: &empty_damage,
            preserve_contents: true,
            presentation_transform: OutputPresentationTransform::Normal,
            sync_mode: RenderSyncMode::BlockingFinishFallback,
            clear_color: None,
            blur_reference: None,
            linear_blend: None,
            supersample: None,
            supersample_damage: Some(&ss_plan),
        };
        let (scene_dmg, horiz_scissors, phys_scissors, partial) =
            supersample_pass_damage_and_scissors(&partial_frame, 400, 200, 250, 125).unwrap();
        assert!(partial);
        assert_eq!(scene_dmg, ss_plan.scene_damage);
        assert_eq!(horiz_scissors.len(), ss_plan.horiz_damage.rects().len());
        assert_eq!(phys_scissors.len(), ss_plan.phys_damage.rects().len());
        assert!(horiz_scissors[0].width < 250);
        assert!(phys_scissors[0].width < 250);
        assert!(phys_scissors[0].height < 125);

        // Empty supersample damage with preserve_contents = true -> empty scissor lists (skip draws).
        let empty_ss = crate::render::SupersampleDamagePlan {
            phys_damage: DamageRegion::new(),
            horiz_damage: DamageRegion::new(),
            scene_damage: DamageRegion::new(),
        };
        let empty_frame = RenderFrame { supersample_damage: Some(&empty_ss), ..partial_frame };
        let (scene_dmg, horiz_scissors, phys_scissors, partial) =
            supersample_pass_damage_and_scissors(&empty_frame, 400, 200, 250, 125).unwrap();
        assert!(partial);
        assert!(scene_dmg.is_empty());
        assert!(horiz_scissors.is_empty());
        assert!(phys_scissors.is_empty());

        // preserve_contents = false -> falls back to full bounds and single fullscreen scissor.
        let unpreserved_frame = RenderFrame {
            preserve_contents: false,
            supersample_damage: Some(&ss_plan),
            ..partial_frame
        };
        let (scene_dmg, horiz_scissors, phys_scissors, partial) =
            supersample_pass_damage_and_scissors(&unpreserved_frame, 400, 200, 250, 125).unwrap();
        assert!(!partial);
        assert_eq!(scene_dmg, DamageRegion::from_rect(RectI::new(0, 0, 400, 200).unwrap()));
        assert_eq!(horiz_scissors, vec![ScissorRect { x: 0, y: 0, width: 250, height: 200 }]);
        assert_eq!(phys_scissors, vec![ScissorRect { x: 0, y: 0, width: 250, height: 125 }]);
    }

    #[test]
    fn device_lost_latch_rejects_operations_and_abandons_pending_without_blocking() {
        let Some(dev) = open_test_navi31() else {
            return;
        };
        let mut renderer = AmdGpuRenderer::from_drm(&dev.fd()).expect("open AmdGpuRenderer");
        let unsignaled = SyncObj::new(&renderer.ctx.device, false).expect("unsignaled syncobj");
        renderer
            .pending_frames
            .push(PendingFrame::from_syncobj_for_test(unsignaled));

        let started = Instant::now();
        renderer.mark_device_lost("test loss");
        assert!(renderer.pending_frames.is_empty());

        let pixel = [0u8, 0, 0, 255];
        assert!(matches!(renderer.upload_rgba(&pixel, 1, 1), Err(RendererError::DeviceLost)));
        assert!(matches!(renderer.create_offscreen_target(4, 4), Err(RendererError::DeviceLost)));
        assert!(matches!(
            renderer.wait_acquire(&AcquireSync::None),
            Err(RendererError::DeviceLost)
        ));

        drop(renderer);
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn prepare_and_emit_pass_skips_effects_in_hdr_direct_pass() {
        let Some(dev) = open_test_navi31() else {
            return;
        };
        let mut renderer = AmdGpuRenderer::from_drm(&dev.fd()).expect("open AmdGpuRenderer");
        let target = renderer
            .create_offscreen_target(32, 32)
            .expect("offscreen target");
        let target_view =
            resolve_target(&*target, renderer.ctx.device.device_id(), RendererError::RenderFailed)
                .expect("resolve target");

        let outer = RectI::new(0, 0, 32, 32).expect("outer");
        let inner = RectI::new(4, 4, 24, 24).expect("inner");
        let ring = RoundedRing {
            outer: RootSurfaceClip::new(outer, 0, RoundingPower::DEFAULT),
            inner: RootSurfaceClip::new(inner, 0, RoundingPower::DEFAULT),
        };
        let recipe = OutputFrameRecipe {
            elements: vec![FrameElement::Effect {
                phase: FramePhase::UnderWindow,
                element: EffectElement::WindowBlurBackdrop {
                    ring,
                    style: BlurVisualStyle { radius: 2, passes: 1 },
                    alpha: u8::MAX,
                },
            }],
        };
        let damage = DamageRegion::from_rect(outer);
        let frame = RenderFrame {
            recipe: &recipe,
            damage: &damage,
            preserve_contents: false,
            presentation_transform: OutputPresentationTransform::FlipY,
            sync_mode: RenderSyncMode::BlockingFinishFallback,
            clear_color: None,
            blur_reference: None,
            linear_blend: None,
            supersample: None,
            supersample_damage: None,
        };

        let mut pm4_skip = Pm4Builder::new();
        let mut res_skip = FrameResources::with_capacity(recipe.elements.len());
        prepare_and_emit_pass(
            &renderer.ctx,
            &renderer.effect_shaders,
            &mut renderer.color_shaders,
            &mut pm4_skip,
            &target_view,
            &frame,
            &[],
            [0.0; 4],
            &mut res_skip,
            &mut renderer.ubo_pool,
            &mut renderer.blur_scratch_pool,
            true,
        )
        .expect("prepare_and_emit_pass with skip_effects=true");
        assert!(res_skip.blur_scratches.is_empty());
        assert!(res_skip.ubo_arena.is_empty());

        let mut pm4_keep = Pm4Builder::new();
        let mut res_keep = FrameResources::with_capacity(recipe.elements.len());
        prepare_and_emit_pass(
            &renderer.ctx,
            &renderer.effect_shaders,
            &mut renderer.color_shaders,
            &mut pm4_keep,
            &target_view,
            &frame,
            &[],
            [0.0; 4],
            &mut res_keep,
            &mut renderer.ubo_pool,
            &mut renderer.blur_scratch_pool,
            false,
        )
        .expect("prepare_and_emit_pass with skip_effects=false");
        assert!(!res_keep.blur_scratches.is_empty());
        assert!(!res_keep.ubo_arena.is_empty());
    }

    #[test]
    fn frame_resources_record_texture_skips_dmabuf_fds_on_explicit_sync() {
        assert!(!should_record_implicit_dmabuf_fds(true));
        assert!(should_record_implicit_dmabuf_fds(false));

        let Some(dev) = open_test_navi31() else {
            return;
        };
        let renderer = AmdGpuRenderer::from_drm(&dev.fd()).expect("open AmdGpuRenderer");
        let mut tex = upload_rgba_texture(&renderer.ctx.device, &[0, 0, 0, 255], 1, 1)
            .expect("upload rgba texture");
        let fd = OwnedFd::from(std::fs::File::open("/dev/null").expect("open /dev/null"));
        tex.dmabuf_fds = Rc::new(vec![fd]);

        let mut explicit_res = FrameResources::with_capacity(1);
        explicit_res.record_texture(&tex, true);
        assert_eq!(explicit_res.sampled_bos.len(), 1);
        assert!(explicit_res.sampled_dmabuf_fds.is_empty());

        let mut implicit_res = FrameResources::with_capacity(1);
        implicit_res.record_texture(&tex, false);
        assert_eq!(implicit_res.sampled_bos.len(), 1);
        assert_eq!(implicit_res.sampled_dmabuf_fds.len(), 1);
    }

    #[test]
    fn amdgpu_shm_cache_partial_inplace_fallback_and_invalidation() {
        let Some(dev) = open_test_navi31() else {
            return;
        };
        let mut renderer = AmdGpuRenderer::from_drm(&dev.fd()).expect("open AmdGpuRenderer");
        let key = ShmTextureKey::next();
        assert_eq!(renderer.cached_shm_revision(key), None);

        let mut bytes = vec![0u8; 4 * 4 * 4];
        for px in bytes.chunks_exact_mut(4) {
            px.copy_from_slice(&[10, 20, 30, 255]);
        }
        let tex1 = renderer
            .import_shm_cached(
                key,
                1,
                ShmImage {
                    bytes: &bytes,
                    width: 4,
                    height: 4,
                    stride: 16,
                    fourcc: DrmFourcc::Argb8888,
                },
                ShmUploadDamage::Full,
            )
            .expect("initial SHM upload");
        assert_eq!(renderer.cached_shm_revision(key), Some(1));

        // Drop external Rc so cache holds the unique strong reference -> in-place partial update reuses BO.
        drop(tex1);
        let ptr_before = Rc::as_ptr(&renderer.shm_textures.peek(&key).expect("cached").texture);
        let bo_handle_before = renderer
            .shm_textures
            .peek(&key)
            .expect("cached")
            .texture
            .bo
            .handle();
        // Damage pixel (1, 1) -> red
        bytes[(4 + 1) * 4..(4 + 1) * 4 + 4].copy_from_slice(&[0, 0, 255, 255]);
        let damage_rect = RectI::new(1, 1, 1, 1).unwrap();
        let tex2 = renderer
            .import_shm_cached(
                key,
                2,
                ShmImage {
                    bytes: &bytes,
                    width: 4,
                    height: 4,
                    stride: 16,
                    fourcc: DrmFourcc::Argb8888,
                },
                ShmUploadDamage::Partial(&[damage_rect]),
            )
            .expect("in-place partial SHM upload");
        assert_eq!(renderer.cached_shm_revision(key), Some(2));
        let cached_after = renderer.shm_textures.peek(&key).expect("cached");
        assert_eq!(
            ptr_before,
            Rc::as_ptr(&cached_after.texture),
            "in-place partial upload must reuse Rc<AmdGpuTexture>"
        );
        assert_eq!(
            bo_handle_before,
            cached_after.texture.bo.handle(),
            "in-place partial upload must reuse BO"
        );

        // While tex2 is held externally, Partial must allocate a fresh BO without racing.
        bytes[0..4].copy_from_slice(&[0, 255, 0, 255]);
        let damage_rect2 = RectI::new(0, 0, 1, 1).unwrap();
        let tex3 = renderer
            .import_shm_cached(
                key,
                3,
                ShmImage {
                    bytes: &bytes,
                    width: 4,
                    height: 4,
                    stride: 16,
                    fourcc: DrmFourcc::Argb8888,
                },
                ShmUploadDamage::Partial(&[damage_rect2]),
            )
            .expect("fallback SHM upload when held externally");
        assert_eq!(renderer.cached_shm_revision(key), Some(3));
        assert!(!Rc::ptr_eq(&tex2, &tex3), "held Rc must trigger fresh-BO fallback");
        drop(tex2);

        // ShmUploadDamage::None returns cached Rc even when held.
        let tex3_again = renderer
            .import_shm_cached(
                key,
                3,
                ShmImage {
                    bytes: &bytes,
                    width: 4,
                    height: 4,
                    stride: 16,
                    fourcc: DrmFourcc::Argb8888,
                },
                ShmUploadDamage::None,
            )
            .expect("no-damage SHM hit");
        assert!(Rc::ptr_eq(&tex3, &tex3_again));
        drop(tex3_again);
        drop(tex3);

        renderer.invalidate_shm(key);
        assert_eq!(renderer.cached_shm_revision(key), None);
    }

    #[test]
    fn amdgpu_pools_recycle_ubo_ib_blur_blend_targets_and_syncobjs() {
        let Some(dev) = open_test_navi31() else {
            return;
        };
        let mut renderer = AmdGpuRenderer::from_drm(&dev.fd()).expect("open AmdGpuRenderer");

        let translucent_tex = renderer
            .upload_rgba(&[64, 32, 128, 128], 1, 1)
            .expect("upload translucent RGBA");

        // 1. Two differently-sized HDR linear_blend targets back-to-back with non-empty blend_damage.
        let mut target_a = renderer
            .create_offscreen_target(16, 16)
            .expect("offscreen target 16x16");
        let mut target_b = renderer
            .create_offscreen_target(32, 24)
            .expect("offscreen target 32x24");
        let rect_a = RectI::new(0, 0, 16, 16).unwrap();
        let rect_b = RectI::new(0, 0, 32, 24).unwrap();
        let damage_a = DamageRegion::from_rect(rect_a);
        let damage_b = DamageRegion::from_rect(rect_b);

        let make_translucent_recipe = |w: i32, h: i32, dmg: &DamageRegion| OutputFrameRecipe {
            elements: vec![FrameElement::Texture {
                phase: FramePhase::Content,
                element: TextureElement {
                    source: TextureSource::Texture,
                    texture: Rc::clone(&translucent_tex),
                    x: 0,
                    y: 0,
                    width: w,
                    height: h,
                    tex_transform: Mat3::identity(),
                    damage: dmg.clone(),
                    blend: true,
                    alpha: 128,
                    alpha_multiplier: u32::MAX,
                    color: None,
                    alpha_mode: 0,
                    yuv: None,
                    mask: TextureMask::None,
                    explicit_sync: false,
                },
            }],
        };

        let recipe_a = make_translucent_recipe(16, 16, &damage_a);
        let recipe_b = make_translucent_recipe(32, 24, &damage_b);

        renderer
            .render(
                &mut *target_a,
                RenderFrame {
                    recipe: &recipe_a,
                    damage: &damage_a,
                    preserve_contents: false,
                    presentation_transform: OutputPresentationTransform::FlipY,
                    sync_mode: RenderSyncMode::BlockingFinishFallback,
                    clear_color: None,
                    blur_reference: None,
                    linear_blend: Some(TransferFunction::Gamma22),
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .expect("render HDR 16x16 frame 1");
        assert_eq!(renderer.blend_target_pool.len(), 1);

        let mut pixels_a1 = vec![0u8; 16 * 16 * 4];
        renderer
            .readback(&*target_a, rect_a, 16 * 4, &mut pixels_a1)
            .expect("readback HDR 16x16 frame 1");

        renderer
            .render(
                &mut *target_b,
                RenderFrame {
                    recipe: &recipe_b,
                    damage: &damage_b,
                    preserve_contents: false,
                    presentation_transform: OutputPresentationTransform::FlipY,
                    sync_mode: RenderSyncMode::BlockingFinishFallback,
                    clear_color: None,
                    blur_reference: None,
                    linear_blend: Some(TransferFunction::Gamma22),
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .expect("render HDR 32x24 frame 1");
        assert_eq!(renderer.blend_target_pool.len(), 2);

        // Repeat both outputs — pool stays at 2 entries with zero resize thrashing.
        renderer
            .render(
                &mut *target_a,
                RenderFrame {
                    recipe: &recipe_a,
                    damage: &damage_a,
                    preserve_contents: false,
                    presentation_transform: OutputPresentationTransform::FlipY,
                    sync_mode: RenderSyncMode::BlockingFinishFallback,
                    clear_color: None,
                    blur_reference: None,
                    linear_blend: Some(TransferFunction::Gamma22),
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .expect("render HDR 16x16 frame 2");
        assert_eq!(renderer.blend_target_pool.len(), 2);

        let mut pixels_a2 = vec![0u8; 16 * 16 * 4];
        renderer
            .readback(&*target_a, rect_a, 16 * 4, &mut pixels_a2)
            .expect("readback HDR 16x16 frame 2");
        assert_eq!(pixels_a1, pixels_a2);

        renderer
            .render(
                &mut *target_b,
                RenderFrame {
                    recipe: &recipe_b,
                    damage: &damage_b,
                    preserve_contents: false,
                    presentation_transform: OutputPresentationTransform::FlipY,
                    sync_mode: RenderSyncMode::BlockingFinishFallback,
                    clear_color: None,
                    blur_reference: None,
                    linear_blend: Some(TransferFunction::Gamma22),
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .expect("render HDR 32x24 frame 2");
        assert_eq!(renderer.blend_target_pool.len(), 2);

        // 2. Textured quads + window blur across 2 explicit-sync frames, verifying pool reuse & identical pixels.
        let mut blur_target = renderer
            .create_offscreen_target(32, 32)
            .expect("offscreen target 32x32");
        let full_rect = RectI::new(0, 0, 32, 32).unwrap();
        let full_damage = DamageRegion::from_rect(full_rect);
        let bg_tex = renderer
            .upload_rgba(&[20, 80, 160, 255], 1, 1)
            .expect("upload opaque bg RGBA");
        let blur_ring = RoundedRing {
            outer: RootSurfaceClip::new(
                RectI::new(4, 4, 24, 24).unwrap(),
                4,
                RoundingPower::DEFAULT,
            ),
            inner: RootSurfaceClip::new(
                RectI::new(8, 8, 16, 16).unwrap(),
                2,
                RoundingPower::DEFAULT,
            ),
        };
        let blur_recipe = OutputFrameRecipe {
            elements: vec![
                FrameElement::Texture {
                    phase: FramePhase::UnderWindow,
                    element: TextureElement {
                        source: TextureSource::Texture,
                        texture: Rc::clone(&bg_tex),
                        x: 0,
                        y: 0,
                        width: 32,
                        height: 32,
                        tex_transform: Mat3::identity(),
                        damage: full_damage.clone(),
                        blend: false,
                        alpha: 255,
                        alpha_multiplier: u32::MAX,
                        color: None,
                        alpha_mode: 0,
                        yuv: None,
                        mask: TextureMask::None,
                        explicit_sync: false,
                    },
                },
                FrameElement::Effect {
                    phase: FramePhase::UnderWindow,
                    element: EffectElement::WindowBlurBackdrop {
                        ring: blur_ring,
                        style: BlurVisualStyle { radius: 2, passes: 1 },
                        alpha: 255,
                    },
                },
            ],
        };

        let completion1 = renderer
            .render(
                &mut *blur_target,
                RenderFrame {
                    recipe: &blur_recipe,
                    damage: &full_damage,
                    preserve_contents: false,
                    presentation_transform: OutputPresentationTransform::FlipY,
                    sync_mode: RenderSyncMode::ExplicitInFence,
                    clear_color: None,
                    blur_reference: None,
                    linear_blend: None,
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .expect("render blur frame 1");
        if let Some(fence) = completion1.in_fence_fd {
            renderer.wait_fence(fence).expect("wait blur frame 1 fence");
            renderer.reap();
        }
        assert!(renderer.pending_frames.is_empty());

        let ubo_len_1 = renderer.ubo_pool.len();
        let ib_len_1 = renderer.ib_pool.len();
        let blur_len_1 = renderer.blur_scratch_pool.len();
        let syncobj_len_1 = renderer.ctx.submitter.free_syncobjs_len();
        assert!(ubo_len_1 >= 1, "ubo_pool must be populated after reap");
        assert!(ib_len_1 >= 1, "ib_pool must be populated after reap");
        assert_eq!(blur_len_1, 1, "blur_scratch_pool must hold 1 pyramid");
        assert!(syncobj_len_1 >= 1, "free_syncobjs must be populated after reap");

        let mut blur_px_1 = vec![0u8; 32 * 32 * 4];
        renderer
            .readback(&*blur_target, full_rect, 32 * 4, &mut blur_px_1)
            .expect("readback blur frame 1");

        let ubo_len_before_2 = renderer.ubo_pool.len();
        let ib_len_before_2 = renderer.ib_pool.len();
        let blur_len_before_2 = renderer.blur_scratch_pool.len();
        let syncobj_len_before_2 = renderer.ctx.submitter.free_syncobjs_len();

        let completion2 = renderer
            .render(
                &mut *blur_target,
                RenderFrame {
                    recipe: &blur_recipe,
                    damage: &full_damage,
                    preserve_contents: false,
                    presentation_transform: OutputPresentationTransform::FlipY,
                    sync_mode: RenderSyncMode::ExplicitInFence,
                    clear_color: None,
                    blur_reference: None,
                    linear_blend: None,
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .expect("render blur frame 2");
        if let Some(fence) = completion2.in_fence_fd {
            renderer.wait_fence(fence).expect("wait blur frame 2 fence");
            renderer.reap();
        }
        assert!(renderer.pending_frames.is_empty());

        assert_eq!(renderer.ubo_pool.len(), ubo_len_before_2);
        assert_eq!(renderer.ib_pool.len(), ib_len_before_2);
        assert_eq!(renderer.blur_scratch_pool.len(), blur_len_before_2);
        assert_eq!(renderer.ctx.submitter.free_syncobjs_len(), syncobj_len_before_2);

        let mut blur_px_2 = vec![0u8; 32 * 32 * 4];
        renderer
            .readback(&*blur_target, full_rect, 32 * 4, &mut blur_px_2)
            .expect("readback blur frame 2");
        assert_eq!(blur_px_1, blur_px_2);
    }

    fn wait_cpu_worker_completion(
        worker: &crate::cpu_worker::CpuWorker,
    ) -> crate::cpu_worker::CpuJobCompletion {
        let fd = worker.eventfd_raw();
        loop {
            let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            let rc = unsafe { libc::poll(&mut pfd, 1, 5000) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                panic!("poll(eventfd) failed: {err}");
            }
            assert_eq!(rc, 1, "timed out waiting for CpuWorker eventfd");
            let mut buf = [0u8; 8];
            let _ = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if let Some(completion) = worker.drain_completions().into_iter().next() {
                return completion;
            }
        }
    }

    #[test]
    fn amdgpu_async_shm_roundtrip_if_gpu_available() {
        let Some(dev) = open_test_navi31() else {
            return;
        };
        let mut renderer = AmdGpuRenderer::from_drm(&dev.fd()).expect("open AmdGpuRenderer");
        assert!(renderer.supports_async_shm());

        let worker = crate::cpu_worker::CpuWorker::new(1).expect("CpuWorker");
        let key = ShmTextureKey::next();
        assert_eq!(renderer.cached_shm_revision(key), None);

        let width = 4usize;
        let height = 4usize;
        let stride = width * 4;
        let mut bytes = vec![0u8; stride * height];
        for y in 0..height {
            for x in 0..width {
                let off = y * stride + x * 4;
                // Distinct opaque BGRA pixels (Argb8888 little-endian).
                bytes[off..off + 4].copy_from_slice(&[
                    (x * 40 + 10) as u8,
                    (y * 50 + 20) as u8,
                    ((x + y) * 30 + 30) as u8,
                    255,
                ]);
            }
        }

        let run_async_upload = |renderer: &mut AmdGpuRenderer,
                                transfer_id: AsyncShmTransferId,
                                revision: u64,
                                pixels: &[u8],
                                damage: AsyncShmDamage,
                                applied_damage: &[RectI],
                                full_damage: bool| {
            let shm_buf = crate::wayland_objects::wl_shm_pool::shared_memory_from_bytes(pixels);
            let req = AsyncShmUploadRequest {
                key,
                tag: 1,
                desc: crate::buffer_content::ShmReadDesc {
                    backing: shm_buf.read_backing(0, pixels.len()),
                    width,
                    height,
                    stride,
                    bpp: 4,
                },
                fourcc: DrmFourcc::Argb8888,
                damage,
                udmabuf: None,
            };
            let mut step = renderer.begin_async_shm_upload(transfer_id, req);
            loop {
                match step {
                    AsyncShmStep::Ready => break,
                    AsyncShmStep::Pending(pending) => {
                        assert!(
                            !(pending.sync_file.is_some() && pending.cpu_job.is_some()),
                            "AMDGPU stages sync_file before cpu_job"
                        );
                        if let Some(sync_fd) = pending.sync_file {
                            let ok = renderer.wait_fence(sync_fd).is_ok();
                            step = renderer.advance_async_shm_upload(
                                transfer_id,
                                AsyncShmEvent::SyncFileReady { ok },
                            );
                        } else if let Some(job) = pending.cpu_job {
                            let handle = worker.submit(job);
                            let completion = wait_cpu_worker_completion(&worker);
                            assert_eq!(completion.id, handle.id());
                            step = renderer.advance_async_shm_upload(
                                transfer_id,
                                AsyncShmEvent::CpuJobDone(completion.outcome),
                            );
                        } else {
                            panic!("Pending with neither sync_file nor cpu_job");
                        }
                    }
                    AsyncShmStep::Waiting => panic!("AMDGPU never returns Waiting"),
                    AsyncShmStep::Failed(err) => panic!("async SHM upload failed: {err:?}"),
                }
            }
            renderer.commit_async_shm_front(key, revision, applied_damage, full_damage);
        };

        // Commit 1: full upload -> revision 1.
        run_async_upload(
            &mut renderer,
            AsyncShmTransferId(1),
            1,
            &bytes,
            AsyncShmDamage::Full,
            &[],
            true,
        );
        assert_eq!(renderer.cached_shm_revision(key), Some(1));

        // Cache hit via ShmUploadDamage::None returns front without re-uploading.
        let tex1 = renderer
            .import_shm_cached(
                key,
                1,
                ShmImage {
                    bytes: &bytes,
                    width: width as i32,
                    height: height as i32,
                    stride,
                    fourcc: DrmFourcc::Argb8888,
                },
                ShmUploadDamage::None,
            )
            .expect("cached_shm hit at rev 1");

        // Render tex1 with ExplicitInFence (records last_gfx_use on T1) and verify pixels.
        let mut target = renderer
            .create_offscreen_target(width as i32, height as i32)
            .expect("offscreen target");
        let full_rect = RectI::new(0, 0, width as i32, height as i32).unwrap();
        let full_damage = DamageRegion::from_rect(full_rect);
        let recipe = OutputFrameRecipe {
            elements: vec![FrameElement::Texture {
                phase: FramePhase::Content,
                element: TextureElement {
                    source: TextureSource::Texture,
                    texture: Rc::clone(&tex1),
                    x: 0,
                    y: 0,
                    width: width as i32,
                    height: height as i32,
                    tex_transform: Mat3::identity(),
                    damage: full_damage.clone(),
                    blend: false,
                    alpha: 255,
                    alpha_multiplier: u32::MAX,
                    color: None,
                    alpha_mode: 0,
                    yuv: None,
                    mask: TextureMask::None,
                    explicit_sync: true,
                },
            }],
        };
        let comp = renderer
            .render(
                &mut *target,
                RenderFrame {
                    recipe: &recipe,
                    damage: &full_damage,
                    preserve_contents: false,
                    presentation_transform: OutputPresentationTransform::FlipY,
                    sync_mode: RenderSyncMode::ExplicitInFence,
                    clear_color: None,
                    blur_reference: None,
                    linear_blend: None,
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .expect("render async SHM texture");
        drop(tex1);

        let mut readback_px = vec![0u8; bytes.len()];
        renderer
            .readback(&*target, full_rect, stride, &mut readback_px)
            .expect("readback async SHM frame 1");
        assert_eq!(readback_px, bytes);
        if let Some(fence) = comp.in_fence_fd {
            renderer.wait_fence(fence).expect("wait render fence");
            renderer.reap();
        }

        // Commit 2 (partial D2 -> T2) + Commit 3 (partial D3 -> T1) exercise double-buffer flip
        // and coherent damage accumulation across both BOs.
        let d2 = RectI::new(1, 1, 2, 2).unwrap();
        for y in 1..3 {
            for x in 1..3 {
                let off = y * stride + x * 4;
                bytes[off..off + 4].copy_from_slice(&[0, 255, 0, 255]);
            }
        }
        run_async_upload(
            &mut renderer,
            AsyncShmTransferId(2),
            2,
            &bytes,
            AsyncShmDamage::Partial(vec![d2]),
            &[d2],
            false,
        );
        assert_eq!(renderer.cached_shm_revision(key), Some(2));

        let d3 = RectI::new(0, 0, 1, 1).unwrap();
        bytes[0..4].copy_from_slice(&[255, 0, 0, 255]);
        run_async_upload(
            &mut renderer,
            AsyncShmTransferId(3),
            3,
            &bytes,
            AsyncShmDamage::Partial(vec![d3]),
            &[d3],
            false,
        );
        assert_eq!(renderer.cached_shm_revision(key), Some(3));

        let tex3 = renderer
            .import_shm_cached(
                key,
                3,
                ShmImage {
                    bytes: &bytes,
                    width: width as i32,
                    height: height as i32,
                    stride,
                    fourcc: DrmFourcc::Argb8888,
                },
                ShmUploadDamage::None,
            )
            .expect("cached_shm hit at rev 3");
        let recipe3 = OutputFrameRecipe {
            elements: vec![FrameElement::Texture {
                phase: FramePhase::Content,
                element: TextureElement {
                    source: TextureSource::Texture,
                    texture: Rc::clone(&tex3),
                    x: 0,
                    y: 0,
                    width: width as i32,
                    height: height as i32,
                    tex_transform: Mat3::identity(),
                    damage: full_damage.clone(),
                    blend: false,
                    alpha: 255,
                    alpha_multiplier: u32::MAX,
                    color: None,
                    alpha_mode: 0,
                    yuv: None,
                    mask: TextureMask::None,
                    explicit_sync: true,
                },
            }],
        };
        renderer
            .render(
                &mut *target,
                RenderFrame {
                    recipe: &recipe3,
                    damage: &full_damage,
                    preserve_contents: false,
                    presentation_transform: OutputPresentationTransform::FlipY,
                    sync_mode: RenderSyncMode::BlockingFinishFallback,
                    clear_color: None,
                    blur_reference: None,
                    linear_blend: None,
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .expect("render rev 3");
        drop(tex3);

        let mut readback_px3 = vec![0u8; bytes.len()];
        renderer
            .readback(&*target, full_rect, stride, &mut readback_px3)
            .expect("readback async SHM frame 3");
        assert_eq!(readback_px3, bytes, "commit 3 must include both D2 and D3 damage");

        // invalidate_shm clears both shm_textures and async_shm double-buffered slots.
        renderer.invalidate_shm(key);
        assert_eq!(renderer.cached_shm_revision(key), None);
        assert!(renderer.async_shm.surfaces.peek(&key).is_none());
    }

    fn make_sealed_shm_buffer(
        offset: usize,
        width: usize,
        height: usize,
        stride: usize,
        pixels: &[u8],
    ) -> Rc<crate::buffer_content::BufferContent> {
        use std::os::fd::FromRawFd;

        let page_size = crate::udmabuf::host_page_size();
        let mem_len = (offset + stride * height)
            .next_multiple_of(page_size)
            .max(page_size * 2);
        let name = std::ffi::CString::new("amdgpu-udmabuf-test").unwrap();
        let raw_fd = unsafe {
            libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING)
        };
        assert!(raw_fd >= 0);
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        assert_eq!(unsafe { libc::ftruncate(fd.as_raw_fd(), mem_len as libc::off_t) }, 0);
        let mut written = 0;
        while written < pixels.len() {
            let n = unsafe {
                libc::pwrite(
                    fd.as_raw_fd(),
                    pixels[written..].as_ptr().cast(),
                    pixels.len() - written,
                    (offset + written) as libc::off_t,
                )
            };
            assert!(n > 0);
            written += n as usize;
        }
        assert_eq!(
            unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) },
            0
        );
        let mem = crate::wayland_objects::wl_shm_pool::SharedMemory::try_mmap_fd(
            std::sync::Arc::new(fd),
            mem_len,
        )
        .unwrap();
        crate::buffer_content::BufferContent::new_shm(
            offset as i32,
            width as i32,
            height as i32,
            stride as i32,
            crate::drm::ARGB8888,
            mem,
        )
        .unwrap()
    }

    #[test]
    fn amdgpu_udmabuf_zero_copy_roundtrip_if_available() {
        let Some(dev) = open_test_navi31() else {
            return;
        };
        let mut renderer = AmdGpuRenderer::from_drm(&dev.fd()).expect("open AmdGpuRenderer");

        let holder = crate::udmabuf::UdmabufHolder::new();
        let width = 64usize;
        let height = 4usize;
        let stride = width * 4; // 256-byte aligned for GFX11 linear import
        let sub_offset = 256usize;
        let mut pixels = vec![0u8; stride * height];
        for y in 0..height {
            for x in 0..width {
                let off = y * stride + x * 4;
                pixels[off..off + 4].copy_from_slice(&[
                    ((x * 3 + 11) & 0xff) as u8,
                    ((y * 47 + 23) & 0xff) as u8,
                    (((x + y) * 19 + 5) & 0xff) as u8,
                    255,
                ]);
            }
        }
        let content = make_sealed_shm_buffer(sub_offset, width, height, stride, &pixels);
        let Some(udmabuf) = content.shm_udmabuf(&holder) else {
            eprintln!("skipping /dev/udmabuf AMDGPU live test: /dev/udmabuf unavailable");
            return;
        };

        let key = ShmTextureKey::next();
        let req = AsyncShmUploadRequest {
            key,
            tag: 1,
            desc: content.shm_read_backing().expect("shm_read_backing"),
            fourcc: DrmFourcc::Argb8888,
            damage: AsyncShmDamage::Full,
            udmabuf: Some(udmabuf.clone()),
        };

        let step = renderer.begin_async_shm_upload(AsyncShmTransferId(1), req);
        assert!(
            matches!(step, AsyncShmStep::Ready),
            "expected immediate Ready for 256-byte aligned udmabuf, got {step:?}"
        );
        assert!(!udmabuf.zero_copy_rejected.get());

        renderer.commit_async_shm_front(key, 1, &[], true);
        assert_eq!(renderer.cached_shm_revision(key), Some(1));
        assert!(renderer.async_shm.surfaces.peek(&key).is_none());

        let tex = renderer
            .import_shm_cached(
                key,
                1,
                ShmImage {
                    bytes: &pixels,
                    width: width as i32,
                    height: height as i32,
                    stride,
                    fourcc: DrmFourcc::Argb8888,
                },
                ShmUploadDamage::None,
            )
            .expect("cached_shm hit at rev 1");

        let mut target = renderer
            .create_offscreen_target(width as i32, height as i32)
            .expect("offscreen target");
        let full_rect = RectI::new(0, 0, width as i32, height as i32).unwrap();
        let full_damage = DamageRegion::from_rect(full_rect);
        let recipe = OutputFrameRecipe {
            elements: vec![FrameElement::Texture {
                phase: FramePhase::Content,
                element: TextureElement {
                    source: TextureSource::Texture,
                    texture: Rc::clone(&tex),
                    x: 0,
                    y: 0,
                    width: width as i32,
                    height: height as i32,
                    tex_transform: Mat3::identity(),
                    damage: full_damage.clone(),
                    blend: false,
                    alpha: 255,
                    alpha_multiplier: u32::MAX,
                    color: None,
                    alpha_mode: 0,
                    yuv: None,
                    mask: TextureMask::None,
                    explicit_sync: true,
                },
            }],
        };
        let comp = renderer
            .render(
                &mut *target,
                RenderFrame {
                    recipe: &recipe,
                    damage: &full_damage,
                    preserve_contents: false,
                    presentation_transform: OutputPresentationTransform::FlipY,
                    sync_mode: RenderSyncMode::ExplicitInFence,
                    clear_color: None,
                    blur_reference: None,
                    linear_blend: None,
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .expect("render zero-copy udmabuf texture");
        drop(tex);
        if let Some(fence) = comp.in_fence_fd {
            renderer
                .wait_fence(fence)
                .expect("wait zero-copy render fence");
            renderer.reap();
        }

        let mut readback_px = vec![0u8; pixels.len()];
        renderer
            .readback(&*target, full_rect, stride, &mut readback_px)
            .expect("readback zero-copy udmabuf");
        assert_eq!(readback_px, pixels);

        // Partial update via import_shm_cached must not attempt in-place write on a foreign BO.
        let d_partial = RectI::new(0, 0, 4, 4).unwrap();
        let tex_fallback_sync = renderer
            .import_shm_cached(
                key,
                2,
                ShmImage {
                    bytes: &pixels,
                    width: width as i32,
                    height: height as i32,
                    stride,
                    fourcc: DrmFourcc::Argb8888,
                },
                ShmUploadDamage::Partial(&[d_partial]),
            )
            .expect("partial import_shm_cached after foreign zero-copy");
        drop(tex_fallback_sync);

        // Unaligned stride (16 bytes) must set zero_copy_rejected and fall back to CpuWorker.
        let worker = crate::cpu_worker::CpuWorker::new(1).expect("CpuWorker");
        let small_w = 4usize;
        let small_h = 4usize;
        let small_stride = small_w * 4;
        let mut small_px = vec![0u8; small_stride * small_h];
        for (i, chunk) in small_px.chunks_exact_mut(4).enumerate() {
            chunk.copy_from_slice(&[(i * 13) as u8, 200, 40, 255]);
        }
        let unaligned_content =
            make_sealed_shm_buffer(0, small_w, small_h, small_stride, &small_px);
        let unaligned_udmabuf = unaligned_content
            .shm_udmabuf(&holder)
            .expect("udmabuf for unaligned stride");
        assert!(!unaligned_udmabuf.zero_copy_rejected.get());

        let unaligned_req = AsyncShmUploadRequest {
            key,
            tag: 2,
            desc: unaligned_content
                .shm_read_backing()
                .expect("shm_read_backing"),
            fourcc: DrmFourcc::Argb8888,
            damage: AsyncShmDamage::Full,
            udmabuf: Some(unaligned_udmabuf.clone()),
        };
        let mut step = renderer.begin_async_shm_upload(AsyncShmTransferId(2), unaligned_req);
        assert!(
            matches!(step, AsyncShmStep::Pending(_)),
            "expected CpuWorker Pending fallback for unaligned stride, got {step:?}"
        );
        assert!(unaligned_udmabuf.zero_copy_rejected.get());

        loop {
            match step {
                AsyncShmStep::Ready => break,
                AsyncShmStep::Pending(pending) => {
                    if let Some(sync_fd) = pending.sync_file {
                        let ok = renderer.wait_fence(sync_fd).is_ok();
                        step = renderer.advance_async_shm_upload(
                            AsyncShmTransferId(2),
                            AsyncShmEvent::SyncFileReady { ok },
                        );
                    } else if let Some(job) = pending.cpu_job {
                        let handle = worker.submit(job);
                        let completion = wait_cpu_worker_completion(&worker);
                        assert_eq!(completion.id, handle.id());
                        step = renderer.advance_async_shm_upload(
                            AsyncShmTransferId(2),
                            AsyncShmEvent::CpuJobDone(completion.outcome),
                        );
                    } else {
                        panic!("Pending with neither sync_file nor cpu_job");
                    }
                }
                AsyncShmStep::Waiting => panic!("AMDGPU never returns Waiting"),
                AsyncShmStep::Failed(err) => panic!("fallback upload failed: {err:?}"),
            }
        }
        renderer.commit_async_shm_front(key, 3, &[], true);
        assert_eq!(renderer.cached_shm_revision(key), Some(3));

        let tex_unaligned = renderer
            .import_shm_cached(
                key,
                3,
                ShmImage {
                    bytes: &small_px,
                    width: small_w as i32,
                    height: small_h as i32,
                    stride: small_stride,
                    fourcc: DrmFourcc::Argb8888,
                },
                ShmUploadDamage::None,
            )
            .expect("cached_shm hit at rev 3");
        let mut small_target = renderer
            .create_offscreen_target(small_w as i32, small_h as i32)
            .expect("small offscreen target");
        let small_rect = RectI::new(0, 0, small_w as i32, small_h as i32).unwrap();
        let small_damage = DamageRegion::from_rect(small_rect);
        let small_recipe = OutputFrameRecipe {
            elements: vec![FrameElement::Texture {
                phase: FramePhase::Content,
                element: TextureElement {
                    source: TextureSource::Texture,
                    texture: Rc::clone(&tex_unaligned),
                    x: 0,
                    y: 0,
                    width: small_w as i32,
                    height: small_h as i32,
                    tex_transform: Mat3::identity(),
                    damage: small_damage.clone(),
                    blend: false,
                    alpha: 255,
                    alpha_multiplier: u32::MAX,
                    color: None,
                    alpha_mode: 0,
                    yuv: None,
                    mask: TextureMask::None,
                    explicit_sync: true,
                },
            }],
        };
        renderer
            .render(
                &mut *small_target,
                RenderFrame {
                    recipe: &small_recipe,
                    damage: &small_damage,
                    preserve_contents: false,
                    presentation_transform: OutputPresentationTransform::FlipY,
                    sync_mode: RenderSyncMode::BlockingFinishFallback,
                    clear_color: None,
                    blur_reference: None,
                    linear_blend: None,
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .expect("render fallback unaligned texture");
        drop(tex_unaligned);

        let mut small_readback = vec![0u8; small_px.len()];
        renderer
            .readback(&*small_target, small_rect, small_stride, &mut small_readback)
            .expect("readback fallback unaligned texture");
        assert_eq!(small_readback, small_px);
    }
}
