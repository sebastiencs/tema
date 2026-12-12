//! Linear GFX1100 `AmdGpuRenderer` implementing [`crate::render::Renderer`].

use std::{
    any::Any,
    collections::{HashMap, HashSet},
    fmt,
    os::fd::{AsFd, AsRawFd, OwnedFd, RawFd},
    rc::{Rc, Weak},
    time::Duration,
};

use drm::{buffer::DrmFourcc, control::Device as DrmControlDevice};

use crate::{
    dmabuf::{DmaBuf, DmaBufId, DMA_BUF_SYNC_READ, DMA_BUF_SYNC_WRITE},
    drm::Modifier,
    region::{DamageRegion, RectI},
    render::{
        effective_alpha, FormatSupport, FrameElement, GraphicsApi, OffscreenTarget,
        OutputFrameRecipe, RenderCompletion, RenderFrame, RenderSyncMode, RenderTarget, Renderer,
        RendererCapabilities, RendererError, ShmImage, Texture, TextureMask,
    },
    sync::{wait_sync_file_cpu, AcquireSync},
    transform::{output_projection, Mat3, OutputPresentationTransform},
};

use super::{
    descriptors::{
        build_cb_color0_linear, build_sq_img_rsrc_linear, build_sq_img_samp_2d, LinearColorFormat,
        LinearSurfaceDesc, LinearTexFormat, SamplerFilter, GFX11_LINEAR_ALIGN_BYTES,
    },
    device::AmdGpuDevice,
    effects::{
        emit_blur_op, emit_gs_user_data_ubo, emit_ps_img_ubo_user_data, emit_ps_tex_user_data,
        make_quad_uniforms, masked_texture_ps_uniforms, prepare_effect, upload_quad_ubo_with_va,
        upload_ubo_bytes_with_va, PreparedEffectDraw, PreparedTexturedDraw, RenderOp,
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
        attach_implicit_fence, create_offscreen_target, downcast_texture,
        export_implicit_read_waits, import_dmabuf_output_target, import_dmabuf_texture,
        import_shm_texture, resolve_target, upload_rgba_texture, AmdGpuTexture,
    },
    shaders_basic::{Basic3dContext, QuadVertexUniforms},
    shaders_effects::EffectShaders,
    submit::{PendingFrame, SubmitRequest},
    sync::SyncObj,
    va::VaZone,
};

const DROP_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const SYNC_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const ACQUIRE_CPU_WAIT_TIMEOUT: Duration = Duration::from_secs(1);

pub struct AmdGpuRenderer {
    // Field order matters for Drop! `pending_frames` drops BEFORE `ctx` and `effect_shaders` (and we also drain in Drop::drop).
    pending_frames: Vec<PendingFrame>,
    pending_acquires: Vec<SyncObj>,
    dmabuf_textures: HashMap<DmaBufId, Weak<dyn Texture>>,
    capabilities: RendererCapabilities,
    implicit_sync_supported: bool,
    ctx: Basic3dContext,
    effect_shaders: EffectShaders,
}

impl Drop for AmdGpuRenderer {
    fn drop(&mut self) {
        for frame in self.pending_frames.drain(..) {
            if let Err(e) = frame.wait_cpu(DROP_WAIT_TIMEOUT) {
                log::warn!("amdgpu renderer drop wait failed: {e}");
            }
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
        let linear = vec![Modifier::LINEAR.as_u64()];
        let format_list = |fourccs: &[DrmFourcc]| -> Vec<FormatSupport> {
            fourccs
                .iter()
                .map(|&fourcc| FormatSupport { fourcc, modifiers: linear.clone() })
                .collect()
        };
        let capabilities = RendererCapabilities {
            sample_formats: format_list(&[
                DrmFourcc::Argb8888,
                DrmFourcc::Xrgb8888,
                DrmFourcc::Argb2101010,
                DrmFourcc::Xrgb2101010,
                DrmFourcc::Abgr2101010,
                DrmFourcc::Xbgr2101010,
                DrmFourcc::Abgr16161616f,
                DrmFourcc::Xbgr16161616f,
            ]),
            render_formats: format_list(&[
                DrmFourcc::Argb8888,
                DrmFourcc::Xrgb8888,
                DrmFourcc::Xrgb2101010,
                DrmFourcc::Xbgr2101010,
            ]),
            explicit_sync: true,
        };

        Ok(Self {
            pending_frames: Vec::new(),
            pending_acquires: Vec::new(),
            dmabuf_textures: HashMap::new(),
            capabilities,
            implicit_sync_supported: true,
            ctx,
            effect_shaders,
        })
    }

    fn reap(&mut self) {
        self.pending_frames.retain(|frame| !frame.is_signaled());
    }

    fn submit_pm4_with_sync(
        &mut self,
        pm4: &mut Pm4Builder,
        foreign_read_bos: &[u32],
        foreign_write_bos: &[u32],
        wait_syncobjs: &[u32],
        retained: Box<dyn Any>,
        err: RendererError,
    ) -> Result<PendingFrame, RendererError> {
        if pm4.is_empty() {
            return Err(err);
        }
        pm4.pad_to_dwords(8);

        let byte_len = pm4.len().checked_mul(4).ok_or_else(|| err.clone())? as u64;
        let mut ib_bo = self
            .ctx
            .device
            .alloc_bo(BoDomain::GttWriteCombined, VaZone::Main, byte_len.max(4096), 32, true, true)
            .map_err(|e| {
                log::warn!("amdgpu IB BO allocation failed: {e}");
                err.clone()
            })?;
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
        self.ctx
            .submitter
            .submit(&request, Box::new((ib_bo, retained)))
            .map_err(|e| {
                log::warn!("amdgpu queue submission failed: {e}");
                err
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
        self.reap();
        self.dmabuf_textures
            .retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = self.dmabuf_textures.get(&source.id).and_then(Weak::upgrade) {
            return Ok(existing);
        }
        let tex = import_dmabuf_texture(&self.ctx.device, source)?;
        let tex: Rc<dyn Texture> = Rc::new(tex);
        self.dmabuf_textures.insert(source.id, Rc::downgrade(&tex));
        Ok(tex)
    }

    fn import_shm(&mut self, image: ShmImage<'_>) -> Result<Rc<dyn Texture>, RendererError> {
        self.reap();
        import_shm_texture(&self.ctx.device, image).map(|tex| Rc::new(tex) as Rc<dyn Texture>)
    }

    fn upload_rgba(
        &mut self,
        pixels: &[u8],
        width: i32,
        height: i32,
    ) -> Result<Rc<dyn Texture>, RendererError> {
        self.reap();
        upload_rgba_texture(&self.ctx.device, pixels, width, height)
            .map(|tex| Rc::new(tex) as Rc<dyn Texture>)
    }

    fn import_output_target(
        &mut self,
        source: &DmaBuf,
    ) -> Result<Box<dyn RenderTarget>, RendererError> {
        self.reap();
        import_dmabuf_output_target(&self.ctx.device, source)
            .map(|target| Box::new(target) as Box<dyn RenderTarget>)
    }

    fn create_offscreen_target(
        &mut self,
        width: i32,
        height: i32,
    ) -> Result<Box<dyn OffscreenTarget>, RendererError> {
        self.reap();
        create_offscreen_target(&self.ctx.device, width, height)
            .map(|target| Box::new(target) as Box<dyn OffscreenTarget>)
    }

    fn render(
        &mut self,
        target: &mut dyn RenderTarget,
        frame: RenderFrame<'_>,
    ) -> Result<RenderCompletion, RendererError> {
        self.reap();
        // Drain pending acquires immediately so an early error never leaves stale acquires blocking a later frame.
        let mut wait_objs = std::mem::take(&mut self.pending_acquires);

        let target_view =
            resolve_target(target, self.ctx.device.device_id(), RendererError::RenderFailed)?;
        let w = target_view.surface.width;
        let h = target_view.surface.height;
        let w_i32 = w as i32;
        let h_i32 = h as i32;
        let Some(output_bounds) = RectI::new(0, 0, w_i32, h_i32) else {
            return Err(RendererError::RenderFailed);
        };

        if frame.linear_blend.is_some() {
            return Err(RendererError::NotImplemented("amdgpu linear_blend"));
        }

        let device_id = self.ctx.device.device_id();
        let mut resolved_textures: Vec<Option<&AmdGpuTexture>> =
            Vec::with_capacity(frame.recipe.elements.len());
        for frame_elem in &frame.recipe.elements {
            match frame_elem {
                FrameElement::Texture { element, .. } => {
                    if element.color.is_some() {
                        return Err(RendererError::NotImplemented("amdgpu color transform"));
                    }
                    if element.yuv.is_some() {
                        return Err(RendererError::NotImplemented("amdgpu yuv"));
                    }
                    let tex = downcast_texture(element.texture.as_ref(), device_id);
                    if let Some(tex) = tex {
                        if !tex.is_opaque_format && element.alpha_mode != 0 {
                            return Err(RendererError::NotImplemented("amdgpu alpha_mode"));
                        }
                    }
                    resolved_textures.push(tex);
                }
                FrameElement::Effect { .. } => resolved_textures.push(None),
            }
        }

        let mut clear_clipped = frame.damage.clone();
        clear_clipped.intersect_rect(output_bounds);
        let clear_scissors: Vec<ScissorRect> =
            if !frame.preserve_contents || clear_clipped.extents() == Some(output_bounds) {
                vec![ScissorRect { x: 0, y: 0, width: w, height: h }]
            } else {
                clear_clipped
                    .rects()
                    .iter()
                    .filter_map(|rect| framebuffer_rect(h_i32, *rect, frame.presentation_transform))
                    .filter_map(amdgpu_scissor)
                    .collect()
            };
        let clear_color = frame.clear_color.unwrap_or(target_view.default_clear_color);

        let projection = output_projection(w as f32, h as f32, frame.presentation_transform);
        let mut ubo_bos: Vec<GpuBo> = Vec::with_capacity(frame.recipe.elements.len() + 1);
        let mut scratch_bos: Vec<GpuBo> = Vec::new();
        let mut ops: Vec<RenderOp> = Vec::with_capacity(frame.recipe.elements.len());
        let mut sampled_bos: Vec<Rc<GpuBo>> = Vec::with_capacity(frame.recipe.elements.len());
        let mut foreign_read_bos: Vec<u32> = Vec::new();
        let mut sampled_fd_refs: Vec<&OwnedFd> = Vec::new();
        let mut seen_raw_fds: HashSet<RawFd> = HashSet::new();

        for (frame_elem, resolved_tex) in frame.recipe.elements.iter().zip(resolved_textures) {
            match frame_elem {
                FrameElement::Texture { element, .. } => {
                    let Some(tex) = resolved_tex else {
                        continue;
                    };
                    let Some(item_bounds) =
                        RectI::new(element.x, element.y, element.width, element.height)
                    else {
                        continue;
                    };
                    let mut elem_clipped = frame.damage.clone();
                    elem_clipped.intersect_rect(output_bounds);
                    elem_clipped.intersect_rect(item_bounds);
                    elem_clipped.intersect_rect(element.damage.extents().unwrap_or(item_bounds));
                    if elem_clipped.is_empty() {
                        continue;
                    }
                    let scissors: Vec<ScissorRect> = elem_clipped
                        .rects()
                        .iter()
                        .filter_map(|rect| {
                            framebuffer_rect(h_i32, *rect, frame.presentation_transform)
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
                    let quad_ubo_va =
                        upload_quad_ubo_with_va(&self.ctx, &ubo, &mut ubo_bos, "quad")?;
                    let alpha = effective_alpha(element.alpha, element.alpha_multiplier);
                    let ps_ubo_va = if element.mask != TextureMask::None {
                        let mask_ubo = masked_texture_ps_uniforms(&element.mask, alpha);
                        Some(upload_ubo_bytes_with_va(
                            &self.ctx,
                            &mask_ubo.to_le_bytes(),
                            &mut ubo_bos,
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

                    sampled_bos.push(Rc::clone(&tex.bo));
                    if tex.bo.is_foreign() {
                        foreign_read_bos.push(tex.bo.handle());
                    }
                    for fd in tex.dmabuf_fds.iter() {
                        if seen_raw_fds.insert(fd.as_raw_fd()) {
                            sampled_fd_refs.push(fd);
                        }
                    }
                }
                FrameElement::Effect { element, .. } => {
                    if let Some(op) = prepare_effect(
                        &self.ctx,
                        &target_view,
                        projection,
                        &frame,
                        element,
                        &mut ubo_bos,
                        &mut scratch_bos,
                    )? {
                        ops.push(op);
                    }
                }
            }
        }

        let mut pm4 = Pm4Builder::new();
        emit_3d_preamble(&mut pm4, &self.ctx.attr_ring);
        emit_bind_color_target(&mut pm4, &target_view.cb_regs, w, h);

        let attr_rsrc = self.ctx.attr_ring.buf_rsrc();

        if !clear_scissors.is_empty() {
            let clear_ubo_bo = self
                .ctx
                .upload_quad_ubo(&QuadVertexUniforms::fullscreen())
                .map_err(|e| {
                    log::warn!("amdgpu clear UBO upload failed: {e}");
                    RendererError::RenderFailed
                })?;
            let clear_ubo_va = clear_ubo_bo.va().ok_or(RendererError::RenderFailed)?;
            ubo_bos.push(clear_ubo_bo);

            emit_bind_shaders(&mut pm4, &self.ctx.gs_no_param, &self.ctx.ps_solid_fp16);
            emit_blend_mode(&mut pm4, BlendMode::None);
            emit_gs_user_data_ubo(&mut pm4, &attr_rsrc, clear_ubo_va);
            emit_ps_user_data(
                &mut pm4,
                0,
                &[
                    clear_color[0].to_bits(),
                    clear_color[1].to_bits(),
                    clear_color[2].to_bits(),
                    clear_color[3].to_bits(),
                ],
            );
            for scissor in clear_scissors {
                emit_scissor(&mut pm4, scissor);
                emit_draw_quad(&mut pm4);
            }
        }

        if !ops.is_empty() {
            let samp_linear = build_sq_img_samp_2d(SamplerFilter::Linear);
            for op in &ops {
                match op {
                    RenderOp::Textured(draw) => {
                        let ps = if draw.ps_ubo_va.is_some() {
                            &self.effect_shaders.ps_masked_tex
                        } else {
                            &self.ctx.ps_tex_fp16
                        };
                        emit_bind_shaders(&mut pm4, &self.ctx.gs_1_param, ps);
                        emit_blend_mode(&mut pm4, BlendMode::Premultiplied);
                        emit_gs_user_data_ubo(&mut pm4, &attr_rsrc, draw.quad_ubo_va);
                        if let Some(ps_ubo_va) = draw.ps_ubo_va {
                            emit_ps_img_ubo_user_data(
                                &mut pm4,
                                &draw.img_rsrc,
                                &samp_linear,
                                ps_ubo_va,
                            );
                        } else {
                            emit_ps_tex_user_data(
                                &mut pm4,
                                &draw.img_rsrc,
                                &samp_linear,
                                draw.alpha,
                                0,
                            );
                        }
                        for &scissor in &draw.scissors {
                            emit_scissor(&mut pm4, scissor);
                            emit_draw_quad(&mut pm4);
                        }
                    }
                    RenderOp::Border(draw) => emit_solid_effect_draw(
                        &mut pm4,
                        &self.ctx.gs_1_param,
                        &self.effect_shaders.ps_border,
                        &attr_rsrc,
                        draw,
                    ),
                    RenderOp::Shadow(draw) => emit_solid_effect_draw(
                        &mut pm4,
                        &self.ctx.gs_1_param,
                        &self.effect_shaders.ps_shadow,
                        &attr_rsrc,
                        draw,
                    ),
                    RenderOp::Dim(draw) => emit_solid_effect_draw(
                        &mut pm4,
                        &self.ctx.gs_1_param,
                        &self.effect_shaders.ps_dim,
                        &attr_rsrc,
                        draw,
                    ),
                    RenderOp::Blur(blur) => {
                        emit_blur_op(&mut pm4, &self.ctx, &self.effect_shaders, &target_view, blur);
                    }
                }
            }
        }

        pm4.pws_cb_flush_and_wait(false, false);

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
            &foreign_read_bos,
            foreign_write_bos,
            &wait_handles,
            Box::new((ubo_bos, scratch_bos, sampled_bos, target_view.bo, wait_objs)),
            RendererError::RenderFailed,
        )?;

        match frame.sync_mode {
            RenderSyncMode::BlockingFinishFallback => {
                pending.wait_cpu(SYNC_WAIT_TIMEOUT).map_err(|e| {
                    log::warn!("amdgpu blocking finish wait failed: {e}");
                    RendererError::RenderFailed
                })?;
                Ok(RenderCompletion::blocking_fallback())
            }
            RenderSyncMode::ExplicitInFence => match pending.export_sync_file() {
                Ok(sync_fd) => {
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
                    log::warn!("amdgpu explicit sync-file export failed ({err}); falling back to blocking wait");
                    pending.wait_cpu(SYNC_WAIT_TIMEOUT).map_err(|e| {
                        log::warn!("amdgpu explicit fallback wait failed: {e}");
                        RendererError::RenderFailed
                    })?;
                    Ok(RenderCompletion::blocking_fallback())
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
        self.reap();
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

        let sample_fmt = match target_view.format {
            LinearColorFormat::Argb8888 | LinearColorFormat::Xrgb8888 => {
                LinearColorFormat::Argb8888
            }
            LinearColorFormat::Xrgb2101010 => LinearColorFormat::Xrgb2101010,
            LinearColorFormat::Xbgr2101010 => LinearColorFormat::Xbgr2101010,
            other => other,
        };
        let src_img_rsrc =
            build_sq_img_rsrc_linear(target_view.surface, LinearTexFormat::Color(sample_fmt))
                .map_err(|_| RendererError::ReadbackFailed)?;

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
        let ubo_bo = self.ctx.upload_quad_ubo(&ubo).map_err(|e| {
            log::warn!("amdgpu readback UBO upload failed: {e}");
            RendererError::ReadbackFailed
        })?;
        let ubo_va = ubo_bo.va().ok_or(RendererError::ReadbackFailed)?;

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
            Box::new((ubo_bo, Rc::clone(&target_view.bo), wait_objs)),
            RendererError::ReadbackFailed,
        )?;
        pending_frame.wait_cpu(SYNC_WAIT_TIMEOUT).map_err(|e| {
            log::warn!("amdgpu readback wait failed: {e}");
            RendererError::ReadbackFailed
        })?;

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
        self.reap();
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
            },
        )?;
        let img_rsrc = build_sq_img_rsrc_linear(
            target.surface,
            LinearTexFormat::Color(LinearColorFormat::Argb8888),
        )
        .map_err(|_| RendererError::RenderFailed)?;
        Ok(Rc::new(AmdGpuTexture {
            device_id: self.ctx.device.device_id(),
            bo: target.bo,
            chroma_bo: None,
            surface: target.surface,
            format: LinearColorFormat::Argb8888,
            img_rsrc,
            chroma_img_rsrc: None,
            is_opaque_format: false,
            yuv_mode: 0,
            yuv_size: [0.0, 0.0],
            dmabuf_fds: Rc::new(Vec::new()),
        }))
    }

    fn wait_acquire(&mut self, acquire: &AcquireSync) -> Result<(), RendererError> {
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
        wait_sync_file_cpu(fence.as_fd()).map_err(|error| {
            log::warn!("amdgpu fence wait failed: {error}");
            RendererError::FenceWaitFailed
        })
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
                .syncobj_timeline_wait(&[timeline.handle()], &[*point], deadline, true, true, false)
                .map(|_| ())
                .map_err(|error| {
                    log::warn!("amdgpu acquire timeline wait failed: {error}");
                    RendererError::FenceWaitFailed
                })
        }
    }
}

fn emit_solid_effect_draw(
    pm4: &mut Pm4Builder,
    gs: &GpuShader,
    ps: &GpuShader,
    attr_rsrc: &[u32; 4],
    draw: &PreparedEffectDraw,
) {
    emit_bind_shaders(pm4, gs, ps);
    emit_blend_mode(pm4, BlendMode::Premultiplied);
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
        super::*,
        crate::{
            color::{ColorTransform, TransferFunction, YuvConversion},
            config::RoundingPower,
            region::DamageRegion,
            render::{
                amdgpu::open_test_navi31, EffectElement, FramePhase, OutputFrameRecipe,
                TextureElement, TextureSource,
            },
            state::RootSurfaceClip,
        },
    };

    #[test]
    fn amdgpu_renderer_capabilities_api_and_not_implemented_guards() {
        let Some(dev) = open_test_navi31() else {
            return;
        };
        let mut renderer = AmdGpuRenderer::from_drm(&dev.fd()).expect("open AmdGpuRenderer");

        assert_eq!(renderer.api(), GraphicsApi::AmdGpu);
        assert!(format!("{renderer:?}").contains("AmdGpuRenderer"));

        let caps = renderer.capabilities().clone();
        assert!(caps.explicit_sync);
        let linear = vec![Modifier::LINEAR.as_u64()];
        assert_eq!(
            caps.sample_formats,
            vec![
                FormatSupport { fourcc: DrmFourcc::Argb8888, modifiers: linear.clone() },
                FormatSupport { fourcc: DrmFourcc::Xrgb8888, modifiers: linear.clone() },
                FormatSupport { fourcc: DrmFourcc::Argb2101010, modifiers: linear.clone() },
                FormatSupport { fourcc: DrmFourcc::Xrgb2101010, modifiers: linear.clone() },
                FormatSupport { fourcc: DrmFourcc::Abgr2101010, modifiers: linear.clone() },
                FormatSupport { fourcc: DrmFourcc::Xbgr2101010, modifiers: linear.clone() },
                FormatSupport { fourcc: DrmFourcc::Abgr16161616f, modifiers: linear.clone() },
                FormatSupport { fourcc: DrmFourcc::Xbgr16161616f, modifiers: linear.clone() },
            ]
        );
        assert_eq!(
            caps.render_formats,
            vec![
                FormatSupport { fourcc: DrmFourcc::Argb8888, modifiers: linear.clone() },
                FormatSupport { fourcc: DrmFourcc::Xrgb8888, modifiers: linear.clone() },
                FormatSupport { fourcc: DrmFourcc::Xrgb2101010, modifiers: linear.clone() },
                FormatSupport { fourcc: DrmFourcc::Xbgr2101010, modifiers: linear },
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
                    },
                )
            };

        // linear_blend -> NotImplemented
        assert!(matches!(
            render_recipe(&mut renderer, Vec::new(), Some(TransferFunction::St2084Pq)),
            Err(RendererError::NotImplemented(_))
        ));

        // Effect (DimOverlay) -> succeeds in M4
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

        // Non-None TextureMask -> succeeds in M4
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

        // color -> NotImplemented
        let mut colored = base_elem(Rc::clone(&argb_tex));
        colored.color = Some(Rc::new(ColorTransform::transfer(
            TransferFunction::CompoundPower24,
            TransferFunction::Gamma22,
        )));
        assert!(matches!(
            render_recipe(
                &mut renderer,
                vec![FrameElement::Texture { phase: FramePhase::Content, element: colored }],
                None,
            ),
            Err(RendererError::NotImplemented(_))
        ));

        // yuv -> NotImplemented
        let mut yuv_elem = base_elem(Rc::clone(&argb_tex));
        yuv_elem.yuv = Some(YuvConversion { rows: [[1.0, 0.0, 0.0, 0.0]; 3], site: [0.0, 0.0] });
        assert!(matches!(
            render_recipe(
                &mut renderer,
                vec![FrameElement::Texture { phase: FramePhase::Content, element: yuv_elem }],
                None,
            ),
            Err(RendererError::NotImplemented(_))
        ));

        // non-zero alpha_mode on ARGB8888 -> NotImplemented
        let mut bad_alpha_mode = base_elem(Rc::clone(&argb_tex));
        bad_alpha_mode.alpha_mode = 1;
        assert!(matches!(
            render_recipe(
                &mut renderer,
                vec![FrameElement::Texture { phase: FramePhase::Content, element: bad_alpha_mode }],
                None,
            ),
            Err(RendererError::NotImplemented(_))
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
}
