mod allocator;
mod async_shm;
mod command;
mod descriptor;
mod device;
mod draw;
mod effects;
mod format;
mod instance;
mod memory;
mod pipeline;
mod readback;
mod resources;
mod sync;
mod texture;

use std::{fmt, os::fd::AsFd, rc::Rc};

use ash::vk;

use crate::{
    dmabuf::{DmaBuf, DmaBufId},
    kms::DrmFourcc,
    region::{DamageRegion, RectI},
    render::{
        AsyncShmEvent, AsyncShmStep, AsyncShmTransferId, AsyncShmUploadRequest, BoundedLruCache,
        FrameElement, GraphicsApi, OffscreenTarget, OutputFrameRecipe, RenderCompletion,
        RenderFrame, RenderSyncMode, RenderTarget, Renderer, RendererCapabilities, RendererError,
        ShmImage, ShmTextureKey, ShmUploadDamage, Texture, MAX_DMABUF_CACHE_ENTRIES,
        MAX_SHM_CACHE_ENTRIES,
    },
    sync::AcquireSync,
    transform::OutputPresentationTransform,
};

use {
    device::{PendingFrame, VulkanDevice},
    pipeline::DrawState,
    resources::{OffscreenImage, OutputTarget},
    sync::StashedSemaphore,
    texture::{PendingShmUpload, VulkanTexture},
};

pub(super) mod compiled_shaders {
    include!(concat!(env!("OUT_DIR"), "/vulkan_shaders.rs"));
}

struct CachedVulkanShm {
    texture: Rc<VulkanTexture>,
    revision: u64,
    width: i32,
    height: i32,
    fourcc: DrmFourcc,
}

/// Vulkan renderer for one DRM device.
pub struct VulkanRenderer {
    device: Rc<VulkanDevice>,
    draw: DrawState,
    dmabuf_textures: BoundedLruCache<DmaBufId, Rc<dyn Texture>>,
    shm_textures: BoundedLruCache<ShmTextureKey, CachedVulkanShm>,
    async_shm: async_shm::VulkanAsyncShmState,
    pending_shm_uploads: Vec<PendingShmUpload>,
    pending_acquires: Vec<StashedSemaphore>,
    pending_frames: Vec<PendingFrame>,
}

impl Drop for VulkanRenderer {
    fn drop(&mut self) {
        if !self.pending_frames.is_empty() && !self.device.is_lost() {
            log::warn!(
                "vulkan renderer dropped with {} in-flight frame(s)",
                self.pending_frames.len()
            );
            let fences: Vec<vk::Fence> = self
                .pending_frames
                .iter()
                .map(PendingFrame::fence)
                .collect();
            let waited = unsafe {
                self.device
                    .device
                    .wait_for_fences(&fences, true, device::FENCE_WAIT_TIMEOUT_NS)
            };
            match waited {
                Ok(()) => {
                    for frame in &self.pending_frames {
                        frame.mark_fence_completed();
                    }
                }
                Err(vk::Result::ERROR_DEVICE_LOST) => {
                    log::error!("vulkan bounded drop wait saw VK_ERROR_DEVICE_LOST");
                    self.device
                        .mark_device_lost("vulkan drop wait saw VK_ERROR_DEVICE_LOST");
                    for frame in &self.pending_frames {
                        frame.mark_fence_completed();
                    }
                }
                Err(error) => {
                    log::error!("vulkan bounded drop wait failed: {error}");
                    self.device
                        .mark_device_lost("vulkan drop wait failed or timed out");
                }
            }
        }
        // Drop all pending frames and acquires BEFORE `DrawState` drops.
        self.pending_frames.clear();
        self.pending_acquires.clear();
        self.clear_caches();
        self.draw.clear_pools();
        self.device.clear_free_pools();
    }
}

impl VulkanRenderer {
    pub fn from_drm(drm: &impl AsFd) -> Result<Self, String> {
        let device = VulkanDevice::open(drm)?;
        let draw = DrawState::new(&device)?;
        log::info!("vulkan device exports sync-file semaphores for explicit KMS fences");
        Ok(Self {
            device,
            draw,
            dmabuf_textures: BoundedLruCache::new(MAX_DMABUF_CACHE_ENTRIES),
            shm_textures: BoundedLruCache::new(MAX_SHM_CACHE_ENTRIES),
            async_shm: async_shm::VulkanAsyncShmState::new(),
            pending_shm_uploads: Vec::new(),
            pending_acquires: Vec::new(),
            pending_frames: Vec::new(),
        })
    }

    fn clear_caches(&mut self) {
        self.pending_shm_uploads.clear();
        self.shm_textures.clear();
        self.dmabuf_textures.clear();
        self.async_shm.on_device_lost();
    }

    fn queue_shm_upload(&mut self, upload: PendingShmUpload) {
        self.pending_shm_uploads.retain(|u| {
            u.texture.strong_count() > 0 && (!upload.full_upload || u.image != upload.image)
        });
        self.pending_shm_uploads.push(upload);
    }

    fn reap(&mut self) {
        if self.device.is_lost() {
            self.pending_frames.clear();
            self.pending_acquires.clear();
            self.clear_caches();
            self.draw.clear_pools();
            self.device.clear_free_pools();
            return;
        }
        let mut pending = Vec::with_capacity(self.pending_frames.len());
        for mut frame in std::mem::take(&mut self.pending_frames) {
            if frame.signaled() {
                if !self.device.is_lost() {
                    if let Some(recycle) = frame
                        .take_recyclable()
                        .and_then(|box_any| box_any.downcast::<pipeline::FrameRecycle>().ok())
                    {
                        self.draw.recycle_frame(*recycle);
                    }
                }
                drop(frame);
            } else {
                pending.push(frame);
            }
        }
        if self.device.is_lost() {
            pending.clear();
            self.pending_acquires.clear();
            self.clear_caches();
            self.draw.clear_pools();
            self.device.clear_free_pools();
        }
        self.pending_frames = pending;
    }

    fn finish_result<T>(&mut self, result: Result<T, RendererError>) -> Result<T, RendererError> {
        match result {
            Ok(value) => Ok(value),
            Err(error) => {
                if matches!(error, RendererError::DeviceLost) || self.device.is_lost() {
                    self.reap();
                    Err(RendererError::DeviceLost)
                } else {
                    Err(error)
                }
            }
        }
    }
}

impl fmt::Debug for VulkanRenderer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VulkanRenderer")
            .field("api", &GraphicsApi::Vulkan)
            .field("capabilities", &self.device.formats.capabilities)
            .finish()
    }
}

impl Renderer for VulkanRenderer {
    fn api(&self) -> GraphicsApi {
        GraphicsApi::Vulkan
    }

    fn capabilities(&self) -> &RendererCapabilities {
        &self.device.formats.capabilities
    }

    fn render_node_dev(&self) -> Option<libc::dev_t> {
        self.device.render_node_dev()
    }

    fn accepts_shm_format(&self, fourcc: DrmFourcc) -> bool {
        let Some(format) = crate::drm::client_format(fourcc) else {
            return false;
        };
        if !matches!(
            format.kind,
            crate::drm::FormatKind::Rgb8
                | crate::drm::FormatKind::Rgb10
                | crate::drm::FormatKind::Fp16
        ) {
            return false;
        }
        let vk_fmt = format::vk_format(fourcc);
        vk_fmt != vk::Format::UNDEFINED && self.device.formats.shm_max.contains_key(&vk_fmt)
    }

    fn import_dmabuf(&mut self, source: &DmaBuf) -> Result<Rc<dyn Texture>, RendererError> {
        self.reap();
        self.device.check_not_lost()?;
        if let Some(texture) = self.dmabuf_textures.get(&source.id) {
            return Ok(Rc::clone(texture));
        }
        let imported = VulkanTexture::import_dmabuf(&self.device, source);
        let texture = self.finish_result(imported)?;
        let texture: Rc<dyn Texture> = Rc::new(texture);
        self.dmabuf_textures.insert(source.id, Rc::clone(&texture));
        Ok(texture)
    }

    fn test_import_dmabuf(&mut self, source: &DmaBuf) -> Result<(), RendererError> {
        self.reap();
        self.device.check_not_lost()?;
        let res = VulkanTexture::import_dmabuf(&self.device, source).map(drop);
        self.finish_result(res)
    }

    fn import_shm(&mut self, image: ShmImage<'_>) -> Result<Rc<dyn Texture>, RendererError> {
        self.reap();
        self.device.check_not_lost()?;
        let created = VulkanTexture::create_deferred_shm(&self.device, image);
        let (texture, upload) = self.finish_result(created)?;
        self.queue_shm_upload(upload);
        Ok(texture as Rc<dyn Texture>)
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
        self.reap();
        self.device.check_not_lost()?;
        let hit_matches = self.shm_textures.peek(&key).is_some_and(|entry| {
            entry.width == image.width
                && entry.height == image.height
                && entry.fourcc == image.fourcc
        });
        if hit_matches {
            match damage {
                ShmUploadDamage::None => {
                    let entry = self
                        .shm_textures
                        .get_mut(&key)
                        .expect("peeked entry exists");
                    entry.revision = revision;
                    return Ok(Rc::clone(&entry.texture) as Rc<dyn Texture>);
                }
                ShmUploadDamage::Partial(rects) => {
                    let ownership_ok = self.shm_textures.peek(&key).is_some_and(|entry| {
                        !entry.texture.foreign()
                            && entry.texture.ownership().get() == texture::QueueOwnership::Graphics
                    });
                    if ownership_ok {
                        self.async_shm.surfaces.remove(&key);
                        self.async_shm.pending_zero_copy.remove(&key);
                        let tex = {
                            let entry = self
                                .shm_textures
                                .get_mut(&key)
                                .expect("peeked entry exists");
                            Rc::clone(&entry.texture)
                        };
                        let staged = tex.stage_shm_subrects(&self.device, image, rects);
                        if let Some(upload) = self.finish_result(staged)? {
                            self.queue_shm_upload(upload);
                        }
                        if let Some(entry) = self.shm_textures.get_mut(&key) {
                            entry.revision = revision;
                        }
                        return Ok(tex as Rc<dyn Texture>);
                    }
                }
                ShmUploadDamage::Full => {}
            }
        }
        self.async_shm.surfaces.remove(&key);
        self.async_shm.pending_zero_copy.remove(&key);
        let (width, height, fourcc) = (image.width, image.height, image.fourcc);
        let created = VulkanTexture::create_deferred_shm(&self.device, image);
        let (texture, upload) = self.finish_result(created)?;
        self.queue_shm_upload(upload);
        self.shm_textures.insert(
            key,
            CachedVulkanShm {
                texture: Rc::clone(&texture),
                revision,
                width,
                height,
                fourcc,
            },
        );
        Ok(texture as Rc<dyn Texture>)
    }

    fn invalidate_shm(&mut self, key: ShmTextureKey) {
        self.shm_textures.remove(&key);
        self.async_shm.surfaces.remove(&key);
        self.async_shm.pending_zero_copy.remove(&key);
        self.pending_shm_uploads
            .retain(|u| u.texture.strong_count() > 0);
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
        self.reap();
        self.device.check_not_lost()?;
        let uploaded = VulkanTexture::upload_rgba(&self.device, pixels, width, height)
            .map(|texture| Rc::new(texture) as Rc<dyn Texture>);
        self.finish_result(uploaded)
    }

    fn import_output_target(
        &mut self,
        source: &DmaBuf,
    ) -> Result<Box<dyn RenderTarget>, RendererError> {
        self.reap();
        self.device.check_not_lost()?;
        let imported = OutputTarget::import(&self.device, source)
            .map(|target| Box::new(target) as Box<dyn RenderTarget>);
        self.finish_result(imported)
    }

    fn create_offscreen_target(
        &mut self,
        width: i32,
        height: i32,
    ) -> Result<Box<dyn OffscreenTarget>, RendererError> {
        self.reap();
        self.device.check_not_lost()?;
        let created = OffscreenImage::new(&self.device, width, height)
            .map(|target| Box::new(target) as Box<dyn OffscreenTarget>);
        self.finish_result(created)
    }

    fn render(
        &mut self,
        target: &mut dyn RenderTarget,
        frame: RenderFrame<'_>,
    ) -> Result<RenderCompletion, RendererError> {
        self.reap();
        self.device.check_not_lost()?;
        let acquires = std::mem::take(&mut self.pending_acquires);
        if let Some(target) = target.as_any().downcast_ref::<OutputTarget>() {
            let painted = draw::paint(
                &self.device,
                &mut self.draw,
                target,
                frame,
                &mut self.pending_frames,
                &mut self.pending_shm_uploads,
                acquires,
            );
            return self.finish_result(painted);
        }
        if let Some(target) = target.as_any().downcast_ref::<OffscreenImage>() {
            let painted = draw::paint(
                &self.device,
                &mut self.draw,
                target,
                frame,
                &mut self.pending_frames,
                &mut self.pending_shm_uploads,
                acquires,
            );
            return self.finish_result(painted);
        }
        log::error!("vulkan renderer received a target from a different backend");
        Err(RendererError::RenderFailed)
    }

    fn readback(
        &mut self,
        target: &dyn RenderTarget,
        rect: RectI,
        stride: usize,
        dst: &mut [u8],
    ) -> Result<(), RendererError> {
        self.reap();
        self.device.check_not_lost()?;
        if let Some(target) = target.as_any().downcast_ref::<OffscreenImage>() {
            let read = readback::read_color(&self.device, target, rect, stride, dst);
            return self.finish_result(read);
        }
        if let Some(target) = target.as_any().downcast_ref::<OutputTarget>() {
            let read = readback::read_color(&self.device, target, rect, stride, dst);
            return self.finish_result(read);
        }
        Err(RendererError::ReadbackFailed)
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
        self.device.check_not_lost()?;
        if width <= 0 || height <= 0 {
            log::error!("vulkan transparent capture has no positive size");
            return Err(RendererError::RenderFailed);
        }
        let bounds = RectI::new(0, 0, width, height).ok_or(RendererError::RenderFailed)?;
        let target = OffscreenImage::new(&self.device, width, height);
        let target = self.finish_result(target)?;
        let acquires = std::mem::take(&mut self.pending_acquires);
        let recipe = OutputFrameRecipe { elements: elements.to_vec() };
        let damage = DamageRegion::from_rect(bounds);
        let painted = draw::paint(
            &self.device,
            &mut self.draw,
            &target,
            RenderFrame {
                recipe: &recipe,
                damage: &damage,
                preserve_contents: false,
                presentation_transform,
                sync_mode: RenderSyncMode::BlockingFinishFallback,
                blur_reference: Some(blur_reference),
                clear_color: None,
                linear_blend: None,
                supersample: None,
                supersample_damage: None,
            },
            &mut self.pending_frames,
            &mut self.pending_shm_uploads,
            acquires,
        );
        self.finish_result(painted)?;
        let copied = VulkanTexture::copy_from(&self.device, &target)
            .map(|texture| Rc::new(texture) as Rc<dyn Texture>);
        self.finish_result(copied)
    }

    fn wait_acquire(&mut self, acquire: &AcquireSync) -> Result<(), RendererError> {
        self.reap();
        self.device.check_not_lost()?;
        let sync_file = match acquire.prepare_wait_fd() {
            Ok(None) => return Ok(()),
            Ok(Some(sync_file)) => sync_file,
            Err(error) => {
                log::warn!("vulkan acquire sync-file export failed: {error}");
                return wait_acquire_on_cpu(acquire);
            }
        };
        match sync::import_sync_file(&self.device, sync_file) {
            Ok(semaphore) => {
                self.pending_acquires.push(semaphore);
                Ok(())
            }
            Err((error, sync_file)) => {
                if self.device.is_lost() {
                    self.reap();
                    return Err(RendererError::DeviceLost);
                }
                log::warn!("vulkan acquire sync-file import failed: {error}");
                crate::sync::wait_sync_file_cpu(sync_file.as_fd()).map_err(|error| {
                    log::warn!("vulkan acquire CPU wait failed: {error}");
                    RendererError::FenceWaitFailed
                })
            }
        }
    }

    fn make_current(&self) {}

    fn wait_fence(&mut self, fence: std::os::fd::OwnedFd) -> Result<(), RendererError> {
        self.reap();
        self.device.check_not_lost()?;
        crate::sync::wait_sync_file_cpu(fence.as_fd()).map_err(|error| {
            log::warn!("vulkan fence wait failed: {error}");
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
        let step = self.async_shm.begin_upload(
            &self.device,
            &mut self.pending_frames,
            transfer_id,
            request,
        );
        if self.device.is_lost() {
            self.reap();
        }
        step
    }

    fn advance_async_shm_upload(
        &mut self,
        transfer_id: AsyncShmTransferId,
        event: AsyncShmEvent,
    ) -> AsyncShmStep {
        self.reap();
        let step = self.async_shm.advance_upload(
            &self.device,
            &mut self.pending_frames,
            transfer_id,
            event,
        );
        if self.device.is_lost() {
            self.reap();
        }
        step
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
        self.async_shm.commit_front(
            &mut self.shm_textures,
            key,
            revision,
            applied_damage,
            full_damage,
        );
    }

    fn cancel_all_async_shm(&mut self) {
        self.async_shm.cancel_all();
    }

    fn trim_caches(&mut self) {
        if self.device.is_lost() {
            return;
        }
        self.reap();
        self.async_shm.trim_staging_pool();
        self.draw.trim_pools();
        self.device.trim_allocator();
    }
}

/// CPU fallback when a Vulkan semaphore cannot represent the acquire.
///
/// A timeline point is waited with `syncobj_timeline_wait`. That ioctl takes an
/// absolute `CLOCK_MONOTONIC` deadline. One second matches the dma-buf poll
/// used when implicit sync is unavailable.
fn wait_acquire_on_cpu(acquire: &AcquireSync) -> Result<(), RendererError> {
    match acquire {
        AcquireSync::None => Ok(()),
        AcquireSync::SyncFile(fd) => crate::sync::wait_sync_file_cpu(fd.as_fd()).map_err(|error| {
            log::warn!("vulkan acquire CPU wait failed: {error}");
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
                    log::warn!("vulkan acquire timeline wait failed: {error}");
                    RendererError::FenceWaitFailed
                })
        }
    }
}

fn monotonic_deadline_nsec(bound: std::time::Duration) -> Result<i64, RendererError> {
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) } != 0 {
        log::warn!("vulkan acquire clock read failed: {}", std::io::Error::last_os_error());
        return Err(RendererError::FenceWaitFailed);
    }
    let now_nsec = (now.tv_sec as i64)
        .saturating_mul(1_000_000_000)
        .saturating_add(now.tv_nsec as i64);
    let bound_nsec = i64::try_from(bound.as_nanos()).unwrap_or(i64::MAX);
    Ok(now_nsec.saturating_add(bound_nsec))
}

#[cfg(test)]
pub(crate) use device::BlockedSyncFile;

#[cfg(test)]
impl VulkanRenderer {
    pub(crate) fn open_blocked_sync_file(&self) -> Result<device::BlockedSyncFile, String> {
        BlockedSyncFile::open(&self.device)
    }
}

#[cfg(test)]
mod compare;

#[cfg(test)]
mod tests {
    use std::{fs::OpenOptions, os::fd::OwnedFd, path::PathBuf, rc::Rc};

    use crate::{
        config::RendererSelection,
        drm::DrmFd,
        gbm::{GbmDevice, UseFlags},
        kms::DrmFourcc,
        region::{DamageRegion, RectI},
        render::{create_renderer, OutputFrameRecipe, RenderFrame, RenderSyncMode, Renderer},
        transform::OutputPresentationTransform,
    };

    fn open_render_node() -> Option<OwnedFd> {
        let entries = std::fs::read_dir("/dev/dri").ok()?;
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("renderD") || name.starts_with("card"))
            })
            .collect();
        paths.sort_by_key(|path| {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            (usize::from(!name.starts_with("renderD")), name.to_string())
        });
        paths.into_iter().find_map(|path| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .ok()
                .map(OwnedFd::from)
        })
    }

    struct Setup {
        renderer: Box<dyn Renderer>,
        gbm: GbmDevice,
    }

    fn setup() -> Option<Setup> {
        let fd = open_render_node()?;
        let drm = DrmFd::from_owned(fd);
        let gbm = GbmDevice::new(&drm).ok()?;
        let renderer = create_renderer(RendererSelection::Vulkan, &gbm).ok()?;
        Some(Setup { renderer, gbm })
    }

    #[test]
    fn vulkan_imports_a_scanout_buffer_without_drawing() {
        let Some(mut setup) = setup() else {
            eprintln!("skipping vulkan import: no matching DRM node");
            return;
        };
        assert_eq!(setup.renderer.api(), crate::render::GraphicsApi::Vulkan);
        assert!(setup.renderer.capabilities().explicit_sync);
        assert!(setup
            .renderer
            .capabilities()
            .render_formats
            .iter()
            .any(|format| format.fourcc == DrmFourcc::Xrgb8888));
        let render_modifiers = setup
            .renderer
            .capabilities()
            .render_formats
            .iter()
            .find(|format| format.fourcc == DrmFourcc::Xrgb8888)
            .map(|format| format.modifiers.clone())
            .unwrap_or_default();
        let bo = render_modifiers.iter().find_map(|modifier| {
            setup.gbm.try_create_bo_with_modifiers(
                64,
                64,
                DrmFourcc::Xrgb8888,
                UseFlags::RENDERING | UseFlags::SCANOUT,
                &[crate::drm::Modifier(*modifier)],
            )
        });
        let Some(bo) = bo else {
            eprintln!("skipping vulkan import: GBM allocated no scanout buffer");
            return;
        };
        let dmabuf = bo.dmabuf().expect("scanout dma-buf");
        let sample_modifiers = setup
            .renderer
            .capabilities()
            .sample_formats
            .iter()
            .find(|format| format.fourcc == DrmFourcc::Xrgb8888)
            .map(|format| format.modifiers.clone())
            .unwrap_or_default();
        if let Some(sample) = sample_modifiers.iter().find_map(|modifier| {
            setup.gbm.try_create_bo_with_modifiers(
                64,
                64,
                DrmFourcc::Xrgb8888,
                UseFlags::RENDERING,
                &[crate::drm::Modifier(*modifier)],
            )
        }) {
            let source = sample.dmabuf().expect("sampled dma-buf");
            let first = setup
                .renderer
                .import_dmabuf(source)
                .expect("import a sampled dma-buf");
            let second = setup
                .renderer
                .import_dmabuf(source)
                .expect("reuse the sampled dma-buf");
            assert!(Rc::ptr_eq(&first, &second));
        }
        assert!(
            render_modifiers.contains(&dmabuf.modifier.0),
            "GBM modifier {:#x} planes {} is not a vulkan render modifier",
            dmabuf.modifier.0,
            dmabuf.planes.len()
        );
        let mut target = setup
            .renderer
            .import_output_target(dmabuf)
            .expect("import vulkan output target");
        assert_eq!(target.width(), dmabuf.width);
        assert_eq!(target.height(), dmabuf.height);
        let recipe = OutputFrameRecipe { elements: Vec::new() };
        let damage = DamageRegion::new();
        let completion = setup
            .renderer
            .render(
                &mut *target,
                RenderFrame {
                    recipe: &recipe,
                    damage: &damage,
                    preserve_contents: false,
                    presentation_transform: OutputPresentationTransform::FlipY,
                    sync_mode: RenderSyncMode::BlockingFinishFallback,
                    blur_reference: None,
                    clear_color: None,
                    linear_blend: None,
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .expect("clear the scanout target");
        assert!(completion.used_blocking_fallback);
        assert!(completion.in_fence_fd.is_none());
        let mut pixels = [0_u8; 4];
        setup
            .renderer
            .readback(&*target, RectI::new(0, 0, 1, 1).expect("rect"), 4, &mut pixels)
            .expect("read the cleared scanout target");
        assert_eq!(pixels, [40, 40, 40, 255]);
        drop(target);
    }

    use std::os::fd::{AsFd, AsRawFd};

    use {
        super::{device::BlockedSyncFile, sync, VulkanRenderer},
        ash::vk,
    };

    use crate::{
        color::TransferFunction,
        config::RoundingPower,
        render::{
            BlurVisualStyle, EffectElement, FrameElement, FramePhase, OffscreenTarget,
            RendererError, RoundedRing, ShmImage, ShmTextureKey, ShmUploadDamage, TextureElement,
            TextureMask, TextureSource,
        },
        state::RootSurfaceClip,
        sync::{AcquireSync, SyncTimeline},
        transform::Mat3,
    };

    fn vulkan_device() -> Option<(DrmFd, VulkanRenderer)> {
        let fd = open_render_node()?;
        let drm = DrmFd::from_owned(fd);
        let renderer = VulkanRenderer::from_drm(&drm).ok()?;
        Some((drm, renderer))
    }

    fn sync_file_ready(fd: &OwnedFd) -> bool {
        let mut polled = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        unsafe { libc::poll(&mut polled, 1, 0) > 0 && (polled.revents & libc::POLLIN) != 0 }
    }

    fn render_offscreen(
        renderer: &mut VulkanRenderer,
        elements: Vec<FrameElement>,
        mode: RenderSyncMode,
    ) -> (Box<dyn OffscreenTarget>, crate::render::RenderCompletion) {
        let mut target = renderer
            .create_offscreen_target(1, 1)
            .expect("offscreen target");
        let recipe = OutputFrameRecipe { elements };
        let damage = DamageRegion::from_rect(RectI::new(0, 0, 1, 1).expect("damage"));
        let completion = renderer
            .render(
                &mut *target,
                RenderFrame {
                    recipe: &recipe,
                    damage: &damage,
                    preserve_contents: false,
                    presentation_transform: OutputPresentationTransform::FlipY,
                    sync_mode: mode,
                    blur_reference: None,
                    clear_color: None,
                    linear_blend: None,
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .expect("render");
        (target, completion)
    }

    fn read_pixel(renderer: &mut VulkanRenderer, target: &dyn OffscreenTarget) -> [u8; 4] {
        let mut pixels = [0_u8; 4];
        renderer
            .readback(target, RectI::new(0, 0, 1, 1).expect("rect"), 4, &mut pixels)
            .expect("readback");
        pixels
    }

    fn green_quad(renderer: &mut VulkanRenderer) -> FrameElement {
        let texture = renderer
            .import_shm(ShmImage {
                bytes: &[0, 255, 0, 255],
                width: 1,
                height: 1,
                stride: 4,
                fourcc: DrmFourcc::Argb8888,
            })
            .expect("green texture");
        let rect = RectI::new(0, 0, 1, 1).expect("rect");
        FrameElement::Texture {
            phase: FramePhase::Content,
            element: TextureElement {
                source: TextureSource::Texture,
                texture,
                x: 0,
                y: 0,
                width: 1,
                height: 1,
                tex_transform: Mat3::identity(),
                damage: DamageRegion::from_rect(rect),
                blend: false,
                alpha: 255,
                alpha_multiplier: u32::MAX,
                color: None,
                alpha_mode: 0,
                yuv: None,
                mask: TextureMask::None,
                explicit_sync: false,
            },
        }
    }

    #[test]
    fn vulkan_explicit_sync_exports_a_fence_and_blocking_does_not() {
        let Some((_drm, mut renderer)) = vulkan_device() else {
            eprintln!("skipping vulkan explicit sync: no matching DRM node");
            return;
        };
        let (_blocked_target, blocked) =
            render_offscreen(&mut renderer, Vec::new(), RenderSyncMode::BlockingFinishFallback);
        assert!(blocked.used_blocking_fallback);
        assert!(blocked.in_fence_fd.is_none());
        let (_explicit_target, explicit) =
            render_offscreen(&mut renderer, Vec::new(), RenderSyncMode::ExplicitInFence);
        assert!(!explicit.used_blocking_fallback);
        let fence = explicit.in_fence_fd.expect("explicit sync file");
        renderer
            .wait_fence(fence)
            .expect("wait for the exported fence");
    }

    fn dup_fd(fd: &OwnedFd) -> OwnedFd {
        nix::unistd::dup(fd).expect("dup sync file")
    }

    fn held_green_frame(renderer: &mut VulkanRenderer, quad: FrameElement, release: impl FnOnce()) {
        let (target, completion) =
            render_offscreen(renderer, vec![quad], RenderSyncMode::ExplicitInFence);
        let (other, _other_completion) =
            render_offscreen(renderer, Vec::new(), RenderSyncMode::ExplicitInFence);
        let fence = completion.in_fence_fd.expect("explicit fence");
        assert!(!sync_file_ready(&fence), "the render fence signaled before the acquire");
        release();
        renderer.wait_fence(fence).expect("wait for the acquire");
        assert_eq!(read_pixel(renderer, target.as_ref()), [0, 255, 0, 255]);
        drop(other);
    }

    #[test]
    fn vulkan_submit_waits_for_a_sync_file_and_a_timeline_point() {
        let Some((drm, mut renderer)) = vulkan_device() else {
            eprintln!("skipping vulkan acquire wait: no matching DRM node");
            return;
        };
        let quad = green_quad(&mut renderer);
        let blocked = BlockedSyncFile::open(&renderer.device).expect("unsignaled sync file");
        renderer
            .wait_acquire(&AcquireSync::from_sync_file(dup_fd(blocked.fd())))
            .expect("stash sync file");
        held_green_frame(&mut renderer, quad, || {
            blocked.release().expect("release the sync file");
        });
        drop(blocked);

        let quad = green_quad(&mut renderer);
        let blocked = BlockedSyncFile::open(&renderer.device).expect("timeline sync file");
        let imported = drm.kms().create_syncobj(false).expect("binary syncobj");
        drm.kms()
            .syncobj_import_sync_file(imported, blocked.fd().as_fd())
            .expect("import the sync file");
        let timeline_handle = drm.kms().create_syncobj(false).expect("timeline syncobj");
        drm.kms()
            .syncobj_timeline_transfer(timeline_handle, 1, imported, 0, 0)
            .expect("move the fence onto a timeline point");
        drm.kms().destroy_syncobj(imported).ok();
        let timeline = SyncTimeline::new(drm.clone(), timeline_handle);
        renderer
            .wait_acquire(&AcquireSync::TimelinePoint { timeline: timeline.clone(), point: 1 })
            .expect("stash timeline point");
        held_green_frame(&mut renderer, quad, || {
            blocked.release().expect("release the timeline point");
        });
    }

    #[test]
    fn vulkan_implicit_sync_tracks_a_sampled_dma_buf() {
        let Some((drm, mut renderer)) = vulkan_device() else {
            eprintln!("skipping vulkan implicit sync: no matching DRM node");
            return;
        };
        let Ok(gbm) = GbmDevice::new(&drm) else {
            eprintln!("skipping vulkan implicit sync: no gbm device");
            return;
        };
        let caps = renderer.capabilities();
        let render = caps
            .render_formats
            .iter()
            .find(|format| format.fourcc == DrmFourcc::Xrgb8888);
        let sample = caps
            .sample_formats
            .iter()
            .find(|format| format.fourcc == DrmFourcc::Xrgb8888);
        let modifiers: Vec<u64> = match (render, sample) {
            (Some(render), Some(sample)) => render
                .modifiers
                .iter()
                .copied()
                .filter(|modifier| sample.modifiers.contains(modifier))
                .collect(),
            _ => Vec::new(),
        };
        let Some(bo) = modifiers.iter().find_map(|modifier| {
            gbm.try_create_bo_with_modifiers(
                8,
                4,
                DrmFourcc::Xrgb8888,
                UseFlags::RENDERING | UseFlags::SCANOUT,
                &[crate::drm::Modifier(*modifier)],
            )
        }) else {
            eprintln!("skipping vulkan implicit sync: GBM allocated no shared buffer");
            return;
        };
        let Some(dmabuf) = bo.dmabuf() else {
            eprintln!("skipping vulkan implicit sync: buffer exported no dma-buf");
            return;
        };
        let fresh =
            crate::dmabuf::export_sync_file(&dmabuf.planes[0].fd, crate::dmabuf::DMA_BUF_SYNC_READ)
                .expect("export a fresh dma-buf");
        assert!(sync_file_ready(&fresh), "a fresh dma-buf export is already signaled");
        drop(fresh);

        let texture = renderer.import_dmabuf(dmabuf).expect("import the dma-buf");
        let blocked = BlockedSyncFile::open(&renderer.device).expect("unsignaled sync file");
        renderer
            .wait_acquire(&AcquireSync::from_sync_file(dup_fd(blocked.fd())))
            .expect("stash the acquire");
        let rect = RectI::new(0, 0, 8, 4).expect("rect");
        let quad = FrameElement::Texture {
            phase: FramePhase::Content,
            element: TextureElement {
                source: TextureSource::Texture,
                texture,
                x: 0,
                y: 0,
                width: 8,
                height: 4,
                tex_transform: Mat3::identity(),
                damage: DamageRegion::from_rect(rect),
                blend: false,
                alpha: 255,
                alpha_multiplier: u32::MAX,
                color: None,
                alpha_mode: 0,
                yuv: None,
                mask: TextureMask::None,
                explicit_sync: false,
            },
        };
        let (_target, completion) =
            render_offscreen(&mut renderer, vec![quad], RenderSyncMode::ExplicitInFence);
        let render_fence = completion.in_fence_fd.expect("explicit render fence");
        assert!(!sync_file_ready(&render_fence), "the render fence signaled early");
        let write_fence = crate::dmabuf::export_sync_file(
            &dmabuf.planes[0].fd,
            crate::dmabuf::DMA_BUF_SYNC_WRITE,
        )
        .expect("export the dma-buf write fence");
        assert!(
            !sync_file_ready(&write_fence),
            "the dma-buf became writable before the render finished"
        );
        blocked.release().expect("release the acquire");
        renderer
            .wait_fence(render_fence)
            .expect("wait for the render");
        assert!(
            sync_file_ready(&write_fence),
            "the dma-buf write fence did not follow the render fence"
        );
    }

    #[test]
    fn vulkan_draws_again_after_a_failed_submit() {
        let Some((_drm, mut renderer)) = vulkan_device() else {
            eprintln!("skipping vulkan submit recovery: no matching DRM node");
            return;
        };
        let failed = renderer
            .device
            .submit(crate::render::RendererError::RenderFailed, |_device, _command| {
                Err("injected vulkan submit failure".to_string())
            });
        assert!(failed.is_err());
        let (target, completion) =
            render_offscreen(&mut renderer, Vec::new(), RenderSyncMode::BlockingFinishFallback);
        assert!(completion.used_blocking_fallback);
        assert_eq!(read_pixel(&mut renderer, target.as_ref()), [0, 0, 0, 0]);
    }

    #[test]
    fn vulkan_drop_waits_for_an_in_flight_frame() {
        let Some((drm, mut renderer)) = vulkan_device() else {
            eprintln!("skipping vulkan in-flight drop: no matching DRM node");
            return;
        };
        let (_target, completion) =
            render_offscreen(&mut renderer, Vec::new(), RenderSyncMode::ExplicitInFence);
        assert!(completion.in_fence_fd.is_some());
        drop(completion);
        drop(renderer);
        drop(drm);
    }

    fn blur_backdrop_elements(
        renderer: &mut VulkanRenderer,
        width: i32,
        height: i32,
    ) -> Vec<FrameElement> {
        let texture = renderer
            .import_shm(ShmImage {
                bytes: &[0, 255, 0, 255],
                width: 1,
                height: 1,
                stride: 4,
                fourcc: DrmFourcc::Argb8888,
            })
            .expect("backdrop texture");
        let rect = RectI::new(0, 0, width, height).expect("backdrop rect");
        let inner = RectI::new(4, 4, (width - 8).max(1), (height - 8).max(1)).expect("inner rect");
        let ring = RoundedRing {
            outer: RootSurfaceClip::new(rect, 2, RoundingPower::default()),
            inner: RootSurfaceClip::new(inner, 1, RoundingPower::default()),
        };
        vec![
            FrameElement::Texture {
                phase: FramePhase::Content,
                element: TextureElement {
                    source: TextureSource::Texture,
                    texture,
                    x: 0,
                    y: 0,
                    width,
                    height,
                    tex_transform: Mat3::identity(),
                    damage: DamageRegion::from_rect(rect),
                    blend: false,
                    alpha: u8::MAX,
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
                    ring,
                    style: BlurVisualStyle { radius: 2, passes: 1 },
                    alpha: 200,
                },
            },
        ]
    }

    #[test]
    fn vulkan_explicit_linear_blend_with_blur_and_resize_succeeds() {
        let Some((_drm, mut renderer)) = vulkan_device() else {
            eprintln!("skipping vulkan explicit linear-blend resize: no matching DRM node");
            return;
        };
        // Warm up the lazy R16G16B16A16_SFLOAT ExtraPass (whose EffectGpu::new uploads a 1x1 dim
        // texture via a blocking queue submit) before queuing an unsignaled BlockedSyncFile.
        let mut warmup_target = renderer
            .create_offscreen_target(1, 1)
            .expect("1x1 warmup target");
        let warmup_tex = renderer
            .import_shm(ShmImage {
                bytes: &[0, 255, 0, 128],
                width: 1,
                height: 1,
                stride: 4,
                fourcc: DrmFourcc::Argb8888,
            })
            .expect("warmup texture");
        let warmup_rect = RectI::new(0, 0, 1, 1).expect("1x1 rect");
        let warmup_recipe = OutputFrameRecipe {
            elements: vec![FrameElement::Texture {
                phase: FramePhase::Content,
                element: TextureElement {
                    source: TextureSource::Texture,
                    texture: warmup_tex,
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                    tex_transform: Mat3::identity(),
                    damage: DamageRegion::from_rect(warmup_rect),
                    blend: true,
                    alpha: u8::MAX,
                    alpha_multiplier: u32::MAX,
                    color: None,
                    alpha_mode: 0,
                    yuv: None,
                    mask: TextureMask::None,
                    explicit_sync: false,
                },
            }],
        };
        let warmup_damage = DamageRegion::from_rect(warmup_rect);
        renderer
            .render(
                &mut *warmup_target,
                RenderFrame {
                    recipe: &warmup_recipe,
                    damage: &warmup_damage,
                    preserve_contents: false,
                    presentation_transform: OutputPresentationTransform::FlipY,
                    sync_mode: RenderSyncMode::BlockingFinishFallback,
                    clear_color: None,
                    blur_reference: None,
                    linear_blend: Some(TransferFunction::St2084Pq),
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .expect("warmup linear-blend pass");

        let mut target1 = renderer
            .create_offscreen_target(16, 16)
            .expect("16x16 target");
        let recipe1 = OutputFrameRecipe { elements: blur_backdrop_elements(&mut renderer, 16, 16) };
        let damage1 = DamageRegion::from_rect(RectI::new(0, 0, 16, 16).expect("16x16 damage"));

        let mut target2 = renderer
            .create_offscreen_target(24, 16)
            .expect("24x16 target");
        let recipe2 = OutputFrameRecipe { elements: blur_backdrop_elements(&mut renderer, 24, 16) };
        let damage2 = DamageRegion::from_rect(RectI::new(0, 0, 24, 16).expect("24x16 damage"));

        let blocked = BlockedSyncFile::open(&renderer.device).expect("unsignaled sync file");
        renderer
            .wait_acquire(&AcquireSync::from_sync_file(dup_fd(blocked.fd())))
            .expect("stash acquire sync file");

        let completion1 = renderer
            .render(
                &mut *target1,
                RenderFrame {
                    recipe: &recipe1,
                    damage: &damage1,
                    preserve_contents: false,
                    presentation_transform: OutputPresentationTransform::FlipY,
                    sync_mode: RenderSyncMode::ExplicitInFence,
                    clear_color: None,
                    blur_reference: None,
                    linear_blend: Some(TransferFunction::St2084Pq),
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .expect("render 16x16 linear-blend frame");
        let fence1 = completion1.in_fence_fd.expect("explicit fence 1");
        assert!(!sync_file_ready(&fence1), "frame 1 should still be in flight");

        let completion2 = renderer
            .render(
                &mut *target2,
                RenderFrame {
                    recipe: &recipe2,
                    damage: &damage2,
                    preserve_contents: false,
                    presentation_transform: OutputPresentationTransform::FlipY,
                    sync_mode: RenderSyncMode::ExplicitInFence,
                    clear_color: None,
                    blur_reference: None,
                    linear_blend: Some(TransferFunction::St2084Pq),
                    supersample: None,
                    supersample_damage: None,
                },
            )
            .expect("render 24x16 linear-blend frame while frame 1 is in flight");
        let fence2 = completion2.in_fence_fd.expect("explicit fence 2");

        blocked.release().expect("release blocked sync file");
        renderer.wait_fence(fence1).expect("wait fence 1");
        renderer.wait_fence(fence2).expect("wait fence 2");
        renderer.reap();
        assert!(renderer.pending_frames.is_empty());
    }

    #[test]
    fn vulkan_ten_bit_scanout_blur_succeeds() {
        let Some(mut setup) = setup() else {
            eprintln!("skipping vulkan 10-bit scanout blur: no matching DRM node");
            return;
        };
        let render_modifiers = setup
            .renderer
            .capabilities()
            .render_formats
            .iter()
            .find(|format| format.fourcc == DrmFourcc::Xrgb2101010)
            .map(|format| format.modifiers.clone())
            .unwrap_or_default();
        let Some(bo) = render_modifiers.iter().find_map(|modifier| {
            setup.gbm.try_create_bo_with_modifiers(
                16,
                16,
                DrmFourcc::Xrgb2101010,
                UseFlags::RENDERING | UseFlags::SCANOUT,
                &[crate::drm::Modifier(*modifier)],
            )
        }) else {
            eprintln!("skipping vulkan 10-bit scanout blur: Xrgb2101010 scanout not supported");
            return;
        };
        let dmabuf = bo.dmabuf().expect("10-bit scanout dma-buf");
        let mut target = setup
            .renderer
            .import_output_target(dmabuf)
            .expect("import 10-bit output target");
        let rect = RectI::new(0, 0, 16, 16).expect("16x16 rect");
        let inner = RectI::new(4, 4, 8, 8).expect("inner rect");
        let texture = setup
            .renderer
            .import_shm(ShmImage {
                bytes: &[0, 255, 0, 255],
                width: 1,
                height: 1,
                stride: 4,
                fourcc: DrmFourcc::Argb8888,
            })
            .expect("10-bit backdrop texture");
        let recipe = OutputFrameRecipe {
            elements: vec![
                FrameElement::Texture {
                    phase: FramePhase::Content,
                    element: TextureElement {
                        source: TextureSource::Texture,
                        texture,
                        x: 0,
                        y: 0,
                        width: 16,
                        height: 16,
                        tex_transform: Mat3::identity(),
                        damage: DamageRegion::from_rect(rect),
                        blend: false,
                        alpha: u8::MAX,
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
                        ring: RoundedRing {
                            outer: RootSurfaceClip::new(rect, 2, RoundingPower::default()),
                            inner: RootSurfaceClip::new(inner, 1, RoundingPower::default()),
                        },
                        style: BlurVisualStyle { radius: 2, passes: 1 },
                        alpha: 200,
                    },
                },
            ],
        };
        let damage = DamageRegion::from_rect(rect);
        setup
            .renderer
            .render(
                &mut *target,
                RenderFrame {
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
                },
            )
            .expect("10-bit scanout blur render");
    }

    #[test]
    fn vulkan_non_bpp_aligned_shm_stride_uploads_and_reads_back() {
        let Some((_drm, mut renderer)) = vulkan_device() else {
            eprintln!("skipping vulkan non-bpp-aligned SHM stride: no matching DRM node");
            return;
        };
        let bytes: [u8; 28] = [
            10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 0xaa, 0xbb, 15, 25, 35, 255, 45, 55,
            65, 255, 75, 85, 95, 255, 0xcc, 0xdd,
        ];
        let texture = renderer
            .import_shm(ShmImage {
                bytes: &bytes,
                width: 3,
                height: 2,
                stride: 14,
                fourcc: DrmFourcc::Argb8888,
            })
            .expect("non-bpp-aligned SHM import");
        let mut target = renderer.create_offscreen_target(3, 2).expect("3x2 target");
        let rect = RectI::new(0, 0, 3, 2).expect("3x2 rect");
        let recipe = OutputFrameRecipe {
            elements: vec![FrameElement::Texture {
                phase: FramePhase::Content,
                element: TextureElement {
                    source: TextureSource::Texture,
                    texture,
                    x: 0,
                    y: 0,
                    width: 3,
                    height: 2,
                    tex_transform: Mat3::identity(),
                    damage: DamageRegion::from_rect(rect),
                    blend: false,
                    alpha: u8::MAX,
                    alpha_multiplier: u32::MAX,
                    color: None,
                    alpha_mode: 0,
                    yuv: None,
                    mask: TextureMask::None,
                    explicit_sync: false,
                },
            }],
        };
        let damage = DamageRegion::from_rect(rect);
        renderer
            .render(
                &mut *target,
                RenderFrame {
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
                },
            )
            .expect("render non-bpp-aligned SHM");
        let mut pixels = [0_u8; 24];
        renderer
            .readback(&*target, rect, 12, &mut pixels)
            .expect("readback 3x2 target");
        assert_eq!(&pixels[0..12], &bytes[0..12]);
        assert_eq!(&pixels[12..24], &bytes[14..26]);
    }

    #[test]
    fn vulkan_oversize_shm_upload_fails_before_image_creation() {
        let Some((_drm, mut renderer)) = vulkan_device() else {
            eprintln!("skipping vulkan oversize SHM upload: no matching DRM node");
            return;
        };
        assert!(renderer.accepts_shm_format(DrmFourcc::Argb8888));
        assert!(!renderer.accepts_shm_format(DrmFourcc::Nv12));
        let max = renderer.device.formats.shm_max[&vk::Format::B8G8R8A8_UNORM];
        if max.width <= 65_536 {
            let width = max.width as i32 + 1;
            let stride = (max.width as usize + 1) * 4;
            let bytes = vec![0_u8; stride];
            let err = renderer
                .import_shm(ShmImage {
                    bytes: &bytes,
                    width,
                    height: 1,
                    stride,
                    fourcc: DrmFourcc::Argb8888,
                })
                .unwrap_err();
            assert_eq!(err, RendererError::UploadFailed);
        }
    }

    #[test]
    fn vulkan_descriptor_pool_grows_past_initial_capacity() {
        let Some((_drm, mut renderer)) = vulkan_device() else {
            eprintln!("skipping vulkan descriptor pool growth: no matching DRM node");
            return;
        };
        let texture = renderer
            .import_shm(ShmImage {
                bytes: &[0, 255, 0, 255],
                width: 1,
                height: 1,
                stride: 4,
                fourcc: DrmFourcc::Argb8888,
            })
            .expect("1x1 SHM texture");
        let rect = RectI::new(0, 0, 1, 1).expect("1x1 rect");
        let elements = (0..1100)
            .map(|_| FrameElement::Texture {
                phase: FramePhase::Content,
                element: TextureElement {
                    source: TextureSource::Texture,
                    texture: Rc::clone(&texture),
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                    tex_transform: Mat3::identity(),
                    damage: DamageRegion::from_rect(rect),
                    blend: false,
                    alpha: u8::MAX,
                    alpha_multiplier: u32::MAX,
                    color: None,
                    alpha_mode: 0,
                    yuv: None,
                    mask: TextureMask::None,
                    explicit_sync: false,
                },
            })
            .collect();
        let (_target, completion) =
            render_offscreen(&mut renderer, elements, RenderSyncMode::ExplicitInFence);
        let fence = completion.in_fence_fd.expect("explicit fence");
        renderer.wait_fence(fence).expect("wait grown-pool fence");
        renderer.reap();
        assert!(renderer.pending_frames.is_empty());
    }

    #[test]
    fn vulkan_async_target_drop_does_not_block_on_unsignaled_explicit_frame() {
        let Some((_drm, mut renderer)) = vulkan_device() else {
            eprintln!("skipping vulkan async target drop: no matching DRM node");
            return;
        };
        let blocked = BlockedSyncFile::open(&renderer.device).expect("unsignaled sync file");
        renderer
            .wait_acquire(&AcquireSync::from_sync_file(dup_fd(blocked.fd())))
            .expect("stash sync file");
        let (target, completion) =
            render_offscreen(&mut renderer, Vec::new(), RenderSyncMode::ExplicitInFence);
        let fence = completion.in_fence_fd.expect("explicit fence");
        assert!(!sync_file_ready(&fence), "render fence signaled before acquire release");
        drop(target);
        assert!(!sync_file_ready(&fence), "target drop must not wait for in-flight frame");
        blocked.release().expect("release blocked sync file");
        renderer.wait_fence(fence).expect("wait explicit frame");
        renderer.reap();
        assert!(renderer.pending_frames.is_empty());
    }

    #[test]
    fn vulkan_device_lost_latch_releases_pending_frames_and_rejects_calls() {
        let Some((_drm, mut renderer)) = vulkan_device() else {
            eprintln!("skipping vulkan device_lost latch: no matching DRM node");
            return;
        };
        let (_target, completion) =
            render_offscreen(&mut renderer, Vec::new(), RenderSyncMode::ExplicitInFence);
        assert_eq!(renderer.pending_frames.len(), 1);
        let fence = completion.in_fence_fd.expect("explicit fence");
        crate::sync::wait_sync_file_cpu(fence.as_fd()).expect("wait explicit frame");
        assert_eq!(renderer.pending_frames.len(), 1);

        renderer.device.mark_device_lost("test loss");
        assert_eq!(
            renderer.upload_rgba(&[0, 0, 0, 255], 1, 1).unwrap_err(),
            RendererError::DeviceLost
        );
        assert_eq!(renderer.create_offscreen_target(1, 1).unwrap_err(), RendererError::DeviceLost);
        assert_eq!(
            renderer.wait_acquire(&AcquireSync::None).unwrap_err(),
            RendererError::DeviceLost
        );
        assert!(renderer.pending_frames.is_empty());
        drop(renderer);
    }

    #[test]
    fn vulkan_import_sync_file_error_closes_fd_without_leaking() {
        let Some((_drm, renderer)) = vulkan_device() else {
            eprintln!("skipping vulkan import_sync_file error fd check: no matching DRM node");
            return;
        };
        let (pipe_fd, _write_fd) = nix::unistd::pipe().expect("pipe");
        let Err((_error, returned_fd)) = sync::import_sync_file(&renderer.device, pipe_fd) else {
            panic!("pipe fd should fail sync-file import");
        };
        assert!(nix::fcntl::fcntl(returned_fd.as_fd(), nix::fcntl::FcntlArg::F_GETFD).is_ok());
        drop(returned_fd);
    }

    #[test]
    fn vulkan_deferred_shm_partial_upload_and_explicit_sync_skip() {
        let Some((drm, mut renderer)) = vulkan_device() else {
            eprintln!("skipping vulkan deferred SHM / explicit sync: no matching DRM node");
            return;
        };

        // 1. Deferred full + partial SHM upload via import_shm_cached + render.
        let key = ShmTextureKey::next();
        assert_eq!(renderer.cached_shm_revision(key), None);

        let mut pixels = vec![0u8; 4 * 4 * 4];
        for px in pixels.chunks_exact_mut(4) {
            px.copy_from_slice(&[255, 0, 0, 255]); // BGRA blue
        }
        let tex1 = renderer
            .import_shm_cached(
                key,
                1,
                ShmImage {
                    bytes: &pixels,
                    width: 4,
                    height: 4,
                    stride: 16,
                    fourcc: DrmFourcc::Argb8888,
                },
                ShmUploadDamage::Full,
            )
            .expect("initial cached SHM import");
        assert_eq!(renderer.cached_shm_revision(key), Some(1));
        assert_eq!(renderer.pending_shm_uploads.len(), 1);

        let mut target = renderer.create_offscreen_target(4, 4).expect("4x4 target");
        let full_rect = RectI::new(0, 0, 4, 4).unwrap();
        let make_quad =
            |texture: Rc<dyn crate::render::Texture>, explicit_sync: bool| FrameElement::Texture {
                phase: FramePhase::Content,
                element: TextureElement {
                    source: TextureSource::Texture,
                    texture,
                    x: 0,
                    y: 0,
                    width: 4,
                    height: 4,
                    tex_transform: Mat3::identity(),
                    damage: DamageRegion::from_rect(full_rect),
                    blend: false,
                    alpha: u8::MAX,
                    alpha_multiplier: u32::MAX,
                    color: None,
                    alpha_mode: 0,
                    yuv: None,
                    mask: TextureMask::None,
                    explicit_sync,
                },
            };
        let recipe = OutputFrameRecipe { elements: vec![make_quad(Rc::clone(&tex1), false)] };
        let damage = DamageRegion::from_rect(full_rect);
        renderer
            .render(
                &mut *target,
                RenderFrame {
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
                },
            )
            .expect("render initial SHM");
        assert!(renderer.pending_shm_uploads.is_empty());

        let mut read = vec![0u8; 4 * 4 * 4];
        renderer
            .readback(&*target, full_rect, 16, &mut read)
            .expect("readback initial SHM");
        assert!(read.chunks_exact(4).all(|px| px == [255, 0, 0, 255]));

        // Mutate CPU buffer at (0,0) (undamaged!) and inside (1,1,2,2) (damaged).
        pixels[0..4].copy_from_slice(&[1, 2, 3, 255]);
        let off_1_1 = (1 * 4 + 1) * 4;
        pixels[off_1_1..off_1_1 + 4].copy_from_slice(&[0, 255, 0, 255]);
        let off_2_2 = (2 * 4 + 2) * 4;
        pixels[off_2_2..off_2_2 + 4].copy_from_slice(&[0, 0, 255, 255]);

        let dmg_rect = RectI::new(1, 1, 2, 2).unwrap();
        let tex2 = renderer
            .import_shm_cached(
                key,
                2,
                ShmImage {
                    bytes: &pixels,
                    width: 4,
                    height: 4,
                    stride: 16,
                    fourcc: DrmFourcc::Argb8888,
                },
                ShmUploadDamage::Partial(&[dmg_rect]),
            )
            .expect("partial cached SHM import");
        assert!(Rc::ptr_eq(&tex1, &tex2));
        assert_eq!(renderer.cached_shm_revision(key), Some(2));
        assert_eq!(renderer.pending_shm_uploads.len(), 1);

        let tex3 = renderer
            .import_shm_cached(
                key,
                2,
                ShmImage {
                    bytes: &pixels,
                    width: 4,
                    height: 4,
                    stride: 16,
                    fourcc: DrmFourcc::Argb8888,
                },
                ShmUploadDamage::None,
            )
            .expect("no-op cached SHM import");
        assert!(Rc::ptr_eq(&tex1, &tex3));
        assert_eq!(renderer.pending_shm_uploads.len(), 1);

        renderer
            .render(
                &mut *target,
                RenderFrame {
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
                },
            )
            .expect("render partial SHM");
        assert!(renderer.pending_shm_uploads.is_empty());

        renderer
            .readback(&*target, full_rect, 16, &mut read)
            .expect("readback partial SHM");
        // Undamaged pixel (0,0) kept its old GPU blue color; damaged pixels updated.
        assert_eq!(&read[0..4], &[255, 0, 0, 255]);
        assert_eq!(&read[off_1_1..off_1_1 + 4], &[0, 255, 0, 255]);
        assert_eq!(&read[off_2_2..off_2_2 + 4], &[0, 0, 255, 255]);

        renderer.invalidate_shm(key);
        assert_eq!(renderer.cached_shm_revision(key), None);
        drop(recipe);
        drop(tex1);
        drop(tex2);
        drop(tex3);

        // 2. D17 strong dma-buf LRU cache, non-caching test_import_dmabuf, invalidate_dmabuf,
        //    and explicit_sync: true skipping implicit DMA_BUF_SYNC_READ attachment.
        let Ok(gbm) = GbmDevice::new(&drm) else {
            eprintln!("skipping vulkan explicit_sync / dmabuf cache part: no gbm device");
            return;
        };
        let caps = renderer.capabilities();
        let sample = caps
            .sample_formats
            .iter()
            .find(|format| format.fourcc == DrmFourcc::Xrgb8888);
        let Some(bo) = sample.and_then(|s| {
            s.modifiers.iter().find_map(|modifier| {
                gbm.try_create_bo_with_modifiers(
                    4,
                    4,
                    DrmFourcc::Xrgb8888,
                    UseFlags::RENDERING,
                    &[crate::drm::Modifier(*modifier)],
                )
            })
        }) else {
            eprintln!("skipping vulkan explicit_sync / dmabuf cache part: no GBM BO");
            return;
        };
        let Some(dmabuf) = bo.dmabuf() else {
            eprintln!("skipping vulkan explicit_sync / dmabuf cache part: no dma-buf");
            return;
        };

        renderer
            .test_import_dmabuf(dmabuf)
            .expect("test_import_dmabuf");
        assert!(renderer.dmabuf_textures.peek(&dmabuf.id).is_none());

        let dmabuf_tex = renderer
            .import_dmabuf(dmabuf)
            .expect("import_dmabuf into LRU");
        let dmabuf_weak = Rc::downgrade(&dmabuf_tex);

        // Verify explicit_sync: true keeps foreign_images (for queue ownership barriers)
        // while keeping foreign_textures empty (skipping implicit_read_waits / attach_implicit_read_fence).
        let mut foreign_images = Vec::new();
        let mut foreign_textures = Vec::new();
        super::draw::record_foreign_texture_sync(
            renderer.device.device_id(),
            &dmabuf_tex,
            true,
            &mut foreign_images,
            &mut foreign_textures,
        );
        assert_eq!(foreign_images.len(), 1);
        assert!(foreign_textures.is_empty());

        // If a subsequent element samples the same dma-buf without explicit_sync,
        // foreign_textures records it once while foreign_images stays deduplicated.
        super::draw::record_foreign_texture_sync(
            renderer.device.device_id(),
            &dmabuf_tex,
            false,
            &mut foreign_images,
            &mut foreign_textures,
        );
        assert_eq!(foreign_images.len(), 1);
        assert_eq!(foreign_textures.len(), 1);
        drop(foreign_textures);
        drop(foreign_images);

        let quad = make_quad(Rc::clone(&dmabuf_tex), true);
        drop(dmabuf_tex);
        assert!(dmabuf_weak.upgrade().is_some(), "strong LRU retains dma-buf texture");

        let (_target2, completion) =
            render_offscreen(&mut renderer, vec![quad], RenderSyncMode::ExplicitInFence);
        let render_fence = completion.in_fence_fd.expect("explicit render fence");
        renderer.wait_fence(render_fence).expect("wait render");
        renderer.reap();
        assert!(renderer.pending_frames.is_empty());

        renderer.invalidate_dmabuf(dmabuf.id);
        assert!(dmabuf_weak.upgrade().is_none(), "invalidate_dmabuf drops cached texture");
    }

    #[test]
    fn vulkan_pools_recycle_ubo_blur_descriptors_and_sync_across_frames() {
        let Some((_drm, mut renderer)) = vulkan_device() else {
            eprintln!("skipping vulkan pooling test: no matching DRM node");
            return;
        };
        let mut target = renderer
            .create_offscreen_target(16, 16)
            .expect("16x16 offscreen target");
        let recipe = OutputFrameRecipe { elements: blur_backdrop_elements(&mut renderer, 16, 16) };
        let rect = RectI::new(0, 0, 16, 16).expect("16x16 rect");
        let damage = DamageRegion::from_rect(rect);

        let mut baseline: Option<Vec<u8>> = None;
        for frame_idx in 0..3 {
            let completion = renderer
                .render(
                    &mut *target,
                    RenderFrame {
                        recipe: &recipe,
                        damage: &damage,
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
                .expect("render pooled explicit frame");
            let fence_fd = completion.in_fence_fd.expect("explicit fence");
            renderer.wait_fence(fence_fd).expect("wait sync_fd");
            // Explicitly wait on the pending frame's vk::Fence before reap() so
            // vkGetFenceStatus == VK_SUCCESS without racing sync_fd POLLIN.
            let fences: Vec<vk::Fence> = renderer
                .pending_frames
                .iter()
                .map(super::device::PendingFrame::fence)
                .collect();
            if !fences.is_empty() {
                unsafe {
                    renderer.device.device.wait_for_fences(
                        &fences,
                        true,
                        super::device::FENCE_WAIT_TIMEOUT_NS,
                    )
                }
                .expect("wait pending vk fences");
            }
            renderer.reap();
            assert!(
                renderer.pending_frames.is_empty(),
                "frame {frame_idx} did not reap after fence wait"
            );
            assert!(
                renderer.draw.free_ubo_slabs_len() >= 1,
                "frame {frame_idx}: expected pooled UBO slab"
            );
            assert_eq!(
                renderer.draw.blur_pool_len(),
                1,
                "frame {frame_idx}: expected reused blur scratch pool entry"
            );
            assert!(
                renderer.device.free_fences_len() >= 1,
                "frame {frame_idx}: expected pooled fence"
            );
            assert!(
                renderer.device.free_export_semaphores_len() >= 1,
                "frame {frame_idx}: expected pooled export semaphore"
            );
            assert!(
                renderer.device.free_descriptor_pools_len() >= 1,
                "frame {frame_idx}: expected pooled descriptor pool"
            );

            let mut pixels = vec![0_u8; 16 * 16 * 4];
            renderer
                .readback(&*target, rect, 16 * 4, &mut pixels)
                .expect("readback pooled frame");
            if let Some(expected) = &baseline {
                assert_eq!(&pixels, expected, "frame {frame_idx} pixels diverged");
            } else {
                baseline = Some(pixels);
            }
        }
        drop(target);
        drop(renderer);
    }

    fn wait_cpu_job_outcome(
        worker: &crate::cpu_worker::CpuWorker,
        job_id: crate::cpu_worker::CpuJobId,
    ) -> crate::cpu_worker::CpuJobOutcome {
        let fd = worker.eventfd_raw();
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        loop {
            for completion in worker.drain_completions() {
                if completion.id == job_id {
                    return completion.outcome;
                }
            }
            let rc = unsafe { libc::poll(&mut pfd, 1, 5_000) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                panic!("poll(eventfd) failed: {err}");
            }
            assert_eq!(rc, 1, "timed out waiting for CpuWorker completion");
            let mut buf = [0u8; 8];
            loop {
                let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
                if n < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    if err.kind() == std::io::ErrorKind::WouldBlock {
                        break;
                    }
                    panic!("read(eventfd) failed: {err}");
                }
                break;
            }
        }
    }

    fn drive_async_shm_upload(
        renderer: &mut VulkanRenderer,
        worker: &crate::cpu_worker::CpuWorker,
        transfer_id: crate::render::AsyncShmTransferId,
        request: crate::render::AsyncShmUploadRequest,
    ) {
        let mut pending_sync_file: Option<OwnedFd> = None;
        let mut pending_cpu_job: Option<crate::cpu_worker::CpuJobId> = None;
        let mut step = renderer.begin_async_shm_upload(transfer_id, request);
        loop {
            match step {
                crate::render::AsyncShmStep::Ready => {
                    assert!(pending_sync_file.is_none());
                    assert!(pending_cpu_job.is_none());
                    return;
                }
                crate::render::AsyncShmStep::Pending(pending) => {
                    if let Some(fd) = pending.sync_file {
                        assert!(pending_sync_file.is_none());
                        pending_sync_file = Some(fd);
                    }
                    if let Some(job) = pending.cpu_job {
                        assert!(pending_cpu_job.is_none());
                        let handle = worker.submit(job);
                        pending_cpu_job = Some(handle.id());
                    }
                    assert!(pending_sync_file.is_some() || pending_cpu_job.is_some());
                }
                crate::render::AsyncShmStep::Waiting => {
                    assert!(pending_sync_file.is_some() || pending_cpu_job.is_some());
                }
                crate::render::AsyncShmStep::Failed(err) => {
                    panic!("async SHM upload {transfer_id:?} failed: {err:?}");
                }
            }

            if let Some(fd) = pending_sync_file.take() {
                crate::sync::wait_sync_file_cpu(fd.as_fd()).expect("wait async SHM sync_file");
                step = renderer.advance_async_shm_upload(
                    transfer_id,
                    crate::render::AsyncShmEvent::SyncFileReady { ok: true },
                );
            } else if let Some(job_id) = pending_cpu_job.take() {
                let outcome = wait_cpu_job_outcome(worker, job_id);
                step = renderer.advance_async_shm_upload(
                    transfer_id,
                    crate::render::AsyncShmEvent::CpuJobDone(outcome),
                );
            } else {
                unreachable!("verified at least one pending wait token");
            }
        }
    }

    fn make_async_shm_request(
        key: ShmTextureKey,
        pixels: &[u8],
        width: usize,
        height: usize,
        damage: crate::render::AsyncShmDamage,
    ) -> crate::render::AsyncShmUploadRequest {
        let mem = crate::wayland_objects::wl_shm_pool::shared_memory_from_bytes(pixels);
        let backing = mem.read_backing(0, pixels.len());
        crate::render::AsyncShmUploadRequest {
            key,
            tag: 1,
            desc: crate::buffer_content::ShmReadDesc {
                backing,
                width,
                height,
                stride: width * 4,
                bpp: 4,
            },
            fourcc: DrmFourcc::Argb8888,
            damage,
            udmabuf: None,
        }
    }

    #[test]
    fn vulkan_async_shm_roundtrip_if_gpu_available() {
        let Some((_drm, mut renderer)) = vulkan_device() else {
            eprintln!("skipping vulkan async SHM roundtrip: no matching DRM node");
            return;
        };
        assert!(renderer.supports_async_shm());

        let worker = crate::cpu_worker::CpuWorker::new(1).expect("cpu worker");
        let key = ShmTextureKey::next();
        assert_eq!(renderer.cached_shm_revision(key), None);

        let mut pixels = vec![0u8; 4 * 4 * 4];
        for px in pixels.chunks_exact_mut(4) {
            px.copy_from_slice(&[255, 0, 0, 255]); // BGRA blue
        }
        let full_rect = RectI::new(0, 0, 4, 4).unwrap();
        let mut target = renderer.create_offscreen_target(4, 4).expect("4x4 target");

        let make_quad = |texture: Rc<dyn crate::render::Texture>| FrameElement::Texture {
            phase: FramePhase::Content,
            element: TextureElement {
                source: TextureSource::Texture,
                texture,
                x: 0,
                y: 0,
                width: 4,
                height: 4,
                tex_transform: Mat3::identity(),
                damage: DamageRegion::from_rect(full_rect),
                blend: false,
                alpha: u8::MAX,
                alpha_multiplier: u32::MAX,
                color: None,
                alpha_mode: 0,
                yuv: None,
                mask: TextureMask::None,
                explicit_sync: false,
            },
        };

        // 1. Full upload -> commit_async_shm_front -> cached_shm_revision + None hit -> render.
        drive_async_shm_upload(
            &mut renderer,
            &worker,
            crate::render::AsyncShmTransferId(1),
            make_async_shm_request(key, &pixels, 4, 4, crate::render::AsyncShmDamage::Full),
        );
        renderer.commit_async_shm_front(key, 1, &[], true);
        assert_eq!(renderer.cached_shm_revision(key), Some(1));

        let tex1 = renderer
            .import_shm_cached(
                key,
                1,
                ShmImage {
                    bytes: &pixels,
                    width: 4,
                    height: 4,
                    stride: 16,
                    fourcc: DrmFourcc::Argb8888,
                },
                ShmUploadDamage::None,
            )
            .expect("cached async SHM hit rev 1");
        assert!(renderer.pending_shm_uploads.is_empty());

        let recipe1 = OutputFrameRecipe { elements: vec![make_quad(Rc::clone(&tex1))] };
        let damage = DamageRegion::from_rect(full_rect);
        let completion1 = renderer
            .render(
                &mut *target,
                RenderFrame {
                    recipe: &recipe1,
                    damage: &damage,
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
            .expect("render async SHM rev 1");
        let fence1 = completion1.in_fence_fd.expect("explicit fence rev 1");
        renderer.wait_fence(fence1).expect("wait fence rev 1");
        drop(recipe1);
        drop(tex1);

        let mut read = vec![0u8; 4 * 4 * 4];
        renderer
            .readback(&*target, full_rect, 16, &mut read)
            .expect("readback rev 1");
        assert!(read.chunks_exact(4).all(|px| px == [255, 0, 0, 255]));

        // 2. Partial upload rev 2 (allocates second slot) -> commit -> render.
        let off_1_1 = (4 + 1) * 4;
        pixels[off_1_1..off_1_1 + 4].copy_from_slice(&[0, 255, 0, 255]); // green
        let off_2_2 = (2 * 4 + 2) * 4;
        pixels[off_2_2..off_2_2 + 4].copy_from_slice(&[0, 0, 255, 255]); // red
        let d2 = RectI::new(1, 1, 2, 2).unwrap();
        drive_async_shm_upload(
            &mut renderer,
            &worker,
            crate::render::AsyncShmTransferId(2),
            make_async_shm_request(
                key,
                &pixels,
                4,
                4,
                crate::render::AsyncShmDamage::Partial(vec![d2]),
            ),
        );
        renderer.commit_async_shm_front(key, 2, &[d2], false);
        assert_eq!(renderer.cached_shm_revision(key), Some(2));

        let tex2 = renderer
            .import_shm_cached(
                key,
                2,
                ShmImage {
                    bytes: &pixels,
                    width: 4,
                    height: 4,
                    stride: 16,
                    fourcc: DrmFourcc::Argb8888,
                },
                ShmUploadDamage::None,
            )
            .expect("cached async SHM hit rev 2");
        let recipe2 = OutputFrameRecipe { elements: vec![make_quad(Rc::clone(&tex2))] };
        renderer
            .render(
                &mut *target,
                RenderFrame {
                    recipe: &recipe2,
                    damage: &damage,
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
            .expect("render async SHM rev 2");
        drop(recipe2);
        drop(tex2);
        renderer
            .readback(&*target, full_rect, 16, &mut read)
            .expect("readback rev 2");
        assert_eq!(&read[0..4], &[255, 0, 0, 255]);
        assert_eq!(&read[off_1_1..off_1_1 + 4], &[0, 255, 0, 255]);
        assert_eq!(&read[off_2_2..off_2_2 + 4], &[0, 0, 255, 255]);

        // 3. Partial upload rev 3 into slot 1, committed WITHOUT rendering so slot 1 remains in
        //    `QueueOwnership::ReleasedToGraphics` on GPUs with a distinct transfer queue.
        let off_0_3 = (3 * 4) * 4;
        pixels[off_0_3..off_0_3 + 4].copy_from_slice(&[255, 255, 0, 255]); // cyan
        let d3 = RectI::new(0, 3, 1, 1).unwrap();
        drive_async_shm_upload(
            &mut renderer,
            &worker,
            crate::render::AsyncShmTransferId(3),
            make_async_shm_request(
                key,
                &pixels,
                4,
                4,
                crate::render::AsyncShmDamage::Partial(vec![d3]),
            ),
        );
        renderer.commit_async_shm_front(key, 3, &[d3], false);
        assert_eq!(renderer.cached_shm_revision(key), Some(3));

        // 4. Partial upload rev 4 into slot 2 -> commit demotes unrendered slot 1 back to `back`.
        let off_3_0 = 3 * 4;
        pixels[off_3_0..off_3_0 + 4].copy_from_slice(&[0, 255, 255, 255]); // yellow
        let d4 = RectI::new(3, 0, 1, 1).unwrap();
        drive_async_shm_upload(
            &mut renderer,
            &worker,
            crate::render::AsyncShmTransferId(4),
            make_async_shm_request(
                key,
                &pixels,
                4,
                4,
                crate::render::AsyncShmDamage::Partial(vec![d4]),
            ),
        );
        renderer.commit_async_shm_front(key, 4, &[d4], false);
        assert_eq!(renderer.cached_shm_revision(key), Some(4));

        if renderer.device.distinct_transfer_queue_family.is_some() {
            let back_ownership = renderer
                .async_shm
                .surfaces
                .peek(&key)
                .and_then(|s| s.slots.back.texture.as_ref())
                .expect("demoted back slot texture")
                .ownership()
                .get();
            assert_eq!(back_ownership, super::texture::QueueOwnership::ReleasedToGraphics);
        }

        // 5. Partial upload rev 5 targeting `back` while it is `ReleasedToGraphics`.
        let off_3_3 = (3 * 4 + 3) * 4;
        pixels[off_3_3..off_3_3 + 4].copy_from_slice(&[255, 0, 255, 255]); // magenta
        let d5 = RectI::new(3, 3, 1, 1).unwrap();
        drive_async_shm_upload(
            &mut renderer,
            &worker,
            crate::render::AsyncShmTransferId(5),
            make_async_shm_request(
                key,
                &pixels,
                4,
                4,
                crate::render::AsyncShmDamage::Partial(vec![d5]),
            ),
        );
        renderer.commit_async_shm_front(key, 5, &[d5], false);
        assert_eq!(renderer.cached_shm_revision(key), Some(5));

        let tex5 = renderer
            .import_shm_cached(
                key,
                5,
                ShmImage {
                    bytes: &pixels,
                    width: 4,
                    height: 4,
                    stride: 16,
                    fourcc: DrmFourcc::Argb8888,
                },
                ShmUploadDamage::None,
            )
            .expect("cached async SHM hit rev 5");
        assert!(renderer.pending_shm_uploads.is_empty());

        let recipe5 = OutputFrameRecipe { elements: vec![make_quad(Rc::clone(&tex5))] };
        let completion5 = renderer
            .render(
                &mut *target,
                RenderFrame {
                    recipe: &recipe5,
                    damage: &damage,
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
            .expect("render async SHM rev 5");
        let fence5 = completion5.in_fence_fd.expect("explicit fence rev 5");
        renderer.wait_fence(fence5).expect("wait fence rev 5");
        drop(recipe5);
        drop(tex5);

        renderer
            .readback(&*target, full_rect, 16, &mut read)
            .expect("readback rev 5");
        assert_eq!(&read[0..4], &[255, 0, 0, 255]);
        assert_eq!(&read[off_1_1..off_1_1 + 4], &[0, 255, 0, 255]);
        assert_eq!(&read[off_2_2..off_2_2 + 4], &[0, 0, 255, 255]);
        assert_eq!(&read[off_0_3..off_0_3 + 4], &[255, 255, 0, 255]);
        assert_eq!(&read[off_3_0..off_3_0 + 4], &[0, 255, 255, 255]);
        assert_eq!(&read[off_3_3..off_3_3 + 4], &[255, 0, 255, 255]);

        renderer.invalidate_shm(key);
        assert_eq!(renderer.cached_shm_revision(key), None);
        assert!(renderer.async_shm.surfaces.peek(&key).is_none());
    }

    fn sealed_shm_content(
        name: &str,
        sub_offset: usize,
        width: usize,
        height: usize,
        stride: usize,
        pixel_bytes: &[u8],
    ) -> Rc<crate::buffer_content::BufferContent> {
        use std::os::fd::{AsRawFd, FromRawFd};

        let page_size = crate::udmabuf::host_page_size();
        let mem_len = (sub_offset + stride * height).next_multiple_of(page_size);
        let mut mem_bytes = vec![0u8; mem_len];
        mem_bytes[sub_offset..sub_offset + pixel_bytes.len()].copy_from_slice(pixel_bytes);

        let cname = std::ffi::CString::new(name).unwrap();
        let raw_fd = unsafe {
            libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING)
        };
        assert!(raw_fd >= 0);
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        assert_eq!(unsafe { libc::ftruncate(fd.as_raw_fd(), mem_len as libc::off_t) }, 0);
        let mut written = 0;
        while written < mem_bytes.len() {
            let n = unsafe {
                libc::pwrite(
                    fd.as_raw_fd(),
                    mem_bytes[written..].as_ptr().cast(),
                    mem_bytes.len() - written,
                    written as libc::off_t,
                )
            };
            assert!(n > 0);
            written += n as usize;
        }
        assert_eq!(
            unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) },
            0
        );

        let mem =
            crate::wayland_objects::wl_shm_pool::SharedMemory::try_mmap(fd.as_raw_fd(), mem_len)
                .unwrap();
        crate::buffer_content::BufferContent::new_shm(
            sub_offset as i32,
            width as i32,
            height as i32,
            stride as i32,
            crate::drm::ARGB8888,
            mem,
        )
        .unwrap()
    }

    #[test]
    fn vulkan_udmabuf_dma_roundtrip_if_available() {
        let Some((_drm, mut renderer)) = vulkan_device() else {
            eprintln!("skipping vulkan udmabuf roundtrip: no matching DRM node");
            return;
        };

        let width = 4usize;
        let height = 4usize;
        let stride = width * 4;
        let mut pixels = vec![0u8; stride * height];
        for (i, px) in pixels.chunks_exact_mut(4).enumerate() {
            px.copy_from_slice(&[20 + i as u8, 200, 40, 255]);
        }

        let holder = crate::udmabuf::UdmabufHolder::new();
        let content0 = sealed_shm_content("vk-udmabuf-zero-off", 0, width, height, stride, &pixels);
        let Some(udmabuf0) = content0.shm_udmabuf(&holder) else {
            eprintln!("skipping vulkan udmabuf roundtrip: /dev/udmabuf unavailable");
            return;
        };

        let key = ShmTextureKey::next();
        let desc0 = content0.shm_read_backing().expect("shm read desc");
        let req0 = crate::render::AsyncShmUploadRequest {
            key,
            tag: 1,
            desc: desc0,
            fourcc: DrmFourcc::Argb8888,
            damage: crate::render::AsyncShmDamage::Full,
            udmabuf: Some(udmabuf0.clone()),
        };

        let mut step =
            renderer.begin_async_shm_upload(crate::render::AsyncShmTransferId(101), req0);
        if renderer.device.is_integrated_gpu && !udmabuf0.zero_copy_rejected.get() {
            assert!(
                matches!(step, crate::render::AsyncShmStep::Ready),
                "expected immediate Ready on iGPU zero-copy, got {step:?}"
            );
        }
        loop {
            match step {
                crate::render::AsyncShmStep::Ready => break,
                crate::render::AsyncShmStep::Pending(pending) => {
                    assert!(
                        pending.cpu_job.is_none(),
                        "udmabuf fast path must not emit a CpuWorker job"
                    );
                    let fd = pending
                        .sync_file
                        .expect("sync_file when pending without cpu_job");
                    crate::sync::wait_sync_file_cpu(fd.as_fd()).expect("wait udmabuf transfer");
                    step = renderer.advance_async_shm_upload(
                        crate::render::AsyncShmTransferId(101),
                        crate::render::AsyncShmEvent::SyncFileReady { ok: true },
                    );
                }
                other => panic!("unexpected udmabuf async SHM step: {other:?}"),
            }
        }
        renderer.commit_async_shm_front(key, 1, &[], true);
        assert_eq!(renderer.cached_shm_revision(key), Some(1));

        let tex1 = renderer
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
            .expect("cached udmabuf hit rev 1");

        let full_rect = RectI::new(0, 0, width as i32, height as i32).unwrap();
        let mut target = renderer
            .create_offscreen_target(width as i32, height as i32)
            .expect("4x4 target");
        let make_quad = |texture: Rc<dyn crate::render::Texture>| FrameElement::Texture {
            phase: FramePhase::Content,
            element: TextureElement {
                source: TextureSource::Texture,
                texture,
                x: 0,
                y: 0,
                width: width as i32,
                height: height as i32,
                tex_transform: Mat3::identity(),
                damage: DamageRegion::from_rect(full_rect),
                blend: false,
                alpha: u8::MAX,
                alpha_multiplier: u32::MAX,
                color: None,
                alpha_mode: 0,
                yuv: None,
                mask: TextureMask::None,
                explicit_sync: false,
            },
        };
        let recipe1 = OutputFrameRecipe { elements: vec![make_quad(Rc::clone(&tex1))] };
        let damage = DamageRegion::from_rect(full_rect);
        renderer
            .render(
                &mut *target,
                RenderFrame {
                    recipe: &recipe1,
                    damage: &damage,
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
            .expect("render udmabuf rev 1");
        drop(recipe1);
        drop(tex1);

        let mut read = vec![0u8; stride * height];
        renderer
            .readback(&*target, full_rect, stride, &mut read)
            .expect("readback udmabuf rev 1");
        assert_eq!(read, pixels);

        // Sub-page offset (256 bytes) + padded stride (20 bytes) udmabuf path.
        let sub_offset = 256usize;
        let padded_stride = 20usize;
        let mut sub_bytes = vec![0x77u8; padded_stride * height];
        let mut expected_sub = vec![0u8; stride * height];
        for y in 0..height {
            for x in 0..width {
                let px = [10 + (y * width + x) as u8, 50, 220, 255];
                sub_bytes[y * padded_stride + x * 4..y * padded_stride + (x + 1) * 4]
                    .copy_from_slice(&px);
                expected_sub[y * stride + x * 4..y * stride + (x + 1) * 4].copy_from_slice(&px);
            }
        }
        let content_sub = sealed_shm_content(
            "vk-udmabuf-sub-off",
            sub_offset,
            width,
            height,
            padded_stride,
            &sub_bytes,
        );
        let udmabuf_sub = content_sub.shm_udmabuf(&holder).expect("sub-page udmabuf");
        let desc_sub = content_sub.shm_read_backing().expect("sub-page desc");
        let req_sub = crate::render::AsyncShmUploadRequest {
            key,
            tag: 2,
            desc: desc_sub,
            fourcc: DrmFourcc::Argb8888,
            damage: crate::render::AsyncShmDamage::Full,
            udmabuf: Some(udmabuf_sub),
        };
        let mut step_sub =
            renderer.begin_async_shm_upload(crate::render::AsyncShmTransferId(102), req_sub);
        loop {
            match step_sub {
                crate::render::AsyncShmStep::Ready => break,
                crate::render::AsyncShmStep::Pending(pending) => {
                    assert!(
                        pending.cpu_job.is_none(),
                        "aligned sub-page udmabuf must not emit a CpuWorker job"
                    );
                    let fd = pending.sync_file.expect("sync_file");
                    crate::sync::wait_sync_file_cpu(fd.as_fd()).expect("wait sub-page transfer");
                    step_sub = renderer.advance_async_shm_upload(
                        crate::render::AsyncShmTransferId(102),
                        crate::render::AsyncShmEvent::SyncFileReady { ok: true },
                    );
                }
                other => panic!("unexpected sub-page udmabuf step: {other:?}"),
            }
        }
        renderer.commit_async_shm_front(key, 2, &[], true);
        let tex2 = renderer
            .import_shm_cached(
                key,
                2,
                ShmImage {
                    bytes: &expected_sub,
                    width: width as i32,
                    height: height as i32,
                    stride,
                    fourcc: DrmFourcc::Argb8888,
                },
                ShmUploadDamage::None,
            )
            .expect("cached udmabuf hit rev 2");
        let recipe2 = OutputFrameRecipe { elements: vec![make_quad(Rc::clone(&tex2))] };
        renderer
            .render(
                &mut *target,
                RenderFrame {
                    recipe: &recipe2,
                    damage: &damage,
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
            .expect("render sub-page udmabuf rev 2");
        drop(recipe2);
        drop(tex2);
        renderer
            .readback(&*target, full_rect, stride, &mut read)
            .expect("readback sub-page udmabuf rev 2");
        assert_eq!(read, expected_sub);

        // Fallback via import_shm_cached Partial after a zero-copy/foreign or udmabuf texture must
        // work cleanly without failing or mutating client memory.
        let mut fallback_pixels = expected_sub.clone();
        for y in 0..2 {
            for x in 0..2 {
                fallback_pixels[y * stride + x * 4..y * stride + (x + 1) * 4]
                    .copy_from_slice(&[255, 128, 0, 255]);
            }
        }
        let tex3 = renderer
            .import_shm_cached(
                key,
                3,
                ShmImage {
                    bytes: &fallback_pixels,
                    width: width as i32,
                    height: height as i32,
                    stride,
                    fourcc: DrmFourcc::Argb8888,
                },
                ShmUploadDamage::Partial(&[RectI::new(0, 0, 2, 2).unwrap()]),
            )
            .expect("partial fallback after udmabuf");
        let recipe3 = OutputFrameRecipe { elements: vec![make_quad(Rc::clone(&tex3))] };
        renderer
            .render(
                &mut *target,
                RenderFrame {
                    recipe: &recipe3,
                    damage: &damage,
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
            .expect("render fallback rev 3");
        drop(recipe3);
        drop(tex3);
        renderer
            .readback(&*target, full_rect, stride, &mut read)
            .expect("readback fallback rev 3");
        assert_eq!(read, fallback_pixels);

        renderer.invalidate_shm(key);
    }
}
