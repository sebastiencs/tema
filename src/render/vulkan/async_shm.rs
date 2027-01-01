//! Double-buffered Vulkan SHM slot tracking, staging `BufferImageCopy` builder,
//! and 2-stage async SHM transfer state machine.

use std::{collections::BTreeMap, rc::Rc};

use ash::vk;

use crate::{
    cpu_worker::{CpuJobOutcome, RawDstSlice, ShmCopyError, ShmCopyJob},
    dmabuf::{DmaBuf, DmaBufId, DmaBufPlane},
    drm::Modifier,
    kms::DrmFourcc,
    region::{DamageRegion, RectI, MAX_DAMAGE_RECTS},
    render::{
        AsyncShmDamage, AsyncShmError, AsyncShmEvent, AsyncShmPending, AsyncShmStep,
        AsyncShmTransferId, AsyncShmUploadRequest, BoundedLruCache, RendererError, ShmTextureKey,
        MAX_SHM_CACHE_ENTRIES,
    },
};

use super::{
    allocator::AllocatedBuffer,
    command,
    device::{PendingFrame, VulkanDevice},
    memory::ImportedDmabufBuffer,
    texture::{color_layers, QueueOwnership, VulkanTexture},
    CachedVulkanShm,
};

/// One slot (`front` or `back`) of a double-buffered SHM surface texture.
#[derive(Debug)]
pub(super) struct VulkanDoubleBufferedSlot<T> {
    pub texture: Option<T>,
    pub width: i32,
    pub height: i32,
    pub fourcc: Option<DrmFourcc>,
    pub damage: DamageRegion,
    pub full_damage: bool,
}

impl<T> Default for VulkanDoubleBufferedSlot<T> {
    fn default() -> Self {
        Self {
            texture: None,
            width: 0,
            height: 0,
            fourcc: None,
            damage: DamageRegion::new(),
            full_damage: true,
        }
    }
}

/// Pure double-buffered SHM slot tracker enforcing the B1 coherence invariant:
/// uploads target `back` with accumulated damage, and `commit_front` swaps `front` <-> `back`
/// while unioning the committed damage onto the newly demoted `back`.
#[derive(Debug)]
pub(super) struct VulkanDoubleBufferedShm<T> {
    pub front: VulkanDoubleBufferedSlot<T>,
    pub front_revision: u64,
    pub back: VulkanDoubleBufferedSlot<T>,
}

impl<T> Default for VulkanDoubleBufferedShm<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> VulkanDoubleBufferedShm<T> {
    pub(super) fn new() -> Self {
        Self {
            front: VulkanDoubleBufferedSlot::default(),
            front_revision: 0,
            back: VulkanDoubleBufferedSlot::default(),
        }
    }

    /// Prepare `back` for an upload of `(width, height, fourcc)` with `damage`.
    ///
    /// Unions incoming damage onto `back.damage`, or promotes to full damage if `back` is missing,
    /// has incompatible dimensions/format, or already requires full damage.
    /// Returns `(needs_alloc, upload_rects)` clamped to `0..width x 0..height`.
    pub(super) fn prepare_back_upload(
        &mut self,
        width: i32,
        height: i32,
        fourcc: DrmFourcc,
        damage: &AsyncShmDamage,
    ) -> (bool, Vec<RectI>) {
        let Some(full) = RectI::new(0, 0, width, height).filter(|r| !r.is_empty()) else {
            return (false, Vec::new());
        };
        let compatible = self.back.texture.is_some()
            && self.back.width == width
            && self.back.height == height
            && self.back.fourcc == Some(fourcc);
        let needs_alloc = !compatible;
        if needs_alloc {
            self.back.texture = None;
            self.back.width = width;
            self.back.height = height;
            self.back.fourcc = Some(fourcc);
            self.back.damage.clear();
            self.back.full_damage = true;
        }

        if self.back.full_damage || matches!(damage, AsyncShmDamage::Full) {
            self.back.full_damage = true;
            self.back.damage.clear();
            return (needs_alloc, vec![full]);
        }

        if let AsyncShmDamage::Partial(rects) = damage {
            for raw in rects {
                if let Some(clamped) = raw.intersection(full).filter(|r| !r.is_empty()) {
                    self.back.damage.add_rect_capped(clamped, MAX_DAMAGE_RECTS);
                }
            }
        }
        self.back.damage.intersect_rect(full);
        (needs_alloc, self.back.damage.rects().to_vec())
    }

    /// Clear `back`'s pending damage after an upload completes.
    pub(super) fn clear_back_damage(&mut self) {
        self.back.damage.clear();
        self.back.full_damage = false;
    }

    /// Drop `back`'s texture and mark it full-damage so a future upload reallocates cleanly.
    pub(super) fn invalidate_back(&mut self) {
        self.back.texture = None;
        self.back.damage.clear();
        self.back.full_damage = true;
    }

    /// Promote `back` to `front`, stamp `revision` on `front`, clear the new `front`'s damage,
    /// and union `applied_damage` (or `full_damage`) onto the demoted `back`.
    pub(super) fn commit_front(
        &mut self,
        revision: u64,
        applied_damage: &[RectI],
        full_damage: bool,
    ) {
        if self.back.texture.is_some() {
            std::mem::swap(&mut self.front, &mut self.back);
        }
        self.front_revision = revision;
        self.front.damage.clear();
        self.front.full_damage = false;

        if full_damage {
            self.back.full_damage = true;
            self.back.damage.clear();
        } else {
            for rect in applied_damage {
                if !rect.is_empty() {
                    self.back.damage.add_rect_capped(*rect, MAX_DAMAGE_RECTS);
                }
            }
        }
    }
}

/// Return `true` when `(offset, stride)` satisfies pixel-element alignment required by
/// `vkCmdCopyBufferToImage` (`bufferOffset % bpp == 0 && stride % bpp == 0`).
pub(super) fn udmabuf_vkbuffer_aligned(offset: usize, stride: usize, bpp: usize) -> bool {
    bpp > 0 && offset % bpp == 0 && stride % bpp == 0
}

fn build_buffer_copy_regions(
    width: i32,
    height: i32,
    base_offset: usize,
    stride: usize,
    bpp: usize,
    rects: &[RectI],
) -> Vec<vk::BufferImageCopy> {
    if width <= 0 || height <= 0 || bpp == 0 {
        return Vec::new();
    }
    let Some(row_bytes) = (width as usize).checked_mul(bpp) else {
        return Vec::new();
    };
    if stride < row_bytes {
        return Vec::new();
    }
    let Some(full) = RectI::new(0, 0, width, height).filter(|r| !r.is_empty()) else {
        return Vec::new();
    };
    let Ok(buffer_row_length) = u32::try_from(stride / bpp) else {
        return Vec::new();
    };
    let buffer_image_height = height as u32;

    let mut regions = Vec::with_capacity(rects.len());
    for raw in rects {
        let Some(r) = raw.intersection(full).filter(|r| !r.is_empty()) else {
            continue;
        };
        let Some(y_off) = (r.y as usize).checked_mul(stride) else {
            continue;
        };
        let Some(x_off) = (r.x as usize).checked_mul(bpp) else {
            continue;
        };
        let Some(yx_off) = y_off.checked_add(x_off) else {
            continue;
        };
        let Some(buffer_offset) = base_offset.checked_add(yx_off) else {
            continue;
        };
        regions.push(
            vk::BufferImageCopy::default()
                .buffer_offset(buffer_offset as u64)
                .buffer_row_length(buffer_row_length)
                .buffer_image_height(buffer_image_height)
                .image_subresource(color_layers())
                .image_offset(vk::Offset3D { x: r.x, y: r.y, z: 0 })
                .image_extent(vk::Extent3D {
                    width: r.width as u32,
                    height: r.height as u32,
                    depth: 1,
                }),
        );
    }
    regions
}

/// Build `vk::BufferImageCopy` regions targeting a full-image-layout persistently-mapped staging
/// buffer with `staging_stride = (width * bpp).next_multiple_of(4)`.
pub(super) fn build_staging_copy_regions(
    width: i32,
    height: i32,
    staging_stride: usize,
    bpp: usize,
    rects: &[RectI],
) -> Vec<vk::BufferImageCopy> {
    build_buffer_copy_regions(width, height, 0, staging_stride, bpp, rects)
}

/// Build `vk::BufferImageCopy` regions directly from a client `udmabuf`-backed `vk::Buffer`
/// with sub-page `base_offset` and client `src_stride`.
pub(super) fn build_dmabuf_copy_regions(
    width: i32,
    height: i32,
    base_offset: usize,
    src_stride: usize,
    bpp: usize,
    rects: &[RectI],
) -> Vec<vk::BufferImageCopy> {
    if !udmabuf_vkbuffer_aligned(base_offset, src_stride, bpp) {
        return Vec::new();
    }
    build_buffer_copy_regions(width, height, base_offset, src_stride, bpp, rects)
}

const MAX_SHM_STAGING_POOL_ENTRIES: usize = 8;
const MIN_SHM_STAGING_BUCKET_BYTES: u64 = 4096;

/// Round `min_bytes` up to a power-of-two staging bucket (at least 4 KiB).
fn staging_bucket_size(min_bytes: u64) -> u64 {
    min_bytes
        .max(MIN_SHM_STAGING_BUCKET_BYTES)
        .checked_next_power_of_two()
        .unwrap_or(min_bytes)
}

pub(super) struct VulkanSurfaceShm<T = VulkanTexture> {
    pub slots: VulkanDoubleBufferedShm<Rc<T>>,
}

impl<T> Default for VulkanSurfaceShm<T> {
    fn default() -> Self {
        Self { slots: VulkanDoubleBufferedShm::default() }
    }
}

#[derive(Clone)]
pub(super) enum VulkanTransferSource {
    /// Compositor-owned persistently-mapped staging buffer written by `CpuWorker`.
    Staging(Rc<AllocatedBuffer>),
    /// Client `udmabuf` imported directly as a `vk::Buffer` (no `CpuWorker` copy or flush needed).
    DmabufBuffer(Rc<ImportedDmabufBuffer>),
}

impl VulkanTransferSource {
    fn buffer(&self) -> vk::Buffer {
        match self {
            Self::Staging(buf) => buf.buffer(),
            Self::DmabufBuffer(buf) => buf.buffer(),
        }
    }

    fn flush_if_staging(&self) -> Result<(), String> {
        match self {
            Self::Staging(buf) => buf.flush_non_coherent(0, buf.size()),
            Self::DmabufBuffer(_) => Ok(()),
        }
    }
}

pub(super) struct VulkanAsyncTransfer {
    pub key: ShmTextureKey,
    pub back_texture: Rc<VulkanTexture>,
    pub source: VulkanTransferSource,
    pub regions: Vec<vk::BufferImageCopy>,
    #[allow(dead_code)]
    pub full_upload: bool,
    /// True iff Stage 1 submitted a graphics->transfer ownership release barrier so Stage 2
    /// must record the matching transfer-queue acquire barrier (guarantees matched release/acquire).
    pub needs_transfer_acquire: bool,
    pub stage: VulkanTransferStage,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum VulkanTransferStage {
    /// Stage 1: waiting for graphics release (`gfx_ready`) and/or `CpuWorker` copy (`cpu_ready`).
    Staging { gfx_ready: bool, cpu_ready: bool },
    /// Stage 2: transfer-queue `vkCmdCopyBufferToImage` submitted; waiting for its `SYNC_FD`.
    Transferring,
    /// Cancelled while `CpuWorker` was actively writing into `staging`; retain `staging` and
    /// `back_texture` until `CpuJobDone` arrives so `AllocatedBuffer` is never unmapped mid-copy.
    CancelledInFlight,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StageFailure {
    Truncated,
    DeviceOrUpload,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StageTransition {
    Wait(VulkanTransferStage),
    SubmitTransfer,
    CompleteTransfer,
    Fail {
        error: StageFailure,
        invalidate_back_if_non_graphics: bool,
        invalidate_back: bool,
        retain_tombstone: bool,
    },
}

impl VulkanTransferStage {
    fn on_event(self, event: AsyncShmEvent) -> StageTransition {
        match (self, event) {
            (Self::CancelledInFlight, AsyncShmEvent::CpuJobDone(_)) => StageTransition::Fail {
                error: StageFailure::DeviceOrUpload,
                invalidate_back_if_non_graphics: false,
                invalidate_back: false,
                retain_tombstone: false,
            },
            (Self::CancelledInFlight, AsyncShmEvent::SyncFileReady { .. }) => {
                StageTransition::Wait(Self::CancelledInFlight)
            }
            (Self::Staging { cpu_ready, .. }, AsyncShmEvent::SyncFileReady { ok }) => {
                if !ok {
                    return StageTransition::Fail {
                        error: StageFailure::DeviceOrUpload,
                        invalidate_back_if_non_graphics: false,
                        invalidate_back: true,
                        retain_tombstone: !cpu_ready,
                    };
                }
                if !cpu_ready {
                    StageTransition::Wait(Self::Staging { gfx_ready: true, cpu_ready: false })
                } else {
                    StageTransition::SubmitTransfer
                }
            }
            (Self::Staging { gfx_ready, .. }, AsyncShmEvent::CpuJobDone(outcome)) => {
                match outcome {
                    CpuJobOutcome::Failed(ShmCopyError::Truncated) => StageTransition::Fail {
                        error: StageFailure::Truncated,
                        invalidate_back_if_non_graphics: true,
                        invalidate_back: false,
                        retain_tombstone: false,
                    },
                    CpuJobOutcome::Failed(_) | CpuJobOutcome::Cancelled => StageTransition::Fail {
                        error: StageFailure::DeviceOrUpload,
                        invalidate_back_if_non_graphics: true,
                        invalidate_back: false,
                        retain_tombstone: false,
                    },
                    CpuJobOutcome::Completed => {
                        if !gfx_ready {
                            StageTransition::Wait(Self::Staging {
                                gfx_ready: false,
                                cpu_ready: true,
                            })
                        } else {
                            StageTransition::SubmitTransfer
                        }
                    }
                }
            }
            (Self::Transferring, AsyncShmEvent::SyncFileReady { ok }) => {
                if !ok {
                    StageTransition::Fail {
                        error: StageFailure::DeviceOrUpload,
                        invalidate_back_if_non_graphics: false,
                        invalidate_back: true,
                        retain_tombstone: false,
                    }
                } else {
                    StageTransition::CompleteTransfer
                }
            }
            (Self::Transferring, AsyncShmEvent::CpuJobDone(_)) => StageTransition::Fail {
                error: StageFailure::DeviceOrUpload,
                invalidate_back_if_non_graphics: false,
                invalidate_back: true,
                retain_tombstone: false,
            },
        }
    }

    fn on_cancel(self) -> Option<Self> {
        match self {
            Self::Staging { cpu_ready: false, .. } | Self::CancelledInFlight => {
                Some(Self::CancelledInFlight)
            }
            Self::Staging { cpu_ready: true, .. } | Self::Transferring => None,
        }
    }
}

pub(super) struct VulkanAsyncShmState {
    pub surfaces: BoundedLruCache<ShmTextureKey, VulkanSurfaceShm>,
    pub pending_zero_copy: BTreeMap<ShmTextureKey, (Rc<VulkanTexture>, i32, i32, DrmFourcc)>,
    pub transfers: BTreeMap<AsyncShmTransferId, VulkanAsyncTransfer>,
    pub staging_pool: Vec<Rc<AllocatedBuffer>>,
}

fn device_or_upload_error(device: &VulkanDevice) -> AsyncShmError {
    if device.is_lost() {
        AsyncShmError::DeviceLost
    } else {
        AsyncShmError::UploadFailed
    }
}

fn map_renderer_error(device: &VulkanDevice, err: RendererError) -> AsyncShmError {
    if matches!(err, RendererError::DeviceLost) || device.is_lost() {
        AsyncShmError::DeviceLost
    } else {
        AsyncShmError::UploadFailed
    }
}

impl VulkanAsyncShmState {
    pub(super) fn new() -> Self {
        Self {
            surfaces: BoundedLruCache::new(MAX_SHM_CACHE_ENTRIES),
            pending_zero_copy: BTreeMap::new(),
            transfers: BTreeMap::new(),
            staging_pool: Vec::new(),
        }
    }

    fn try_stage_zero_copy(
        &mut self,
        device: &Rc<VulkanDevice>,
        key: ShmTextureKey,
        width: i32,
        height: i32,
        fourcc: DrmFourcc,
        src_stride: usize,
        udmabuf: &crate::buffer_content::ShmUdmabuf,
    ) -> Option<AsyncShmStep> {
        if !device.is_integrated_gpu || udmabuf.zero_copy_rejected.get() {
            return None;
        }
        let (Some(format), Ok(offset), Ok(stride)) = (
            crate::drm::known_format(fourcc),
            u32::try_from(udmabuf.offset),
            u32::try_from(src_stride),
        ) else {
            udmabuf.zero_copy_rejected.set(true);
            return None;
        };
        let Ok(fd) = udmabuf.fd.try_clone() else {
            return None;
        };
        let dmabuf = DmaBuf {
            id: DmaBufId::next(),
            width,
            height,
            format,
            modifier: Modifier::LINEAR,
            planes: Box::new([DmaBufPlane { offset, stride, fd }]),
            sampling_device: None,
        };
        match VulkanTexture::import_dmabuf(device, &dmabuf) {
            Ok(tex) => {
                self.pending_zero_copy
                    .insert(key, (Rc::new(tex), width, height, fourcc));
                Some(AsyncShmStep::Ready)
            }
            Err(err) => {
                if matches!(err, RendererError::DeviceLost) || device.is_lost() {
                    return Some(AsyncShmStep::Failed(AsyncShmError::DeviceLost));
                }
                udmabuf.zero_copy_rejected.set(true);
                None
            }
        }
    }

    fn invalidate_matching_back(&mut self, key: ShmTextureKey, tex: &Rc<VulkanTexture>) {
        if let Some(entry) = self.surfaces.get_mut(&key) {
            if entry
                .slots
                .back
                .texture
                .as_ref()
                .is_some_and(|back_tex| Rc::ptr_eq(back_tex, tex))
            {
                entry.slots.invalidate_back();
            }
        }
    }

    fn clear_matching_back_damage(&mut self, key: ShmTextureKey, tex: &Rc<VulkanTexture>) {
        if let Some(entry) = self.surfaces.get_mut(&key) {
            if entry
                .slots
                .back
                .texture
                .as_ref()
                .is_some_and(|back_tex| Rc::ptr_eq(back_tex, tex))
            {
                entry.slots.clear_back_damage();
            }
        }
    }

    pub(super) fn begin_upload(
        &mut self,
        device: &Rc<VulkanDevice>,
        pending_frames: &mut Vec<PendingFrame>,
        transfer_id: AsyncShmTransferId,
        request: AsyncShmUploadRequest,
    ) -> AsyncShmStep {
        if device.is_lost() {
            return AsyncShmStep::Failed(AsyncShmError::DeviceLost);
        }
        let Ok(width) = i32::try_from(request.desc.width) else {
            return AsyncShmStep::Failed(AsyncShmError::UploadFailed);
        };
        let Ok(height) = i32::try_from(request.desc.height) else {
            return AsyncShmStep::Failed(AsyncShmError::UploadFailed);
        };
        if width <= 0 || height <= 0 || request.desc.bpp == 0 {
            return AsyncShmStep::Failed(AsyncShmError::UploadFailed);
        }

        if let Some(u) = request.udmabuf.as_ref() {
            if let Some(step) = self.try_stage_zero_copy(
                device,
                request.key,
                width,
                height,
                request.fourcc,
                request.desc.stride,
                u,
            ) {
                return step;
            }
        }
        self.pending_zero_copy.remove(&request.key);

        let key = request.key;
        if self.surfaces.peek(&key).is_none() {
            self.surfaces.insert(key, VulkanSurfaceShm::default());
        }
        let entry = self
            .surfaces
            .get_mut(&key)
            .expect("inserted vulkan surface SHM entry");

        let (needs_alloc, upload_rects) =
            entry
                .slots
                .prepare_back_upload(width, height, request.fourcc, &request.damage);
        if upload_rects.is_empty() && !needs_alloc {
            return AsyncShmStep::Ready;
        }
        let full_upload = entry.slots.back.full_damage;

        let (back_tex, bpp) = if needs_alloc {
            match VulkanTexture::create_empty_shm(device, width, height, request.fourcc) {
                Ok((tex, bpp)) => {
                    entry.slots.back.texture = Some(Rc::clone(&tex));
                    (tex, bpp)
                }
                Err(err) => {
                    entry.slots.invalidate_back();
                    return AsyncShmStep::Failed(map_renderer_error(device, err));
                }
            }
        } else {
            let tex = Rc::clone(
                entry
                    .slots
                    .back
                    .texture
                    .as_ref()
                    .expect("compatible back slot has texture"),
            );
            (tex, request.desc.bpp)
        };

        if request.desc.bpp != bpp {
            entry.slots.invalidate_back();
            return AsyncShmStep::Failed(AsyncShmError::UploadFailed);
        }

        let (source, regions, cpu_job) = match prepare_transfer_source(
            device,
            &mut self.staging_pool,
            request,
            width,
            height,
            bpp,
            upload_rects,
        ) {
            Ok(Some(prepared)) => prepared,
            Ok(None) => return AsyncShmStep::Ready,
            Err(err) => {
                entry.slots.invalidate_back();
                return AsyncShmStep::Failed(err);
            }
        };

        let (sync_file, gfx_ready, needs_transfer_acquire) = if let Some(tf) =
            device.distinct_transfer_queue_family
        {
            if back_tex.layout().get() == vk::ImageLayout::UNDEFINED {
                let fd = match back_tex.unsignaled_gfx_use_fd() {
                    Ok(fd) => fd,
                    Err(err) => {
                        log::warn!("vulkan async shm last_gfx_use check failed: {err}");
                        entry.slots.invalidate_back();
                        return AsyncShmStep::Failed(AsyncShmError::UploadFailed);
                    }
                };
                let ready = fd.is_none();
                back_tex.ownership().set(QueueOwnership::Transfer);
                (fd, ready, false)
            } else if full_upload {
                match back_tex.ownership().get() {
                    QueueOwnership::Graphics => {
                        let fd = match back_tex.unsignaled_gfx_use_fd() {
                            Ok(fd) => fd,
                            Err(err) => {
                                log::warn!("vulkan async shm last_gfx_use check failed: {err}");
                                entry.slots.invalidate_back();
                                return AsyncShmStep::Failed(AsyncShmError::UploadFailed);
                            }
                        };
                        let ready = fd.is_none();
                        back_tex.layout().set(vk::ImageLayout::UNDEFINED);
                        back_tex.ownership().set(QueueOwnership::Transfer);
                        (fd, ready, false)
                    }
                    QueueOwnership::ReleasedToGraphics => {
                        back_tex.layout().set(vk::ImageLayout::UNDEFINED);
                        back_tex.ownership().set(QueueOwnership::Transfer);
                        (None, true, false)
                    }
                    other => {
                        log::warn!(
                            "vulkan async shm unexpected back ownership on full upload: {other:?}"
                        );
                        entry.slots.invalidate_back();
                        return AsyncShmStep::Failed(AsyncShmError::UploadFailed);
                    }
                }
            } else {
                let graphics_family = device.graphics_queue_family;
                let back_image = back_tex.image();
                let released_to_gfx = match back_tex.ownership().get() {
                    QueueOwnership::ReleasedToGraphics => true,
                    QueueOwnership::Graphics => false,
                    other => {
                        log::warn!("vulkan async shm unexpected back ownership on partial upload: {other:?}");
                        entry.slots.invalidate_back();
                        return AsyncShmStep::Failed(AsyncShmError::UploadFailed);
                    }
                };
                let keep_alive: Box<dyn std::any::Any> = Box::new(Rc::clone(&back_tex));
                let submitted = device.submit_graphics_oneshot_sync_fd(
                    |vulkan, cmd| {
                        if released_to_gfx {
                            command::image_ownership_barrier(
                                vulkan,
                                cmd,
                                back_image,
                                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                                vk::PipelineStageFlags::TOP_OF_PIPE,
                                vk::PipelineStageFlags::ALL_COMMANDS,
                                vk::AccessFlags::empty(),
                                vk::AccessFlags::empty(),
                                tf,
                                graphics_family,
                            );
                            command::image_ownership_barrier(
                                vulkan,
                                cmd,
                                back_image,
                                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                                vk::PipelineStageFlags::ALL_COMMANDS,
                                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                                vk::AccessFlags::empty(),
                                vk::AccessFlags::empty(),
                                graphics_family,
                                tf,
                            );
                        } else {
                            command::image_ownership_barrier(
                                vulkan,
                                cmd,
                                back_image,
                                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                                vk::PipelineStageFlags::FRAGMENT_SHADER,
                                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                                vk::AccessFlags::SHADER_READ,
                                vk::AccessFlags::empty(),
                                graphics_family,
                                tf,
                            );
                        }
                    },
                    Some(keep_alive),
                );
                match submitted {
                    Ok((frame, fd)) => {
                        pending_frames.push(frame);
                        if released_to_gfx {
                            back_tex
                                .layout()
                                .set(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
                        }
                        back_tex
                            .ownership()
                            .set(QueueOwnership::ReleasingToTransfer);
                        let ready = fd.is_none();
                        (fd, ready, true)
                    }
                    Err(err) => {
                        log::error!("vulkan async shm graphics release submit failed: {err}");
                        entry.slots.invalidate_back();
                        return AsyncShmStep::Failed(device_or_upload_error(device));
                    }
                }
            }
        } else {
            let fd = match back_tex.unsignaled_gfx_use_fd() {
                Ok(fd) => fd,
                Err(err) => {
                    log::warn!("vulkan async shm last_gfx_use check failed: {err}");
                    entry.slots.invalidate_back();
                    return AsyncShmStep::Failed(AsyncShmError::UploadFailed);
                }
            };
            let ready = fd.is_none();
            (fd, ready, false)
        };

        let cpu_ready = cpu_job.is_none();
        let transfer = VulkanAsyncTransfer {
            key,
            back_texture: back_tex,
            source,
            regions,
            full_upload,
            needs_transfer_acquire,
            stage: VulkanTransferStage::Staging { gfx_ready, cpu_ready },
        };
        if cpu_ready && gfx_ready {
            self.submit_transfer(device, pending_frames, transfer_id, transfer)
        } else {
            self.transfers.insert(transfer_id, transfer);
            AsyncShmStep::Pending(AsyncShmPending { sync_file, cpu_job })
        }
    }

    pub(super) fn advance_upload(
        &mut self,
        device: &Rc<VulkanDevice>,
        pending_frames: &mut Vec<PendingFrame>,
        transfer_id: AsyncShmTransferId,
        event: AsyncShmEvent,
    ) -> AsyncShmStep {
        let Some(mut transfer) = self.transfers.remove(&transfer_id) else {
            return AsyncShmStep::Failed(device_or_upload_error(device));
        };

        match transfer.stage.on_event(event) {
            StageTransition::Wait(next_stage) => {
                transfer.stage = next_stage;
                self.transfers.insert(transfer_id, transfer);
                if matches!(next_stage, VulkanTransferStage::CancelledInFlight) && device.is_lost()
                {
                    AsyncShmStep::Failed(AsyncShmError::DeviceLost)
                } else {
                    AsyncShmStep::Waiting
                }
            }
            StageTransition::SubmitTransfer => {
                self.submit_transfer(device, pending_frames, transfer_id, transfer)
            }
            StageTransition::CompleteTransfer => {
                self.clear_matching_back_damage(transfer.key, &transfer.back_texture);
                AsyncShmStep::Ready
            }
            StageTransition::Fail {
                error,
                invalidate_back_if_non_graphics,
                invalidate_back,
                retain_tombstone,
            } => {
                if invalidate_back
                    || (invalidate_back_if_non_graphics
                        && transfer.back_texture.ownership().get() != QueueOwnership::Graphics)
                {
                    self.invalidate_matching_back(transfer.key, &transfer.back_texture);
                }
                if retain_tombstone {
                    transfer.stage = VulkanTransferStage::CancelledInFlight;
                    self.transfers.insert(transfer_id, transfer);
                }
                match error {
                    StageFailure::Truncated => AsyncShmStep::Failed(AsyncShmError::Truncated),
                    StageFailure::DeviceOrUpload => {
                        AsyncShmStep::Failed(device_or_upload_error(device))
                    }
                }
            }
        }
    }

    fn submit_transfer(
        &mut self,
        device: &Rc<VulkanDevice>,
        pending_frames: &mut Vec<PendingFrame>,
        transfer_id: AsyncShmTransferId,
        mut transfer: VulkanAsyncTransfer,
    ) -> AsyncShmStep {
        if device.is_lost() {
            self.invalidate_matching_back(transfer.key, &transfer.back_texture);
            return AsyncShmStep::Failed(AsyncShmError::DeviceLost);
        }
        if let Err(err) = transfer.source.flush_if_staging() {
            log::error!("vulkan async shm staging flush failed: {err}");
            self.invalidate_matching_back(transfer.key, &transfer.back_texture);
            return AsyncShmStep::Failed(device_or_upload_error(device));
        }

        let distinct_tf = device.distinct_transfer_queue_family;
        let graphics_family = device.graphics_queue_family;
        let back_image = transfer.back_texture.image();
        let old_layout = transfer.back_texture.layout().get();
        let staging_buffer = transfer.source.buffer();
        let regions = &transfer.regions;
        let needs_transfer_acquire = transfer.needs_transfer_acquire;
        let resources: Box<dyn std::any::Any> =
            Box::new((Rc::clone(&transfer.back_texture), transfer.source.clone()));

        let submitted = device.submit_transfer_oneshot_sync_fd(
            |vulkan, cmd| {
                if needs_transfer_acquire {
                    let tf = distinct_tf
                        .expect("needs_transfer_acquire requires distinct transfer family");
                    command::image_ownership_barrier(
                        vulkan,
                        cmd,
                        back_image,
                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        vk::PipelineStageFlags::TOP_OF_PIPE,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::AccessFlags::empty(),
                        vk::AccessFlags::TRANSFER_WRITE,
                        graphics_family,
                        tf,
                    );
                } else if distinct_tf.is_some() {
                    command::image_barrier(
                        vulkan,
                        cmd,
                        back_image,
                        vk::ImageLayout::UNDEFINED,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        vk::PipelineStageFlags::TOP_OF_PIPE,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::AccessFlags::empty(),
                        vk::AccessFlags::TRANSFER_WRITE,
                    );
                } else {
                    let (src_stage, src_access) = match old_layout {
                        vk::ImageLayout::UNDEFINED => {
                            (vk::PipelineStageFlags::TOP_OF_PIPE, vk::AccessFlags::empty())
                        }
                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL => {
                            (vk::PipelineStageFlags::FRAGMENT_SHADER, vk::AccessFlags::SHADER_READ)
                        }
                        _ => (vk::PipelineStageFlags::ALL_COMMANDS, vk::AccessFlags::MEMORY_WRITE),
                    };
                    command::image_barrier(
                        vulkan,
                        cmd,
                        back_image,
                        old_layout,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        src_stage,
                        vk::PipelineStageFlags::TRANSFER,
                        src_access,
                        vk::AccessFlags::TRANSFER_WRITE,
                    );
                }

                unsafe {
                    vulkan.cmd_copy_buffer_to_image(
                        cmd,
                        staging_buffer,
                        back_image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        regions,
                    );
                }

                if let Some(tf) = distinct_tf {
                    command::image_ownership_barrier(
                        vulkan,
                        cmd,
                        back_image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                        vk::AccessFlags::TRANSFER_WRITE,
                        vk::AccessFlags::empty(),
                        tf,
                        graphics_family,
                    );
                } else {
                    command::image_barrier(
                        vulkan,
                        cmd,
                        back_image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::PipelineStageFlags::FRAGMENT_SHADER,
                        vk::AccessFlags::TRANSFER_WRITE,
                        vk::AccessFlags::SHADER_READ,
                    );
                }
            },
            Some(resources),
        );

        let (frame, sync_fd) = match submitted {
            Ok(res) => res,
            Err(err) => {
                log::error!("vulkan async shm transfer submit failed: {err}");
                self.invalidate_matching_back(transfer.key, &transfer.back_texture);
                return AsyncShmStep::Failed(device_or_upload_error(device));
            }
        };

        pending_frames.push(frame);
        if distinct_tf.is_some() {
            transfer
                .back_texture
                .ownership()
                .set(QueueOwnership::ReleasedToGraphics);
            transfer
                .back_texture
                .layout()
                .set(vk::ImageLayout::TRANSFER_DST_OPTIMAL);
        } else {
            transfer
                .back_texture
                .ownership()
                .set(QueueOwnership::Graphics);
            transfer
                .back_texture
                .layout()
                .set(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        }

        if let Some(fd) = sync_fd {
            transfer.stage = VulkanTransferStage::Transferring;
            self.transfers.insert(transfer_id, transfer);
            AsyncShmStep::Pending(AsyncShmPending { sync_file: Some(fd), cpu_job: None })
        } else {
            self.clear_matching_back_damage(transfer.key, &transfer.back_texture);
            AsyncShmStep::Ready
        }
    }

    pub(super) fn cancel_upload(&mut self, transfer_id: AsyncShmTransferId) {
        let Some(transfer) = self.transfers.get_mut(&transfer_id) else {
            return;
        };
        let invalidate = transfer.back_texture.ownership().get() != QueueOwnership::Graphics
            || matches!(transfer.stage, VulkanTransferStage::Transferring);
        let key = transfer.key;
        let back_tex = Rc::clone(&transfer.back_texture);
        let stage = transfer.stage;
        if invalidate {
            self.invalidate_matching_back(key, &back_tex);
        }
        if let Some(next_stage) = stage.on_cancel() {
            if let Some(transfer) = self.transfers.get_mut(&transfer_id) {
                transfer.stage = next_stage;
            }
        } else {
            self.transfers.remove(&transfer_id);
        }
    }

    pub(super) fn on_device_lost(&mut self) {
        self.surfaces.clear();
        self.pending_zero_copy.clear();
        self.staging_pool.clear();
        self.transfers.retain(|_, transfer| match transfer.stage {
            VulkanTransferStage::Staging { cpu_ready: false, .. }
            | VulkanTransferStage::CancelledInFlight => {
                transfer.stage = VulkanTransferStage::CancelledInFlight;
                true
            }
            VulkanTransferStage::Staging { cpu_ready: true, .. }
            | VulkanTransferStage::Transferring => false,
        });
    }

    pub(super) fn commit_front(
        &mut self,
        shm_textures: &mut BoundedLruCache<ShmTextureKey, CachedVulkanShm>,
        key: ShmTextureKey,
        revision: u64,
        applied_damage: &[RectI],
        full_damage: bool,
    ) {
        commit_front_with(
            &mut self.pending_zero_copy,
            &mut self.surfaces,
            shm_textures,
            key,
            revision,
            applied_damage,
            full_damage,
            |texture, revision, width, height, fourcc| CachedVulkanShm {
                texture,
                revision,
                width,
                height,
                fourcc,
            },
        );
    }

    pub(super) fn trim_staging_pool(&mut self) {
        self.staging_pool.retain(|buf| Rc::strong_count(buf) > 1);
    }

    pub(super) fn cancel_all(&mut self) {
        self.transfers.clear();
        self.surfaces.clear();
        self.pending_zero_copy.clear();
        self.staging_pool.clear();
    }
}

fn acquire_staging(
    staging_pool: &mut Vec<Rc<AllocatedBuffer>>,
    device: &Rc<VulkanDevice>,
    min_size: u64,
) -> Result<Rc<AllocatedBuffer>, AsyncShmError> {
    let bucket = staging_bucket_size(min_size);
    if let Some(buf) = staging_pool
        .iter()
        .filter(|buf| {
            Rc::strong_count(buf) == 1
                && buf.size() >= bucket
                && buf.size() <= bucket.saturating_mul(2)
        })
        .min_by_key(|buf| buf.size())
    {
        return Ok(Rc::clone(buf));
    }

    let raw_buf = match AllocatedBuffer::create_persistently_mapped(
        device,
        bucket,
        vk::BufferUsageFlags::TRANSFER_SRC,
    ) {
        Ok(buf) => buf,
        Err(err) => {
            log::error!("vulkan async shm staging alloc failed: {err}");
            return Err(device_or_upload_error(device));
        }
    };
    let buf = Rc::new(raw_buf);
    if staging_pool.len() < MAX_SHM_STAGING_POOL_ENTRIES {
        staging_pool.push(Rc::clone(&buf));
    } else if let Some(idle_idx) = staging_pool.iter().position(|b| Rc::strong_count(b) == 1) {
        staging_pool.remove(idle_idx);
        staging_pool.push(Rc::clone(&buf));
    }
    Ok(buf)
}

fn prepare_transfer_source(
    device: &Rc<VulkanDevice>,
    staging_pool: &mut Vec<Rc<AllocatedBuffer>>,
    request: AsyncShmUploadRequest,
    width: i32,
    height: i32,
    bpp: usize,
    upload_rects: Vec<RectI>,
) -> Result<
    Option<(VulkanTransferSource, Vec<vk::BufferImageCopy>, Option<ShmCopyJob>)>,
    AsyncShmError,
> {
    let Some(row_bytes) = (width as usize).checked_mul(bpp) else {
        return Err(AsyncShmError::UploadFailed);
    };

    if let Some(u) = request.udmabuf.as_ref() {
        if udmabuf_vkbuffer_aligned(u.offset, request.desc.stride, bpp) {
            let valid_bounds = request.desc.stride >= row_bytes
                && (height as usize)
                    .checked_mul(request.desc.stride)
                    .and_then(|img_bytes| u.offset.checked_add(img_bytes))
                    .is_some_and(|end| end <= u.size);
            if valid_bounds {
                let regions = build_dmabuf_copy_regions(
                    width,
                    height,
                    u.offset,
                    request.desc.stride,
                    bpp,
                    &upload_rects,
                );
                if regions.is_empty() {
                    return Ok(None);
                }
                match ImportedDmabufBuffer::import(device, &u.fd, u.size as u64) {
                    Ok(buf) => {
                        return Ok(Some((
                            VulkanTransferSource::DmabufBuffer(Rc::new(buf)),
                            regions,
                            None,
                        )));
                    }
                    Err(err) => {
                        if matches!(err, RendererError::DeviceLost) || device.is_lost() {
                            return Err(AsyncShmError::DeviceLost);
                        }
                        log::debug!(
                            "vulkan udmabuf VkBuffer import failed ({err:?}); falling back to CPU staging"
                        );
                    }
                }
            }
        }
    }

    let Some(staging_stride) = row_bytes.checked_next_multiple_of(4) else {
        return Err(AsyncShmError::UploadFailed);
    };
    let Some(raw_staging_size) = staging_stride.checked_mul(height as usize) else {
        return Err(AsyncShmError::UploadFailed);
    };
    let staging_size = (raw_staging_size.max(4096)) as u64;
    let regions = build_staging_copy_regions(width, height, staging_stride, bpp, &upload_rects);
    if regions.is_empty() {
        return Ok(None);
    }

    let staging = acquire_staging(staging_pool, device, staging_size)?;

    let Some(dst_ptr) = staging.mapped_ptr() else {
        return Err(AsyncShmError::UploadFailed);
    };
    let dst_len = usize::try_from(staging.size()).unwrap_or(0);
    if dst_len < raw_staging_size {
        return Err(AsyncShmError::UploadFailed);
    }
    let dst = unsafe { RawDstSlice::new(dst_ptr.as_ptr(), dst_len, staging_stride) };
    let job = ShmCopyJob {
        tag: request.tag,
        backing: request.desc.backing,
        width: request.desc.width,
        height: request.desc.height,
        src_stride: request.desc.stride,
        bpp,
        dst,
        rects: upload_rects,
    };
    Ok(Some((VulkanTransferSource::Staging(staging), regions, Some(job))))
}

fn commit_front_with<T, C>(
    pending_zero_copy: &mut BTreeMap<ShmTextureKey, (Rc<T>, i32, i32, DrmFourcc)>,
    surfaces: &mut BoundedLruCache<ShmTextureKey, VulkanSurfaceShm<T>>,
    shm_textures: &mut BoundedLruCache<ShmTextureKey, C>,
    key: ShmTextureKey,
    revision: u64,
    applied_damage: &[RectI],
    full_damage: bool,
    make_cached: impl FnOnce(Rc<T>, u64, i32, i32, DrmFourcc) -> C,
) {
    if let Some((tex, width, height, fourcc)) = pending_zero_copy.remove(&key) {
        surfaces.remove(&key);
        shm_textures.insert(key, make_cached(tex, revision, width, height, fourcc));
        return;
    }
    let Some(entry) = surfaces.get_mut(&key) else {
        return;
    };
    entry
        .slots
        .commit_front(revision, applied_damage, full_damage);
    if let (Some(tex), Some(fourcc)) =
        (entry.slots.front.texture.as_ref(), entry.slots.front.fourcc)
    {
        shm_textures.insert(
            key,
            make_cached(
                Rc::clone(tex),
                revision,
                entry.slots.front.width,
                entry.slots.front.height,
                fourcc,
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, rc::Rc};

    use ash::vk;

    use crate::{
        cpu_worker::{CpuJobOutcome, ShmCopyError},
        kms::DrmFourcc,
        region::{DamageRegion, RectI},
        render::{AsyncShmDamage, AsyncShmEvent, BoundedLruCache, ShmTextureKey},
    };

    use super::{
        build_dmabuf_copy_regions, build_staging_copy_regions, commit_front_with,
        staging_bucket_size, udmabuf_vkbuffer_aligned, StageFailure, StageTransition,
        VulkanDoubleBufferedShm, VulkanSurfaceShm, VulkanTransferStage,
    };

    #[test]
    fn double_buffer_flip_accumulates_damage_onto_demoted_back() {
        let mut slots = VulkanDoubleBufferedShm::<&'static str>::new();

        // Commit 1: full upload into T1.
        let (needs_alloc, rects) =
            slots.prepare_back_upload(100, 100, DrmFourcc::Argb8888, &AsyncShmDamage::Full);
        assert!(needs_alloc);
        assert_eq!(rects, vec![RectI::new(0, 0, 100, 100).unwrap()]);
        slots.back.texture = Some("T1");
        slots.clear_back_damage();
        slots.commit_front(1, &[], true);
        assert_eq!(slots.front.texture, Some("T1"));
        assert_eq!(slots.front_revision, 1);
        assert_eq!(slots.back.texture, None);
        assert!(slots.back.full_damage);

        // Commit 2: partial damage D2, but back is unallocated so it allocates T2 and uploads full.
        let d2 = RectI::new(10, 12, 20, 15).unwrap();
        let (needs_alloc, rects) = slots.prepare_back_upload(
            100,
            100,
            DrmFourcc::Argb8888,
            &AsyncShmDamage::Partial(vec![d2]),
        );
        assert!(needs_alloc);
        assert_eq!(rects, vec![RectI::new(0, 0, 100, 100).unwrap()]);
        slots.back.texture = Some("T2");
        slots.clear_back_damage();
        slots.commit_front(2, &[d2], false);
        assert_eq!(slots.front.texture, Some("T2"));
        assert_eq!(slots.front_revision, 2);
        assert_eq!(slots.back.texture, Some("T1"));
        assert!(!slots.back.full_damage);

        // Commit 3: partial damage D3 targeting demoted T1 must upload D2 U D3.
        let d3 = RectI::new(50, 60, 10, 10).unwrap();
        let (needs_alloc, rects) = slots.prepare_back_upload(
            100,
            100,
            DrmFourcc::Argb8888,
            &AsyncShmDamage::Partial(vec![d3]),
        );
        assert!(!needs_alloc);
        let mut expected = DamageRegion::new();
        expected.add_rect(d2);
        expected.add_rect(d3);
        assert_eq!(rects, expected.rects());
        slots.clear_back_damage();
        slots.commit_front(3, &[d3], false);
        assert_eq!(slots.front.texture, Some("T1"));
        assert_eq!(slots.front_revision, 3);
        assert_eq!(slots.back.texture, Some("T2"));

        // Size change on next commit reallocates T2 and resets to full damage.
        let d4 = RectI::new(0, 0, 8, 8).unwrap();
        let (needs_alloc, rects) = slots.prepare_back_upload(
            120,
            80,
            DrmFourcc::Argb8888,
            &AsyncShmDamage::Partial(vec![d4]),
        );
        assert!(needs_alloc);
        assert_eq!(rects, vec![RectI::new(0, 0, 120, 80).unwrap()]);
        assert_eq!(slots.back.texture, None);
    }

    #[test]
    fn build_staging_copy_regions_computes_aligned_offsets_and_extents() {
        let width = 17;
        let height = 10;
        let bpp = 4;
        let staging_stride = (width as usize * bpp).next_multiple_of(4);
        assert_eq!(staging_stride, 68);

        let rects = [
            // Out-of-bounds: skipped.
            RectI::new(20, 0, 4, 4).unwrap(),
            // Empty: skipped.
            RectI::new(1, 1, 0, 3).unwrap(),
            // Clamped from (-2, 3, 6, 4) -> (0, 3, 4, 4).
            RectI::new(-2, 3, 6, 4).unwrap(),
            // Clamped from (12, 7, 10, 10) -> (12, 7, 5, 3).
            RectI::new(12, 7, 10, 10).unwrap(),
        ];

        let regions = build_staging_copy_regions(width, height, staging_stride, bpp, &rects);
        assert_eq!(regions.len(), 2);

        assert_eq!(regions[0].buffer_offset, (3 * staging_stride) as u64);
        assert_eq!(regions[0].buffer_offset % 4, 0);
        assert_eq!(regions[0].buffer_offset % bpp as u64, 0);
        assert_eq!(regions[0].buffer_row_length, 17);
        assert_eq!(regions[0].buffer_image_height, 10);
        assert_eq!(regions[0].image_offset, vk::Offset3D { x: 0, y: 3, z: 0 });
        assert_eq!(regions[0].image_extent, vk::Extent3D { width: 4, height: 4, depth: 1 });

        assert_eq!(regions[1].buffer_offset, (7 * staging_stride + 12 * bpp) as u64);
        assert_eq!(regions[1].buffer_offset % 4, 0);
        assert_eq!(regions[1].buffer_offset % bpp as u64, 0);
        assert_eq!(regions[1].buffer_row_length, 17);
        assert_eq!(regions[1].buffer_image_height, 10);
        assert_eq!(regions[1].image_offset, vk::Offset3D { x: 12, y: 7, z: 0 });
        assert_eq!(regions[1].image_extent, vk::Extent3D { width: 5, height: 3, depth: 1 });
    }

    #[test]
    fn staging_parallel_completion_works_in_both_orders() {
        // Order A: graphics release SyncFile completes first, then CpuJob completes.
        let stage = VulkanTransferStage::Staging { gfx_ready: false, cpu_ready: false };
        let after_sync = match stage.on_event(AsyncShmEvent::SyncFileReady { ok: true }) {
            StageTransition::Wait(next) => next,
            other => panic!("expected Wait after first sync_file, got {other:?}"),
        };
        assert_eq!(after_sync, VulkanTransferStage::Staging { gfx_ready: true, cpu_ready: false });
        assert_eq!(
            after_sync.on_event(AsyncShmEvent::CpuJobDone(CpuJobOutcome::Completed)),
            StageTransition::SubmitTransfer
        );

        // Order B: CpuJob completes first, then graphics release SyncFile completes.
        let after_cpu = match stage.on_event(AsyncShmEvent::CpuJobDone(CpuJobOutcome::Completed)) {
            StageTransition::Wait(next) => next,
            other => panic!("expected Wait after first cpu_job, got {other:?}"),
        };
        assert_eq!(after_cpu, VulkanTransferStage::Staging { gfx_ready: false, cpu_ready: true });
        assert_eq!(
            after_cpu.on_event(AsyncShmEvent::SyncFileReady { ok: true }),
            StageTransition::SubmitTransfer
        );

        // Single-wait fast path (`gfx_ready: true` initially) proceeds straight to SubmitTransfer.
        assert_eq!(
            VulkanTransferStage::Staging { gfx_ready: true, cpu_ready: false }
                .on_event(AsyncShmEvent::CpuJobDone(CpuJobOutcome::Completed)),
            StageTransition::SubmitTransfer
        );

        // Stage 2 Transferring completion & failure.
        assert_eq!(
            VulkanTransferStage::Transferring.on_event(AsyncShmEvent::SyncFileReady { ok: true }),
            StageTransition::CompleteTransfer
        );
        assert_eq!(
            VulkanTransferStage::Transferring.on_event(AsyncShmEvent::SyncFileReady { ok: false }),
            StageTransition::Fail {
                error: StageFailure::DeviceOrUpload,
                invalidate_back_if_non_graphics: false,
                invalidate_back: true,
                retain_tombstone: false,
            }
        );
    }

    #[test]
    fn cancel_while_cpu_copying_retains_tombstone_until_cpu_done() {
        // Cancelling while CpuWorker is running converts Staging(cpu_ready: false) to tombstone.
        for initial in [
            VulkanTransferStage::Staging { gfx_ready: false, cpu_ready: false },
            VulkanTransferStage::Staging { gfx_ready: true, cpu_ready: false },
        ] {
            let tombstone = initial
                .on_cancel()
                .expect("active CpuJob must retain tombstone");
            assert_eq!(tombstone, VulkanTransferStage::CancelledInFlight);

            // SyncFile arriving while CpuWorker is still running keeps the tombstone alive.
            assert_eq!(
                tombstone.on_event(AsyncShmEvent::SyncFileReady { ok: true }),
                StageTransition::Wait(VulkanTransferStage::CancelledInFlight)
            );
            assert_eq!(
                tombstone.on_event(AsyncShmEvent::SyncFileReady { ok: false }),
                StageTransition::Wait(VulkanTransferStage::CancelledInFlight)
            );

            // Only CpuJobDone releases the tombstone so staging is never unmapped mid-copy.
            assert_eq!(
                tombstone.on_event(AsyncShmEvent::CpuJobDone(CpuJobOutcome::Completed)),
                StageTransition::Fail {
                    error: StageFailure::DeviceOrUpload,
                    invalidate_back_if_non_graphics: false,
                    invalidate_back: false,
                    retain_tombstone: false,
                }
            );
        }

        // SyncFile failure while CpuWorker is still running also retains a tombstone until CpuJobDone.
        assert_eq!(
            VulkanTransferStage::Staging { gfx_ready: false, cpu_ready: false }
                .on_event(AsyncShmEvent::SyncFileReady { ok: false }),
            StageTransition::Fail {
                error: StageFailure::DeviceOrUpload,
                invalidate_back_if_non_graphics: false,
                invalidate_back: true,
                retain_tombstone: true,
            }
        );

        // Cancelling when CpuWorker is NOT active removes immediately (no tombstone).
        assert_eq!(
            VulkanTransferStage::Staging { gfx_ready: false, cpu_ready: true }.on_cancel(),
            None
        );
        assert_eq!(VulkanTransferStage::Transferring.on_cancel(), None);
    }

    #[test]
    fn truncated_cpu_outcome_maps_to_truncated_error() {
        for stage in [
            VulkanTransferStage::Staging { gfx_ready: false, cpu_ready: false },
            VulkanTransferStage::Staging { gfx_ready: true, cpu_ready: false },
        ] {
            assert_eq!(
                stage.on_event(AsyncShmEvent::CpuJobDone(CpuJobOutcome::Failed(
                    ShmCopyError::Truncated
                ))),
                StageTransition::Fail {
                    error: StageFailure::Truncated,
                    invalidate_back_if_non_graphics: true,
                    invalidate_back: false,
                    retain_tombstone: false,
                }
            );
            assert_eq!(
                stage.on_event(AsyncShmEvent::CpuJobDone(CpuJobOutcome::Failed(ShmCopyError::Io(
                    libc::EIO
                )))),
                StageTransition::Fail {
                    error: StageFailure::DeviceOrUpload,
                    invalidate_back_if_non_graphics: true,
                    invalidate_back: false,
                    retain_tombstone: false,
                }
            );
            assert_eq!(
                stage.on_event(AsyncShmEvent::CpuJobDone(CpuJobOutcome::Cancelled)),
                StageTransition::Fail {
                    error: StageFailure::DeviceOrUpload,
                    invalidate_back_if_non_graphics: true,
                    invalidate_back: false,
                    retain_tombstone: false,
                }
            );
        }
    }

    #[test]
    fn udmabuf_vkbuffer_alignment_and_subpage_copy_regions() {
        assert!(!udmabuf_vkbuffer_aligned(0, 16, 0));
        assert!(udmabuf_vkbuffer_aligned(0, 16, 4));
        assert!(udmabuf_vkbuffer_aligned(256, 80, 4));
        assert!(udmabuf_vkbuffer_aligned(4, 12, 4));
        assert!(!udmabuf_vkbuffer_aligned(2, 16, 4));
        assert!(!udmabuf_vkbuffer_aligned(0, 14, 4));
        assert!(udmabuf_vkbuffer_aligned(8, 32, 8));
        assert!(!udmabuf_vkbuffer_aligned(4, 32, 8));
        assert!(!udmabuf_vkbuffer_aligned(0, 28, 8));

        // Unaligned offset/stride or stride < width * bpp returns empty.
        let full = [RectI::new(0, 0, 17, 10).unwrap()];
        assert!(build_dmabuf_copy_regions(17, 10, 2, 80, 4, &full).is_empty());
        assert!(build_dmabuf_copy_regions(17, 10, 256, 70, 4, &full).is_empty());
        assert!(build_dmabuf_copy_regions(17, 10, 256, 64, 4, &full).is_empty());

        let base_offset = 256usize;
        let src_stride = 80usize;
        let bpp = 4usize;
        let rects = [
            RectI::new(20, 0, 4, 4).unwrap(),
            RectI::new(1, 1, 0, 3).unwrap(),
            RectI::new(-2, 3, 6, 4).unwrap(),
            RectI::new(12, 7, 10, 10).unwrap(),
        ];
        let regions = build_dmabuf_copy_regions(17, 10, base_offset, src_stride, bpp, &rects);
        assert_eq!(regions.len(), 2);

        assert_eq!(regions[0].buffer_offset, (base_offset + 3 * src_stride) as u64);
        assert_eq!(regions[0].buffer_row_length, 20);
        assert_eq!(regions[0].buffer_image_height, 10);
        assert_eq!(regions[0].image_offset, vk::Offset3D { x: 0, y: 3, z: 0 });
        assert_eq!(regions[0].image_extent, vk::Extent3D { width: 4, height: 4, depth: 1 });

        assert_eq!(regions[1].buffer_offset, (base_offset + 7 * src_stride + 12 * bpp) as u64);
        assert_eq!(regions[1].buffer_row_length, 20);
        assert_eq!(regions[1].buffer_image_height, 10);
        assert_eq!(regions[1].image_offset, vk::Offset3D { x: 12, y: 7, z: 0 });
        assert_eq!(regions[1].image_extent, vk::Extent3D { width: 5, height: 3, depth: 1 });
    }

    #[test]
    fn zero_copy_commit_front_invalidates_retained_writable_slots() {
        let key = ShmTextureKey::next();
        let mut pending_zero_copy = BTreeMap::new();
        let mut surfaces = BoundedLruCache::new(8);
        let mut shm_textures = BoundedLruCache::new(8);

        // Seed retained writable double-buffered slots for `key`.
        let mut surface_shm = VulkanSurfaceShm::<&'static str>::default();
        let (_, _) =
            surface_shm
                .slots
                .prepare_back_upload(4, 4, DrmFourcc::Argb8888, &AsyncShmDamage::Full);
        surface_shm.slots.back.texture = Some(Rc::new("writable_slot_1"));
        surface_shm.slots.clear_back_damage();
        surfaces.insert(key, surface_shm);
        commit_front_with(
            &mut pending_zero_copy,
            &mut surfaces,
            &mut shm_textures,
            key,
            1,
            &[],
            true,
            |tex, rev, w, h, fourcc| (tex, rev, w, h, fourcc),
        );
        assert_eq!(*shm_textures.peek(&key).unwrap().0, "writable_slot_1");
        assert!(surfaces.peek(&key).is_some());

        // Committing a pending zero-copy texture must promote it to `shm_textures` AND drop
        // all retained writable slots in `surfaces` so a later fallback never reuses stale pixels.
        pending_zero_copy.insert(key, (Rc::new("zero_copy_udmabuf"), 4, 4, DrmFourcc::Argb8888));
        commit_front_with(
            &mut pending_zero_copy,
            &mut surfaces,
            &mut shm_textures,
            key,
            2,
            &[],
            true,
            |tex, rev, w, h, fourcc| (tex, rev, w, h, fourcc),
        );
        assert!(pending_zero_copy.is_empty());
        assert!(surfaces.peek(&key).is_none());
        let cached = shm_textures.peek(&key).unwrap();
        assert_eq!(*cached.0, "zero_copy_udmabuf");
        assert_eq!(cached.1, 2);
    }

    #[test]
    fn staging_bucket_size_rounds_to_power_of_two_with_4k_floor() {
        assert_eq!(staging_bucket_size(0), 4096);
        assert_eq!(staging_bucket_size(1), 4096);
        assert_eq!(staging_bucket_size(4096), 4096);
        assert_eq!(staging_bucket_size(4097), 8192);
        assert_eq!(staging_bucket_size(8_294_400), 8_388_608);
    }
}
