use std::{
    any::Any,
    os::fd::{AsFd, OwnedFd},
    rc::Rc,
};

use khronos_types::{egl, gl};

use crate::{
    dmabuf::{DmaBuf, DmaBufId},
    drm::{client_format, output_format, FormatKind},
    gbm::GbmDevice,
    kms::DrmFourcc,
    region::RectI,
    render::{
        BoundedLruCache, FormatSupport, FrameElement, GraphicsApi, OffscreenTarget,
        RenderCompletion, RenderFrame, RenderTarget, Renderer, RendererCapabilities, RendererError,
        ShmImage, ShmTextureKey, ShmUploadDamage, Texture, MAX_DMABUF_CACHE_ENTRIES,
        MAX_SHM_CACHE_ENTRIES,
    },
    sync::AcquireSync,
    transform::OutputPresentationTransform,
};

use super::{
    context::EglContext,
    import::GlTexture,
    offscreen::{OffscreenColorTarget, TextureBufferFormat},
    pipeline::GlesDraw,
    resources::{EglFrameBuffer, LinearBlendSlot},
};

#[derive(Debug)]
struct CachedGlShm {
    texture: Rc<GlTexture>,
    revision: u64,
    width: i32,
    height: i32,
    fourcc: DrmFourcc,
}

/// GLES renderer for one DRM device. The context is ES 3 when the driver allows it.
#[derive(Debug)]
pub struct GlesRenderer {
    // Declared BEFORE `context` so strong cached GlTextures drop while `context.is_alive()`!
    dmabuf_textures: BoundedLruCache<DmaBufId, Rc<dyn Texture>>,
    shm_textures: BoundedLruCache<ShmTextureKey, CachedGlShm>,
    context: EglContext,
    capabilities: RendererCapabilities,
}

impl GlesRenderer {
    pub fn new(context: EglContext) -> Self {
        let capabilities = capabilities_from(&context);
        Self {
            dmabuf_textures: BoundedLruCache::new(MAX_DMABUF_CACHE_ENTRIES),
            shm_textures: BoundedLruCache::new(MAX_SHM_CACHE_ENTRIES),
            context,
            capabilities,
        }
    }

    pub fn from_gbm(gbm: &GbmDevice) -> Result<Self, String> {
        let egl = super::loader::ensure_initialized_egl()?;
        Ok(Self::new(EglContext::make(&egl, gbm)?))
    }

    #[cfg(test)]
    pub(super) fn context(&self) -> &EglContext {
        &self.context
    }

    fn draw(&self, width: i32, height: i32) -> GlesDraw<'_> {
        GlesDraw {
            context: self.context.handle(),
            programs: &self.context.programs,
            device_id: self.context.device_id(),
            width,
            height,
            linear_blend: None,
            blur_format: TextureBufferFormat::Rgba8,
            skip_effects: false,
        }
    }

    fn clear_caches(&mut self) {
        self.dmabuf_textures.clear();
        self.shm_textures.clear();
        self.context.programs.clear_blur_targets();
    }

    fn check_and_bind(&mut self, fallback: RendererError) -> Result<(), RendererError> {
        if self.context.handle().is_lost() {
            self.clear_caches();
            return Err(RendererError::DeviceLost);
        }
        if let Err(error) = self.context.bind() {
            if self.context.handle().is_lost() || matches!(error, egl::Error::ContextLost) {
                self.clear_caches();
                return Err(RendererError::DeviceLost);
            }
            log::warn!("gles context bind failed: {error:?}");
            return Err(fallback);
        }
        Ok(())
    }

    fn clear_cache_on_device_lost<T>(
        &mut self,
        result: Result<T, RendererError>,
    ) -> Result<T, RendererError> {
        if matches!(result, Err(RendererError::DeviceLost)) {
            self.clear_caches();
        }
        result
    }
}

fn capabilities_from(context: &EglContext) -> RendererCapabilities {
    let mut fourccs: Vec<_> = context.opengl_formats.keys().copied().collect();
    fourccs.sort_by_key(|fourcc| format!("{fourcc:?}"));
    let mut sample_formats: Vec<_> = fourccs
        .iter()
        .filter(|&fourcc| {
            client_format(*fourcc)
                .is_some_and(|format| !matches!(format.kind, FormatKind::Yuv { .. }))
        })
        .map(|fourcc| FormatSupport {
            fourcc: *fourcc,
            modifiers: context.opengl_formats[fourcc]
                .read_modifiers
                .iter()
                .map(|modifier| modifier.0)
                .collect(),
        })
        .collect();
    sample_formats.extend(yuv_sample_formats(context));
    let render_formats = fourccs
        .into_iter()
        .filter(|fourcc| output_format(*fourcc).is_some())
        .map(|fourcc| FormatSupport {
            fourcc,
            modifiers: context.opengl_formats[&fourcc]
                .write_modifiers
                .iter()
                .map(|modifier| modifier.0)
                .collect(),
        })
        .collect();
    RendererCapabilities {
        sample_formats,
        render_formats,
        explicit_sync: context.supports_native_render_fence(),
        max_render_target_size: context.max_render_target_size,
        supports_gpu_supersample: context.supports_fp16_fbo,
    }
}

/// NV12 and P010 are advertised when both planes import as `TEXTURE_2D`.
/// `write_modifiers` is the non-external set. The driver's own NV12 entry is
/// often external-only, which would hand the matrix to Mesa.
fn yuv_sample_formats(context: &EglContext) -> Vec<FormatSupport> {
    crate::drm::CLIENT_FORMATS
        .iter()
        .filter_map(|format| {
            let (luma, chroma) = crate::drm::yuv_plane_fourccs(format)?;
            let luma = context.opengl_formats.get(&luma)?;
            let chroma = context.opengl_formats.get(&chroma)?;
            let mut modifiers: Vec<u64> = luma
                .write_modifiers
                .intersection(&chroma.write_modifiers)
                .map(|modifier| modifier.0)
                .collect();
            if modifiers.is_empty() {
                return None;
            }
            modifiers.sort_unstable();
            Some(FormatSupport { fourcc: format.drm, modifiers })
        })
        .collect()
}

fn clear_linear_blend_slot(slot: &mut LinearBlendSlot) {
    if matches!(*slot, LinearBlendSlot::Ready(_)) {
        *slot = LinearBlendSlot::Empty;
    }
}

impl RenderTarget for EglFrameBuffer {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn width(&self) -> i32 {
        self.width
    }

    fn height(&self) -> i32 {
        self.height
    }

    fn trim_caches(&mut self) {
        clear_linear_blend_slot(&mut self.linear_blend.borrow_mut());
    }
}

impl RenderTarget for OffscreenColorTarget {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn width(&self) -> i32 {
        OffscreenColorTarget::width(self)
    }

    fn height(&self) -> i32 {
        OffscreenColorTarget::height(self)
    }

    fn trim_caches(&mut self) {
        clear_linear_blend_slot(&mut self.linear_blend().borrow_mut());
    }
}

impl OffscreenTarget for OffscreenColorTarget {}

impl Renderer for GlesRenderer {
    fn api(&self) -> GraphicsApi {
        GraphicsApi::OpenGl
    }

    fn capabilities(&self) -> &RendererCapabilities {
        &self.capabilities
    }

    fn render_node_dev(&self) -> Option<libc::dev_t> {
        self.context.render_node_dev()
    }

    fn accepts_shm_format(&self, fourcc: DrmFourcc) -> bool {
        match client_format(fourcc).map(|format| format.kind) {
            Some(crate::drm::FormatKind::Rgb8) => true,
            Some(crate::drm::FormatKind::Rgb10 | crate::drm::FormatKind::Fp16) => {
                self.context.client_version >= 3
            }
            _ => false,
        }
    }

    fn import_dmabuf(&mut self, source: &DmaBuf) -> Result<Rc<dyn Texture>, RendererError> {
        self.check_and_bind(RendererError::ImportFailed)?;
        if let Some(texture) = self.dmabuf_textures.get(&source.id) {
            return Ok(Rc::clone(texture));
        }
        let texture = if matches!(source.format.kind, FormatKind::Yuv { .. }) {
            let planes = self.context.import_yuv_dmabuf(source);
            let (luma, chroma) = self.clear_cache_on_device_lost(planes)?;
            let mode = match source.format.drm {
                DrmFourcc::P010 => crate::render::color_pipeline::YUV_BT709_LIMITED_10,
                _ => crate::render::color_pipeline::YUV_BT709_LIMITED_8,
            };
            GlTexture::from_yuv_planes(
                luma,
                chroma,
                mode,
                source.width,
                source.height,
                self.context.device_id(),
            )
            .map(|texture| Rc::new(texture) as Rc<dyn Texture>)
            .map_err(|_| RendererError::ImportFailed)?
        } else {
            let image = self.context.import_dmabuf(source);
            let image = self.clear_cache_on_device_lost(image)?;
            image
                .into_texture(self.context.device_id(), !source.format.has_alpha)
                .map(|texture| Rc::new(texture) as Rc<dyn Texture>)
                .map_err(|_| RendererError::ImportFailed)?
        };
        self.dmabuf_textures.insert(source.id, Rc::clone(&texture));
        Ok(texture)
    }

    fn test_import_dmabuf(&mut self, source: &DmaBuf) -> Result<(), RendererError> {
        self.check_and_bind(RendererError::ImportFailed)?;
        if matches!(source.format.kind, FormatKind::Yuv { .. }) {
            let planes = self.context.import_yuv_dmabuf(source);
            let _planes = self.clear_cache_on_device_lost(planes)?;
            Ok(())
        } else {
            let image = self.context.import_dmabuf(source);
            let _image = self.clear_cache_on_device_lost(image)?;
            Ok(())
        }
    }

    fn import_shm(&mut self, image: ShmImage<'_>) -> Result<Rc<dyn Texture>, RendererError> {
        self.check_and_bind(RendererError::UploadFailed)?;
        GlTexture::import_shm_bytes(
            image.bytes,
            image.width,
            image.height,
            image.stride,
            image.fourcc,
            self.context.client_version >= 3,
            self.context.supports_unpack_row_length(),
            self.context.device_id(),
            self.context.handle(),
        )
        .map(|texture| Rc::new(texture) as Rc<dyn Texture>)
        .map_err(|_| RendererError::ImportFailed)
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
        self.check_and_bind(RendererError::UploadFailed)?;
        let allow_es3 = self.context.client_version >= 3;
        let supports_unpack_row_length = self.context.supports_unpack_row_length();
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
                        if let Err(()) = entry.texture.update_shm_subrects(
                            image,
                            rects,
                            allow_es3,
                            supports_unpack_row_length,
                        ) {
                            if self.context.handle().is_lost() {
                                self.clear_caches();
                                return Err(RendererError::DeviceLost);
                            }
                            return Err(RendererError::UploadFailed);
                        }
                        entry.revision = revision;
                        return Ok(Rc::clone(&entry.texture) as Rc<dyn Texture>);
                    }
                    ShmUploadDamage::Full => {}
                }
            }
        }
        let texture = Rc::new(
            GlTexture::import_shm_bytes(
                image.bytes,
                image.width,
                image.height,
                image.stride,
                image.fourcc,
                allow_es3,
                supports_unpack_row_length,
                self.context.device_id(),
                self.context.handle(),
            )
            .map_err(|()| {
                if self.context.handle().is_lost() {
                    self.clear_caches();
                    RendererError::DeviceLost
                } else {
                    RendererError::UploadFailed
                }
            })?,
        );
        self.shm_textures.insert(
            key,
            CachedGlShm {
                texture: Rc::clone(&texture),
                revision,
                width: image.width,
                height: image.height,
                fourcc: image.fourcc,
            },
        );
        Ok(texture as Rc<dyn Texture>)
    }

    fn invalidate_shm(&mut self, key: ShmTextureKey) {
        self.shm_textures.remove(&key);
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
        self.check_and_bind(RendererError::UploadFailed)?;
        GlTexture::from_rgba(pixels, width, height, self.context.device_id(), self.context.handle())
            .map(|texture| Rc::new(texture) as Rc<dyn Texture>)
            .map_err(|_| RendererError::UploadFailed)
    }

    fn import_output_target(
        &mut self,
        source: &DmaBuf,
    ) -> Result<Box<dyn RenderTarget>, RendererError> {
        self.check_and_bind(RendererError::TargetFailed)?;
        let gpu_diagnostics = std::env::var_os("TEMA_GPU_DIAGNOSTICS").is_some();
        log::debug!(
            "GLES output import begin: id={:?} size={}x{} format={} modifier={:?} planes={:?}",
            source.id,
            source.width,
            source.height,
            source.format.name,
            source.modifier,
            source
                .planes
                .iter()
                .map(|plane| (plane.offset, plane.stride))
                .collect::<Vec<_>>()
        );
        let image = self.context.import_dmabuf(source);
        let image = self.clear_cache_on_device_lost(image)?;
        log::debug!("GLES output import created EGL image: id={:?}", source.id);
        let framebuffer = self.context.make_fb_from_image(&image, source);
        let mut framebuffer = self.clear_cache_on_device_lost(framebuffer)?;
        log::debug!("GLES output import created framebuffer: id={:?}", source.id);
        // The renderbuffer already refers to this image. Holding the image keeps
        // that storage alive without also binding it as a texture.
        framebuffer.imported_image = Some(image);
        log::debug!("GLES output import clearing framebuffer: id={:?}", source.id);
        framebuffer.clear();
        if gpu_diagnostics {
            unsafe { gl::Finish() };
            let error = unsafe { gl::GetError() };
            log::debug!(
                "GLES output import blocking clear completed: id={:?} gl_error=0x{:x}",
                source.id,
                error
            );
        } else {
            log::debug!("GLES output import queued clear: id={:?}", source.id);
        }
        Ok(Box::new(framebuffer))
    }

    fn create_offscreen_target(
        &mut self,
        width: i32,
        height: i32,
    ) -> Result<Box<dyn OffscreenTarget>, RendererError> {
        self.check_and_bind(RendererError::TargetFailed)?;
        OffscreenColorTarget::new(self.context.handle(), self.context.device_id(), width, height)
            .map(|target| Box::new(target) as Box<dyn OffscreenTarget>)
            .ok_or(RendererError::TargetFailed)
    }

    fn render(
        &mut self,
        target: &mut dyn RenderTarget,
        frame: RenderFrame<'_>,
    ) -> Result<RenderCompletion, RendererError> {
        self.check_and_bind(RendererError::RenderFailed)?;
        if let Some(framebuffer) = target.as_any().downcast_ref::<EglFrameBuffer>() {
            if framebuffer.device_id != self.context.device_id() {
                log::error!("gles render target belongs to another device");
                return Err(RendererError::RenderFailed);
            }
            let result = super::pipeline::render_target_framebuffer(
                &framebuffer.context,
                &framebuffer.programs,
                framebuffer.device_id,
                framebuffer.framebuffer_object,
                framebuffer.width,
                framebuffer.height,
                &framebuffer.linear_blend,
                framebuffer.blur_format(),
                crate::render::OUTPUT_BACKGROUND,
                &frame,
            );
            return self.clear_cache_on_device_lost(result);
        }
        let Some(offscreen) = target.as_any().downcast_ref::<OffscreenColorTarget>() else {
            return Err(RendererError::RenderFailed);
        };
        if offscreen.device_id != self.context.device_id() {
            log::error!("gles offscreen target belongs to another device");
            return Err(RendererError::RenderFailed);
        }
        let result = super::pipeline::render_target_framebuffer(
            &self.context.handle(),
            &self.context.programs,
            offscreen.device_id,
            offscreen.framebuffer_object(),
            offscreen.width(),
            offscreen.height(),
            offscreen.linear_blend(),
            TextureBufferFormat::Rgba8,
            [0.0, 0.0, 0.0, 0.0],
            &frame,
        );
        self.clear_cache_on_device_lost(result)
    }

    fn readback(
        &mut self,
        target: &dyn RenderTarget,
        rect: RectI,
        stride: usize,
        dst: &mut [u8],
    ) -> Result<(), RendererError> {
        self.check_and_bind(RendererError::ReadbackFailed)?;
        let supports_read_format_bgra = self.context.supports_read_format_bgra();
        let read = if let Some(framebuffer) = target.as_any().downcast_ref::<EglFrameBuffer>() {
            if framebuffer.device_id != self.context.device_id() {
                log::error!("gles render target belongs to another device");
                return Err(RendererError::ReadbackFailed);
            }
            framebuffer.read_top_left(
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                stride,
                dst,
                supports_read_format_bgra,
            )
        } else if let Some(offscreen) = target.as_any().downcast_ref::<OffscreenColorTarget>() {
            if offscreen.device_id != self.context.device_id() {
                log::error!("gles offscreen target belongs to another device");
                return Err(RendererError::ReadbackFailed);
            }
            offscreen.read_rect(
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                stride,
                dst,
                supports_read_format_bgra,
            )
        } else {
            false
        };
        if read {
            Ok(())
        } else {
            Err(RendererError::ReadbackFailed)
        }
    }

    fn capture_transparent(
        &mut self,
        elements: &[FrameElement],
        width: i32,
        height: i32,
        blur_reference: (i32, i32),
        presentation_transform: OutputPresentationTransform,
    ) -> Result<Rc<dyn Texture>, RendererError> {
        self.check_and_bind(RendererError::RenderFailed)?;
        self.draw(blur_reference.0, blur_reference.1)
            .capture_transparent(elements, width, height, presentation_transform)
            .map(|texture| Rc::new(texture) as Rc<dyn Texture>)
            .ok_or(RendererError::RenderFailed)
    }

    fn make_current(&self) {
        let _ = self.context.bind();
    }

    fn wait_fence(&mut self, fence: OwnedFd) -> Result<(), RendererError> {
        if self.context.handle().is_lost() {
            self.clear_caches();
            return Err(RendererError::DeviceLost);
        }
        crate::sync::wait_sync_file_cpu(fence.as_fd()).map_err(|error| {
            log::warn!("gles fence wait failed: {error}");
            RendererError::FenceWaitFailed
        })
    }

    fn wait_acquire(&mut self, acquire: &AcquireSync) -> Result<(), RendererError> {
        if self.context.handle().is_lost() {
            self.clear_caches();
            return Err(RendererError::DeviceLost);
        }
        let sync_file = match acquire.prepare_wait_fd() {
            Ok(None) => return Ok(()),
            Ok(Some(sync_file)) => sync_file,
            Err(error) => {
                log::warn!(
                    "renderer explicit acquire wait fd export failed, falling back to CPU wait: {error}"
                );
                return wait_acquire_on_cpu(acquire);
            }
        };
        if !self.context.supports_native_wait_sync() {
            return crate::sync::wait_sync_file_cpu(sync_file.as_fd()).map_err(|error| {
                log::warn!("gles acquire CPU wait failed: {error}");
                RendererError::FenceWaitFailed
            });
        }
        if let Err(error) = self.context.bind() {
            if self.context.handle().is_lost() {
                self.clear_caches();
                return Err(RendererError::DeviceLost);
            }
            log::warn!(
                "gles context bind failed before native acquire wait, falling back to CPU wait: {error:?}"
            );
            return crate::sync::wait_sync_file_cpu(sync_file.as_fd()).map_err(|wait_error| {
                log::warn!("gles acquire CPU wait failed: {wait_error}");
                RendererError::FenceWaitFailed
            });
        }
        if let Err((error, leftover_fd)) = self.context.wait_on_native_fence(sync_file) {
            if self.context.handle().is_lost() {
                self.clear_caches();
                return Err(RendererError::DeviceLost);
            }
            log::warn!(
                "renderer explicit acquire wait failed, falling back to CPU wait: {error:?}"
            );
            if let Some(fd) = leftover_fd {
                return crate::sync::wait_sync_file_cpu(fd.as_fd()).map_err(|wait_error| {
                    log::warn!("renderer explicit acquire CPU wait also failed: {wait_error}");
                    RendererError::FenceWaitFailed
                });
            }
            return wait_acquire_on_cpu(acquire);
        }
        Ok(())
    }

    fn trim_caches(&mut self) {
        if self.context.handle().is_lost() {
            return;
        }
        let _ = self.context.bind();
        self.context.programs.clear_blur_targets();
        self.context
            .programs
            .supersample_targets
            .borrow_mut()
            .take();
    }
}

fn wait_acquire_on_cpu(acquire: &AcquireSync) -> Result<(), RendererError> {
    match acquire {
        AcquireSync::None => Ok(()),
        AcquireSync::SyncFile(fd) => crate::sync::wait_sync_file_cpu(fd.as_fd()).map_err(|error| {
            log::warn!("gles acquire CPU wait failed: {error}");
            RendererError::FenceWaitFailed
        }),
        AcquireSync::TimelinePoint { timeline, point } => {
            let deadline = monotonic_deadline_nsec(std::time::Duration::from_secs(1))?;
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
                    log::warn!("gles acquire timeline wait failed: {error}");
                    RendererError::FenceWaitFailed
                })
        }
    }
}

fn monotonic_deadline_nsec(bound: std::time::Duration) -> Result<i64, RendererError> {
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) } != 0 {
        log::warn!("gles acquire clock read failed: {}", std::io::Error::last_os_error());
        return Err(RendererError::FenceWaitFailed);
    }
    let now_nsec = (now.tv_sec as i64)
        .saturating_mul(1_000_000_000)
        .saturating_add(now.tv_nsec as i64);
    let bound_nsec = i64::try_from(bound.as_nanos()).unwrap_or(i64::MAX);
    Ok(now_nsec.saturating_add(bound_nsec))
}
