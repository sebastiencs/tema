//! AMDGPU double-buffered SHM slot tracking and async upload state.

use std::{collections::BTreeMap, os::fd::OwnedFd, rc::Rc};

use crate::{
    cpu_worker::{CpuJobOutcome, RawDstSlice, ShmCopyError, ShmCopyJob},
    dmabuf::{DmaBuf, DmaBufId, DmaBufPlane},
    drm::Modifier,
    kms::DrmFourcc,
    region::{DamageRegion, RectI, MAX_DAMAGE_RECTS},
    render::{
        AsyncShmDamage, AsyncShmError, AsyncShmEvent, AsyncShmPending, AsyncShmStep,
        AsyncShmTransferId, AsyncShmUploadRequest, BoundedLruCache, RendererError, ShmTextureKey,
    },
};

use super::{descriptors::GFX11_LINEAR_ALIGN_BYTES, resources::AmdGpuTexture};

/// Returns whether a `/dev/udmabuf` sub-offset and row stride satisfy GFX11 linear texture alignment.
pub(super) fn amdgpu_udmabuf_linear_aligned(offset: usize, stride: usize) -> bool {
    let align = GFX11_LINEAR_ALIGN_BYTES as usize;
    offset % align == 0 && stride % align == 0
}

/// Abstraction over an AMDGPU async SHM BO target so the state machine (`AmdAsyncShmState<T>`)
/// can be unit-tested deterministically without a real AMDGPU render node.
pub(super) trait AsyncShmTarget {
    fn mapped_write_target(&self) -> Option<(*mut u8, usize, usize)>;
    fn unsignaled_gfx_use_fd(&self) -> std::io::Result<Option<OwnedFd>>;
}

impl AsyncShmTarget for AmdGpuTexture {
    fn mapped_write_target(&self) -> Option<(*mut u8, usize, usize)> {
        AmdGpuTexture::mapped_write_target(self)
    }

    fn unsignaled_gfx_use_fd(&self) -> std::io::Result<Option<OwnedFd>> {
        AmdGpuTexture::unsignaled_gfx_use_fd(self)
    }
}

/// Pure double-buffered damage tracker (generic over texture payload `T`).
#[derive(Debug)]
pub(super) struct DoubleBufferedSlot<T> {
    pub texture: Option<T>,
    pub width: i32,
    pub height: i32,
    pub fourcc: Option<DrmFourcc>,
    pub damage: DamageRegion,
    pub full_damage: bool,
}

impl<T> Default for DoubleBufferedSlot<T> {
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

#[derive(Debug)]
pub(super) struct DoubleBufferedShm<T> {
    pub front: DoubleBufferedSlot<T>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub front_revision: u64,
    pub back: DoubleBufferedSlot<T>,
}

impl<T> Default for DoubleBufferedShm<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> DoubleBufferedShm<T> {
    pub(super) fn new() -> Self {
        Self {
            front: DoubleBufferedSlot::default(),
            front_revision: 0,
            back: DoubleBufferedSlot::default(),
        }
    }

    /// Compute the effective upload rects for `back` given incoming `(width, height, fourcc, damage)`,
    /// unioning onto `back.damage` (or promoting to full if `back` is missing / incompatible / already full).
    /// Returns `(needs_alloc, upload_rects)` where `upload_rects` is clamped to `0..width x 0..height`.
    pub(super) fn prepare_back_upload(
        &mut self,
        width: i32,
        height: i32,
        fourcc: DrmFourcc,
        damage: &AsyncShmDamage,
    ) -> (bool, Vec<RectI>) {
        let Some(bounds) = RectI::new(0, 0, width, height) else {
            return (false, Vec::new());
        };

        let compatible = self.back.texture.is_some()
            && self.back.width == width
            && self.back.height == height
            && self.back.fourcc == Some(fourcc);

        if !compatible {
            self.back.texture = None;
            self.back.width = width;
            self.back.height = height;
            self.back.fourcc = Some(fourcc);
            self.back.damage.clear();
            self.back.full_damage = true;
            return (true, vec![bounds]);
        }

        match damage {
            AsyncShmDamage::Full => {
                self.back.full_damage = true;
                self.back.damage.clear();
                (false, vec![bounds])
            }
            AsyncShmDamage::Partial(rects) => {
                if self.back.full_damage {
                    return (false, vec![bounds]);
                }
                if !self.back.damage.is_empty() {
                    self.back.damage.intersect_rect(bounds);
                }
                for rect in rects {
                    if let Some(clamped) = rect.intersection(bounds) {
                        if !clamped.is_empty() {
                            self.back.damage.add_rect_capped(clamped, MAX_DAMAGE_RECTS);
                        }
                    }
                }
                (false, self.back.damage.rects().to_vec())
            }
        }
    }

    /// Promote `back` to `front` on commit apply, stamp `revision` on `front`, clear the new
    /// `front`'s damage, and union `applied_damage` (or `full_damage`) onto the demoted `back`
    /// so the next commit targeting `back` never reverts pixels to an older frame.
    pub(super) fn commit_front(
        &mut self,
        revision: u64,
        applied_damage: &[RectI],
        full_damage: bool,
    ) {
        if self.back.texture.is_none() {
            return;
        }
        std::mem::swap(&mut self.front, &mut self.back);
        self.front_revision = revision;
        self.front.damage.clear();
        self.front.full_damage = false;

        if full_damage || self.back.texture.is_none() {
            self.back.full_damage = true;
            self.back.damage.clear();
        } else {
            for rect in applied_damage {
                self.back.damage.add_rect_capped(*rect, MAX_DAMAGE_RECTS);
            }
        }
    }
}

pub(super) enum AmdTransferStage {
    /// Waiting on `back` BO's `last_gfx_use` `sync_file` before writing into its mapped memory.
    WaitingGfxIdle { pending_job: ShmCopyJob },
    /// `CpuWorker` is actively copying/preading into `back`'s mapped BO.
    CopyingCpu,
    /// Transfer was cancelled while `CpuWorker` was active; `back_texture` is retained until
    /// `CpuJobDone` arrives so `GpuBo` is never unmapped mid-copy.
    CancelledInFlight,
}

pub(super) struct AmdAsyncTransfer<T> {
    pub key: ShmTextureKey,
    pub back_texture: Rc<T>,
    pub stage: AmdTransferStage,
}

pub(super) struct AmdAsyncShmState<T = AmdGpuTexture> {
    pub surfaces: BoundedLruCache<ShmTextureKey, DoubleBufferedShm<Rc<T>>>,
    pub transfers: BTreeMap<AsyncShmTransferId, AmdAsyncTransfer<T>>,
    pub pending_zero_copy: BTreeMap<ShmTextureKey, (Rc<T>, i32, i32, DrmFourcc)>,
}

impl<T: AsyncShmTarget> AmdAsyncShmState<T> {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            surfaces: BoundedLruCache::new(capacity),
            transfers: BTreeMap::new(),
            pending_zero_copy: BTreeMap::new(),
        }
    }

    pub(super) fn try_stage_zero_copy(
        &mut self,
        request: &AsyncShmUploadRequest,
        import_dmabuf: impl FnOnce(&DmaBuf) -> Result<T, RendererError>,
    ) -> Option<AsyncShmStep> {
        let u = request.udmabuf.as_ref()?;
        if u.zero_copy_rejected.get() {
            return None;
        }
        let width = i32::try_from(request.desc.width).ok()?;
        let height = i32::try_from(request.desc.height).ok()?;
        if width <= 0 || height <= 0 {
            return None;
        }
        if !amdgpu_udmabuf_linear_aligned(u.offset, request.desc.stride) {
            u.zero_copy_rejected.set(true);
            return None;
        }
        let Some(format) = crate::drm::known_format(request.fourcc) else {
            u.zero_copy_rejected.set(true);
            return None;
        };
        let (Ok(offset), Ok(stride)) =
            (u32::try_from(u.offset), u32::try_from(request.desc.stride))
        else {
            u.zero_copy_rejected.set(true);
            return None;
        };
        let fd = u.fd.try_clone().ok()?;
        let dmabuf = DmaBuf {
            id: DmaBufId::next(),
            width,
            height,
            format,
            modifier: Modifier::LINEAR,
            planes: Box::new([DmaBufPlane { offset, stride, fd }]),
            sampling_device: None,
        };
        match import_dmabuf(&dmabuf) {
            Ok(tex) => {
                self.pending_zero_copy
                    .insert(request.key, (Rc::new(tex), width, height, request.fourcc));
                Some(AsyncShmStep::Ready)
            }
            Err(_) => {
                u.zero_copy_rejected.set(true);
                None
            }
        }
    }

    fn detach_back_if_matching(&mut self, key: &ShmTextureKey, back_texture: &Rc<T>) {
        if let Some(entry) = self.surfaces.get_mut(key) {
            if entry
                .back
                .texture
                .as_ref()
                .is_some_and(|tex| Rc::ptr_eq(tex, back_texture))
            {
                entry.back.texture = None;
                entry.back.full_damage = true;
                entry.back.damage.clear();
            }
        }
    }

    pub(super) fn begin_upload(
        &mut self,
        transfer_id: AsyncShmTransferId,
        request: AsyncShmUploadRequest,
        alloc: impl FnOnce(i32, i32, DrmFourcc) -> Result<T, RendererError>,
    ) -> AsyncShmStep {
        self.pending_zero_copy.remove(&request.key);

        let Ok(width) = i32::try_from(request.desc.width) else {
            return AsyncShmStep::Failed(AsyncShmError::UploadFailed);
        };
        let Ok(height) = i32::try_from(request.desc.height) else {
            return AsyncShmStep::Failed(AsyncShmError::UploadFailed);
        };
        if width <= 0 || height <= 0 {
            return AsyncShmStep::Failed(AsyncShmError::UploadFailed);
        }

        if self.surfaces.peek(&request.key).is_none() {
            self.surfaces.insert(request.key, DoubleBufferedShm::new());
        }
        let Some(entry) = self.surfaces.get_mut(&request.key) else {
            return AsyncShmStep::Failed(AsyncShmError::UploadFailed);
        };

        let (needs_alloc, upload_rects) =
            entry.prepare_back_upload(width, height, request.fourcc, &request.damage);
        if upload_rects.is_empty() && !needs_alloc {
            return AsyncShmStep::Ready;
        }

        let back_tex = if needs_alloc {
            let tex = match alloc(width, height, request.fourcc) {
                Ok(tex) => Rc::new(tex),
                Err(RendererError::DeviceLost) => {
                    return AsyncShmStep::Failed(AsyncShmError::DeviceLost);
                }
                Err(_) => {
                    return AsyncShmStep::Failed(AsyncShmError::UploadFailed);
                }
            };
            entry.back.texture = Some(Rc::clone(&tex));
            entry.back.width = width;
            entry.back.height = height;
            entry.back.fourcc = Some(request.fourcc);
            tex
        } else {
            let Some(existing) = entry.back.texture.as_ref() else {
                return AsyncShmStep::Failed(AsyncShmError::UploadFailed);
            };
            Rc::clone(existing)
        };

        let Some((dst_ptr, dst_len, dst_stride)) = back_tex.mapped_write_target() else {
            return AsyncShmStep::Failed(AsyncShmError::UploadFailed);
        };

        // Safety: `back_tex` owns the `GpuBo` keeping `dst_ptr..dst_ptr + dst_len` mapped and
        // writable, and `self.transfers` retains `back_tex` until `CpuJobDone` or `cancel_all`
        // (after `CpuWorker::drain_tag`).
        let job = ShmCopyJob {
            tag: request.tag,
            backing: request.desc.backing,
            width: request.desc.width,
            height: request.desc.height,
            src_stride: request.desc.stride,
            bpp: request.desc.bpp,
            dst: unsafe { RawDstSlice::new(dst_ptr, dst_len, dst_stride) },
            rects: upload_rects,
        };

        match back_tex.unsignaled_gfx_use_fd() {
            Err(_) => AsyncShmStep::Failed(AsyncShmError::UploadFailed),
            Ok(Some(sync_fd)) => {
                self.transfers.insert(
                    transfer_id,
                    AmdAsyncTransfer {
                        key: request.key,
                        back_texture: back_tex,
                        stage: AmdTransferStage::WaitingGfxIdle { pending_job: job },
                    },
                );
                AsyncShmStep::Pending(AsyncShmPending { sync_file: Some(sync_fd), cpu_job: None })
            }
            Ok(None) => {
                self.transfers.insert(
                    transfer_id,
                    AmdAsyncTransfer {
                        key: request.key,
                        back_texture: back_tex,
                        stage: AmdTransferStage::CopyingCpu,
                    },
                );
                AsyncShmStep::Pending(AsyncShmPending { sync_file: None, cpu_job: Some(job) })
            }
        }
    }

    pub(super) fn advance_upload(
        &mut self,
        transfer_id: AsyncShmTransferId,
        event: AsyncShmEvent,
        device_lost: bool,
    ) -> AsyncShmStep {
        let Some(transfer) = self.transfers.remove(&transfer_id) else {
            return if device_lost {
                AsyncShmStep::Failed(AsyncShmError::DeviceLost)
            } else {
                AsyncShmStep::Ready
            };
        };

        let AmdAsyncTransfer { key, back_texture, stage } = transfer;
        match (stage, event) {
            (AmdTransferStage::CancelledInFlight, AsyncShmEvent::CpuJobDone(_)) => {
                drop(back_texture);
                AsyncShmStep::Ready
            }
            (
                AmdTransferStage::WaitingGfxIdle { pending_job },
                AsyncShmEvent::SyncFileReady { ok },
            ) => {
                if device_lost {
                    drop(back_texture);
                    return AsyncShmStep::Failed(AsyncShmError::DeviceLost);
                }
                if !ok {
                    return AsyncShmStep::Failed(AsyncShmError::UploadFailed);
                }
                self.transfers.insert(
                    transfer_id,
                    AmdAsyncTransfer { key, back_texture, stage: AmdTransferStage::CopyingCpu },
                );
                AsyncShmStep::Pending(AsyncShmPending {
                    sync_file: None,
                    cpu_job: Some(pending_job),
                })
            }
            (AmdTransferStage::CopyingCpu, AsyncShmEvent::CpuJobDone(outcome)) => {
                if device_lost {
                    drop(back_texture);
                    return AsyncShmStep::Failed(AsyncShmError::DeviceLost);
                }
                match outcome {
                    CpuJobOutcome::Completed => {
                        if let Some(entry) = self.surfaces.get_mut(&key) {
                            if entry
                                .back
                                .texture
                                .as_ref()
                                .is_some_and(|tex| Rc::ptr_eq(tex, &back_texture))
                            {
                                entry.back.damage.clear();
                                entry.back.full_damage = false;
                            }
                        }
                        AsyncShmStep::Ready
                    }
                    CpuJobOutcome::Cancelled => {
                        self.detach_back_if_matching(&key, &back_texture);
                        AsyncShmStep::Failed(AsyncShmError::UploadFailed)
                    }
                    CpuJobOutcome::Failed(ShmCopyError::Truncated) => {
                        self.detach_back_if_matching(&key, &back_texture);
                        AsyncShmStep::Failed(AsyncShmError::Truncated)
                    }
                    CpuJobOutcome::Failed(_) => {
                        self.detach_back_if_matching(&key, &back_texture);
                        AsyncShmStep::Failed(AsyncShmError::UploadFailed)
                    }
                }
            }
            _ => AsyncShmStep::Failed(AsyncShmError::UploadFailed),
        }
    }

    pub(super) fn cancel_upload(&mut self, transfer_id: AsyncShmTransferId) {
        let Some(transfer) = self.transfers.get_mut(&transfer_id) else {
            return;
        };
        match transfer.stage {
            AmdTransferStage::CopyingCpu => {
                let key = transfer.key;
                let back_texture = Rc::clone(&transfer.back_texture);
                transfer.stage = AmdTransferStage::CancelledInFlight;
                self.detach_back_if_matching(&key, &back_texture);
            }
            AmdTransferStage::CancelledInFlight => {}
            AmdTransferStage::WaitingGfxIdle { .. } => {
                self.transfers.remove(&transfer_id);
            }
        }
    }

    pub(super) fn on_device_lost(&mut self) {
        self.surfaces.clear();
        self.pending_zero_copy.clear();
        self.transfers.retain(|_, transfer| match transfer.stage {
            AmdTransferStage::WaitingGfxIdle { .. } => false,
            AmdTransferStage::CopyingCpu => {
                transfer.stage = AmdTransferStage::CancelledInFlight;
                true
            }
            AmdTransferStage::CancelledInFlight => true,
        });
    }

    pub(super) fn commit_front(
        &mut self,
        key: ShmTextureKey,
        revision: u64,
        applied_damage: &[RectI],
        full_damage: bool,
    ) -> Option<(Rc<T>, i32, i32, DrmFourcc)> {
        if let Some((tex, width, height, fourcc)) = self.pending_zero_copy.remove(&key) {
            self.surfaces.remove(&key);
            return Some((tex, width, height, fourcc));
        }
        let entry = self.surfaces.get_mut(&key)?;
        if entry.back.texture.is_none() {
            return None;
        }
        entry.commit_front(revision, applied_damage, full_damage);
        let tex = entry.front.texture.as_ref()?;
        let fourcc = entry.front.fourcc?;
        Some((Rc::clone(tex), entry.front.width, entry.front.height, fourcc))
    }

    pub(super) fn cancel_all(&mut self) {
        self.transfers.clear();
        self.surfaces.clear();
        self.pending_zero_copy.clear();
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{buffer_content::ShmReadDesc, wayland_objects::wl_shm_pool::ShmReadBacking},
        std::{
            cell::{Cell, RefCell, UnsafeCell},
            os::fd::{AsFd, FromRawFd},
            sync::Arc,
        },
    };

    struct FakeTarget {
        buf: UnsafeCell<Vec<u8>>,
        stride: usize,
        unsignaled_fd: RefCell<Option<OwnedFd>>,
        dropped: Rc<Cell<bool>>,
    }

    impl FakeTarget {
        fn new(
            width: usize,
            height: usize,
            unsignaled_fd: Option<OwnedFd>,
        ) -> (Self, Rc<Cell<bool>>) {
            let stride = width * 4;
            let dropped = Rc::new(Cell::new(false));
            let target = Self {
                buf: UnsafeCell::new(vec![0u8; stride * height]),
                stride,
                unsignaled_fd: RefCell::new(unsignaled_fd),
                dropped: Rc::clone(&dropped),
            };
            (target, dropped)
        }
    }

    impl Drop for FakeTarget {
        fn drop(&mut self) {
            self.dropped.set(true);
        }
    }

    impl AsyncShmTarget for FakeTarget {
        fn mapped_write_target(&self) -> Option<(*mut u8, usize, usize)> {
            // Safety: tests only inspect pointer/len/stride for `ShmCopyJob` construction.
            let vec = unsafe { &mut *self.buf.get() };
            Some((vec.as_mut_ptr(), vec.len(), self.stride))
        }

        fn unsignaled_gfx_use_fd(&self) -> std::io::Result<Option<OwnedFd>> {
            match self.unsignaled_fd.borrow().as_ref() {
                Some(fd) => fd.as_fd().try_clone_to_owned().map(Some),
                None => Ok(None),
            }
        }
    }

    fn dummy_fd() -> OwnedFd {
        let raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        assert!(raw >= 0);
        unsafe { OwnedFd::from_raw_fd(raw) }
    }

    fn make_upload_request(
        key: ShmTextureKey,
        width: usize,
        height: usize,
        damage: AsyncShmDamage,
    ) -> AsyncShmUploadRequest {
        let stride = width * 4;
        AsyncShmUploadRequest {
            key,
            tag: 42,
            desc: ShmReadDesc {
                backing: ShmReadBacking::Fd {
                    fd: Arc::new(dummy_fd()),
                    offset: 0,
                    length: stride * height,
                },
                width,
                height,
                stride,
                bpp: 4,
            },
            fourcc: DrmFourcc::Argb8888,
            damage,
            udmabuf: None,
        }
    }

    #[test]
    fn double_buffer_flip_accumulates_damage_onto_demoted_back() {
        let mut db = DoubleBufferedShm::<u32>::new();
        let bounds = RectI::new(0, 0, 100, 100).unwrap();

        // Commit 1 (full -> T1)
        let (needs_alloc, rects) =
            db.prepare_back_upload(100, 100, DrmFourcc::Argb8888, &AsyncShmDamage::Full);
        assert!(needs_alloc);
        assert_eq!(rects, vec![bounds]);
        db.back.texture = Some(1);
        db.back.damage.clear();
        db.back.full_damage = false;
        db.commit_front(1, &[], true);
        assert_eq!(db.front.texture, Some(1));
        assert_eq!(db.front_revision, 1);
        assert!(db.back.texture.is_none());

        // Commit 2 (partial D2 -> T2)
        let d2 = RectI::new(10, 10, 20, 20).unwrap();
        let (needs_alloc, rects) = db.prepare_back_upload(
            100,
            100,
            DrmFourcc::Argb8888,
            &AsyncShmDamage::Partial(vec![d2]),
        );
        assert!(needs_alloc);
        assert_eq!(rects, vec![bounds]);
        db.back.texture = Some(2);
        db.back.damage.clear();
        db.back.full_damage = false;
        db.commit_front(2, &[d2], false);
        assert_eq!(db.front.texture, Some(2));
        assert_eq!(db.front_revision, 2);
        assert_eq!(db.back.texture, Some(1));
        assert!(!db.back.full_damage);

        // Commit 3 (partial D3 -> T1): upload rects must include D2 U D3, not just D3.
        let d3 = RectI::new(50, 50, 15, 15).unwrap();
        let (needs_alloc, rects) = db.prepare_back_upload(
            100,
            100,
            DrmFourcc::Argb8888,
            &AsyncShmDamage::Partial(vec![d3]),
        );
        assert!(!needs_alloc);
        assert_eq!(db.back.texture, Some(1));

        let mut actual = DamageRegion::new();
        for rect in &rects {
            actual.add_rect(*rect);
        }
        let mut expected = DamageRegion::new();
        expected.add_rect(d2);
        expected.add_rect(d3);
        assert_eq!(actual, expected);
        assert_ne!(rects, vec![bounds]);
    }

    #[test]
    fn double_buffer_size_or_format_change_reallocates_and_marks_full() {
        let mut db = DoubleBufferedShm::<u32>::new();
        let bounds_100 = RectI::new(0, 0, 100, 100).unwrap();
        let d2 = RectI::new(10, 10, 20, 20).unwrap();
        let d3 = RectI::new(5, 5, 10, 10).unwrap();

        // Populate front = T2, back = T1 (100x100 Argb8888) with partial damage d2.
        db.prepare_back_upload(100, 100, DrmFourcc::Argb8888, &AsyncShmDamage::Full);
        db.back.texture = Some(1);
        db.back.damage.clear();
        db.back.full_damage = false;
        db.commit_front(1, &[], true);

        db.prepare_back_upload(100, 100, DrmFourcc::Argb8888, &AsyncShmDamage::Partial(vec![d2]));
        db.back.texture = Some(2);
        db.back.damage.clear();
        db.back.full_damage = false;
        db.commit_front(2, &[d2], false);
        assert_eq!(db.back.texture, Some(1));

        // Size change must reallocate back and require full upload.
        let bounds_120 = RectI::new(0, 0, 120, 100).unwrap();
        let (needs_alloc, rects) = db.prepare_back_upload(
            120,
            100,
            DrmFourcc::Argb8888,
            &AsyncShmDamage::Partial(vec![d3]),
        );
        assert!(needs_alloc);
        assert!(db.back.texture.is_none());
        assert!(db.back.full_damage);
        assert_eq!(rects, vec![bounds_120]);

        // Install T3 (120x100 Argb8888) and clear damage as if upload completed.
        db.back.texture = Some(3);
        db.back.damage.clear();
        db.back.full_damage = false;

        // Format change at same size must also reallocate back and require full upload.
        let (needs_alloc, rects) = db.prepare_back_upload(
            120,
            100,
            DrmFourcc::Xrgb8888,
            &AsyncShmDamage::Partial(vec![d3]),
        );
        assert!(needs_alloc);
        assert!(db.back.texture.is_none());
        assert!(db.back.full_damage);
        assert_eq!(rects, vec![bounds_120]);
        assert_ne!(bounds_100, bounds_120);
    }

    #[test]
    fn double_buffer_full_damage_promotes_back_to_full() {
        let mut db = DoubleBufferedShm::<u32>::new();
        let bounds = RectI::new(0, 0, 80, 60).unwrap();
        let d1 = RectI::new(0, 0, 10, 10).unwrap();
        let d2 = RectI::new(20, 20, 10, 10).unwrap();

        // Populate front = T2, back = T1.
        db.prepare_back_upload(80, 60, DrmFourcc::Argb8888, &AsyncShmDamage::Full);
        db.back.texture = Some(1);
        db.back.damage.clear();
        db.back.full_damage = false;
        db.commit_front(1, &[], true);

        db.prepare_back_upload(80, 60, DrmFourcc::Argb8888, &AsyncShmDamage::Full);
        db.back.texture = Some(2);
        db.back.damage.clear();
        db.back.full_damage = false;

        // Commit 2 applies partial d1 first, then commit_front with full_damage=true promotes demoted back to full.
        db.commit_front(2, &[d1], true);
        assert!(db.back.full_damage);
        assert!(db.back.damage.is_empty());

        // Subsequent partial upload on back must return full bounds.
        let (needs_alloc, rects) =
            db.prepare_back_upload(80, 60, DrmFourcc::Argb8888, &AsyncShmDamage::Partial(vec![d2]));
        assert!(!needs_alloc);
        assert_eq!(rects, vec![bounds]);

        // Reset back's full_damage with partial damage, then send AsyncShmDamage::Full.
        db.back.damage.clear();
        db.back.full_damage = false;
        let (needs_alloc, rects) =
            db.prepare_back_upload(80, 60, DrmFourcc::Argb8888, &AsyncShmDamage::Partial(vec![d1]));
        assert!(!needs_alloc);
        assert_eq!(rects, vec![d1]);

        let (needs_alloc, rects) =
            db.prepare_back_upload(80, 60, DrmFourcc::Argb8888, &AsyncShmDamage::Full);
        assert!(!needs_alloc);
        assert!(db.back.full_damage);
        assert!(db.back.damage.is_empty());
        assert_eq!(rects, vec![bounds]);
    }

    #[test]
    fn state_machine_waits_for_sync_file_then_submits_cpu_job() {
        let mut state = AmdAsyncShmState::<FakeTarget>::new(4);
        let key = ShmTextureKey::next();
        let tid = AsyncShmTransferId(1);
        let (target, dropped) = FakeTarget::new(8, 6, Some(dummy_fd()));
        let mut target_opt = Some(target);

        let step = state.begin_upload(
            tid,
            make_upload_request(key, 8, 6, AsyncShmDamage::Full),
            |_, _, _| Ok(target_opt.take().unwrap()),
        );
        match step {
            AsyncShmStep::Pending(pending) => {
                assert!(pending.sync_file.is_some());
                assert!(pending.cpu_job.is_none());
            }
            other => panic!("expected Pending(sync_file), got {other:?}"),
        }
        assert!(matches!(
            state.transfers.get(&tid).map(|t| &t.stage),
            Some(AmdTransferStage::WaitingGfxIdle { .. })
        ));

        let step = state.advance_upload(tid, AsyncShmEvent::SyncFileReady { ok: true }, false);
        match step {
            AsyncShmStep::Pending(pending) => {
                assert!(pending.sync_file.is_none());
                let job = pending.cpu_job.expect("expected cpu_job after sync_file");
                assert_eq!(job.tag, 42);
                assert_eq!(job.width, 8);
                assert_eq!(job.height, 6);
                assert_eq!(job.src_stride, 32);
                assert_eq!(job.bpp, 4);
                assert_eq!(job.rects, vec![RectI::new(0, 0, 8, 6).unwrap()]);
            }
            other => panic!("expected Pending(cpu_job), got {other:?}"),
        }
        assert!(matches!(
            state.transfers.get(&tid).map(|t| &t.stage),
            Some(AmdTransferStage::CopyingCpu)
        ));

        let step =
            state.advance_upload(tid, AsyncShmEvent::CpuJobDone(CpuJobOutcome::Completed), false);
        assert!(matches!(step, AsyncShmStep::Ready));
        assert!(state.transfers.is_empty());

        let entry = state.surfaces.peek(&key).unwrap();
        assert!(!entry.back.full_damage);
        assert!(entry.back.damage.is_empty());

        let (_, w, h, fourcc) = state.commit_front(key, 7, &[], true).expect("commit_front");
        assert_eq!((w, h, fourcc), (8, 6, DrmFourcc::Argb8888));
        assert_eq!(state.surfaces.peek(&key).unwrap().front_revision, 7);
        assert!(!dropped.get());
    }

    #[test]
    fn cancel_while_copying_cpu_detaches_back_and_retains_tombstone() {
        let mut state = AmdAsyncShmState::<FakeTarget>::new(4);
        let key = ShmTextureKey::next();
        let tid1 = AsyncShmTransferId(10);
        let (target1, dropped1) = FakeTarget::new(4, 4, None);
        let mut target1_opt = Some(target1);

        let step = state.begin_upload(
            tid1,
            make_upload_request(key, 4, 4, AsyncShmDamage::Full),
            |_, _, _| Ok(target1_opt.take().unwrap()),
        );
        assert!(matches!(
            step,
            AsyncShmStep::Pending(AsyncShmPending { sync_file: None, cpu_job: Some(_) })
        ));
        let weak1 = Rc::downgrade(
            state
                .surfaces
                .peek(&key)
                .unwrap()
                .back
                .texture
                .as_ref()
                .unwrap(),
        );

        state.cancel_upload(tid1);

        let entry = state.surfaces.peek(&key).unwrap();
        assert!(entry.back.texture.is_none());
        assert!(entry.back.full_damage);
        assert!(entry.back.damage.is_empty());
        assert!(matches!(
            state.transfers.get(&tid1).map(|t| &t.stage),
            Some(AmdTransferStage::CancelledInFlight)
        ));
        assert!(!dropped1.get());
        assert_eq!(weak1.strong_count(), 1);

        // A new upload for the same key allocates a fresh BO and does not touch the tombstone.
        let tid2 = AsyncShmTransferId(11);
        let (target2, dropped2) = FakeTarget::new(4, 4, None);
        let mut target2_opt = Some(target2);
        let step2 = state.begin_upload(
            tid2,
            make_upload_request(key, 4, 4, AsyncShmDamage::Full),
            |_, _, _| Ok(target2_opt.take().unwrap()),
        );
        assert!(matches!(
            step2,
            AsyncShmStep::Pending(AsyncShmPending { sync_file: None, cpu_job: Some(_) })
        ));
        assert!(!dropped1.get());
        assert!(!dropped2.get());

        // Once CpuJobDone arrives for tid1, the tombstone is safely dropped.
        let done1 =
            state.advance_upload(tid1, AsyncShmEvent::CpuJobDone(CpuJobOutcome::Completed), false);
        assert!(matches!(done1, AsyncShmStep::Ready));
        assert!(!state.transfers.contains_key(&tid1));
        assert!(dropped1.get());
        assert_eq!(weak1.strong_count(), 0);

        // tid2 remains active and its back texture stays alive.
        assert!(matches!(
            state.transfers.get(&tid2).map(|t| &t.stage),
            Some(AmdTransferStage::CopyingCpu)
        ));
        assert!(!dropped2.get());
    }

    #[test]
    fn on_device_lost_retains_in_flight_cpu_tombstone_and_fails_waiting_transfer() {
        let mut state = AmdAsyncShmState::<FakeTarget>::new(4);
        let key_wait = ShmTextureKey::next();
        let key_copy = ShmTextureKey::next();
        let tid_wait = AsyncShmTransferId(20);
        let tid_copy = AsyncShmTransferId(21);

        let (t_wait, dropped_wait) = FakeTarget::new(4, 4, Some(dummy_fd()));
        let mut t_wait_opt = Some(t_wait);
        let step_wait = state.begin_upload(
            tid_wait,
            make_upload_request(key_wait, 4, 4, AsyncShmDamage::Full),
            |_, _, _| Ok(t_wait_opt.take().unwrap()),
        );
        assert!(matches!(
            step_wait,
            AsyncShmStep::Pending(AsyncShmPending { sync_file: Some(_), cpu_job: None })
        ));

        let (t_copy, dropped_copy) = FakeTarget::new(4, 4, None);
        let mut t_copy_opt = Some(t_copy);
        let step_copy = state.begin_upload(
            tid_copy,
            make_upload_request(key_copy, 4, 4, AsyncShmDamage::Full),
            |_, _, _| Ok(t_copy_opt.take().unwrap()),
        );
        assert!(matches!(
            step_copy,
            AsyncShmStep::Pending(AsyncShmPending { sync_file: None, cpu_job: Some(_) })
        ));

        state.on_device_lost();

        assert!(state.surfaces.is_empty());
        assert!(!state.transfers.contains_key(&tid_wait));
        assert!(dropped_wait.get());

        // Waiting transfer fails with DeviceLost when its sync_file event arrives.
        let wait_step =
            state.advance_upload(tid_wait, AsyncShmEvent::SyncFileReady { ok: true }, true);
        assert!(matches!(wait_step, AsyncShmStep::Failed(AsyncShmError::DeviceLost)));

        // In-flight CPU transfer is retained as CancelledInFlight until CpuJobDone arrives.
        assert!(matches!(
            state.transfers.get(&tid_copy).map(|t| &t.stage),
            Some(AmdTransferStage::CancelledInFlight)
        ));
        assert!(!dropped_copy.get());

        let copy_done = state.advance_upload(
            tid_copy,
            AsyncShmEvent::CpuJobDone(CpuJobOutcome::Completed),
            true,
        );
        assert!(matches!(copy_done, AsyncShmStep::Ready));
        assert!(dropped_copy.get());
        assert!(state.transfers.is_empty());
    }

    #[test]
    fn truncated_cpu_outcome_maps_to_async_shm_truncated_error() {
        let mut state = AmdAsyncShmState::<FakeTarget>::new(4);
        let key = ShmTextureKey::next();
        let tid = AsyncShmTransferId(30);
        let (target, dropped) = FakeTarget::new(4, 4, None);
        let mut target_opt = Some(target);

        let step = state.begin_upload(
            tid,
            make_upload_request(key, 4, 4, AsyncShmDamage::Full),
            |_, _, _| Ok(target_opt.take().unwrap()),
        );
        assert!(matches!(
            step,
            AsyncShmStep::Pending(AsyncShmPending { sync_file: None, cpu_job: Some(_) })
        ));
        assert!(state.surfaces.peek(&key).unwrap().back.texture.is_some());

        let step = state.advance_upload(
            tid,
            AsyncShmEvent::CpuJobDone(CpuJobOutcome::Failed(ShmCopyError::Truncated)),
            false,
        );
        assert!(matches!(step, AsyncShmStep::Failed(AsyncShmError::Truncated)));
        assert!(dropped.get());

        let entry = state.surfaces.peek(&key).unwrap();
        assert!(entry.back.texture.is_none());
        assert!(entry.back.full_damage);
        assert!(entry.back.damage.is_empty());
        assert!(state.commit_front(key, 1, &[], true).is_none());
    }

    #[test]
    fn cancel_all_clears_transfers_and_surfaces() {
        let mut state = AmdAsyncShmState::<FakeTarget>::new(4);
        let key_wait = ShmTextureKey::next();
        let key_copy = ShmTextureKey::next();
        let key_committed = ShmTextureKey::next();

        let (t_wait, dropped_wait) = FakeTarget::new(4, 4, Some(dummy_fd()));
        let mut t_wait_opt = Some(t_wait);
        let _ = state.begin_upload(
            AsyncShmTransferId(40),
            make_upload_request(key_wait, 4, 4, AsyncShmDamage::Full),
            |_, _, _| Ok(t_wait_opt.take().unwrap()),
        );

        let (t_copy, dropped_copy) = FakeTarget::new(4, 4, None);
        let mut t_copy_opt = Some(t_copy);
        let _ = state.begin_upload(
            AsyncShmTransferId(41),
            make_upload_request(key_copy, 4, 4, AsyncShmDamage::Full),
            |_, _, _| Ok(t_copy_opt.take().unwrap()),
        );

        let (t_front, dropped_front) = FakeTarget::new(4, 4, None);
        let mut t_front_opt = Some(t_front);
        let tid_front = AsyncShmTransferId(42);
        let _ = state.begin_upload(
            tid_front,
            make_upload_request(key_committed, 4, 4, AsyncShmDamage::Full),
            |_, _, _| Ok(t_front_opt.take().unwrap()),
        );
        let _ = state.advance_upload(
            tid_front,
            AsyncShmEvent::CpuJobDone(CpuJobOutcome::Completed),
            false,
        );
        assert!(state.commit_front(key_committed, 1, &[], true).is_some());

        assert!(!state.transfers.is_empty());
        assert_eq!(state.surfaces.len(), 3);

        state.cancel_all();

        assert!(state.transfers.is_empty());
        assert!(state.surfaces.is_empty());
        assert!(dropped_wait.get());
        assert!(dropped_copy.get());
        assert!(dropped_front.get());
    }

    fn make_udmabuf(offset: usize, size: usize) -> crate::buffer_content::ShmUdmabuf {
        crate::buffer_content::ShmUdmabuf {
            fd: Arc::new(dummy_fd()),
            offset,
            size,
            zero_copy_rejected: Rc::new(Cell::new(false)),
        }
    }

    #[test]
    fn udmabuf_alignment_requires_256_byte_offset_and_stride() {
        assert!(amdgpu_udmabuf_linear_aligned(0, 256));
        assert!(amdgpu_udmabuf_linear_aligned(256, 512));
        assert!(amdgpu_udmabuf_linear_aligned(4096, 1024));
        assert!(!amdgpu_udmabuf_linear_aligned(128, 256));
        assert!(!amdgpu_udmabuf_linear_aligned(0, 260));
        assert!(!amdgpu_udmabuf_linear_aligned(4, 64));

        let mut state = AmdAsyncShmState::<FakeTarget>::new(4);
        let key = ShmTextureKey::next();

        // Unaligned stride (64 * 4 = 256 is aligned, so use width=4 -> stride=16) rejects without calling import_dmabuf.
        let mut req_unaligned_stride = make_upload_request(key, 4, 4, AsyncShmDamage::Full);
        let u_stride = make_udmabuf(0, 4096);
        req_unaligned_stride.udmabuf = Some(u_stride.clone());
        let mut import_called = false;
        assert!(state
            .try_stage_zero_copy(&req_unaligned_stride, |_| {
                import_called = true;
                Err(RendererError::ImportFailed)
            })
            .is_none());
        assert!(!import_called);
        assert!(u_stride.zero_copy_rejected.get());

        // Unaligned offset (stride=256, offset=128) also rejects without calling import_dmabuf.
        let mut req_unaligned_offset = make_upload_request(key, 64, 4, AsyncShmDamage::Full);
        let u_offset = make_udmabuf(128, 4096);
        req_unaligned_offset.udmabuf = Some(u_offset.clone());
        assert!(state
            .try_stage_zero_copy(&req_unaligned_offset, |_| {
                import_called = true;
                Err(RendererError::ImportFailed)
            })
            .is_none());
        assert!(!import_called);
        assert!(u_offset.zero_copy_rejected.get());

        // Failed import sets zero_copy_rejected and returns None; subsequent calls skip import_dmabuf.
        let mut req_fail = make_upload_request(key, 64, 4, AsyncShmDamage::Full);
        let u_fail = make_udmabuf(256, 4096);
        req_fail.udmabuf = Some(u_fail.clone());
        assert!(state
            .try_stage_zero_copy(&req_fail, |_| {
                import_called = true;
                Err(RendererError::ImportFailed)
            })
            .is_none());
        assert!(import_called);
        assert!(u_fail.zero_copy_rejected.get());

        import_called = false;
        assert!(state
            .try_stage_zero_copy(&req_fail, |_| {
                import_called = true;
                Err(RendererError::ImportFailed)
            })
            .is_none());
        assert!(!import_called);

        // Aligned offset and stride succeeds and stages Ready in pending_zero_copy.
        let mut req_ok = make_upload_request(key, 64, 4, AsyncShmDamage::Full);
        let u_ok = make_udmabuf(256, 4096);
        req_ok.udmabuf = Some(u_ok.clone());
        let (target, _dropped) = FakeTarget::new(64, 4, None);
        let mut target_opt = Some(target);
        let step = state.try_stage_zero_copy(&req_ok, |dmabuf| {
            assert_eq!(dmabuf.modifier, Modifier::LINEAR);
            assert_eq!(dmabuf.planes.len(), 1);
            assert_eq!(dmabuf.planes[0].offset, 256);
            assert_eq!(dmabuf.planes[0].stride, 256);
            Ok(target_opt.take().unwrap())
        });
        assert!(matches!(step, Some(AsyncShmStep::Ready)));
        assert!(!u_ok.zero_copy_rejected.get());
        assert!(state.pending_zero_copy.contains_key(&key));
    }

    #[test]
    fn zero_copy_commit_front_invalidates_retained_writable_slots() {
        let mut state = AmdAsyncShmState::<FakeTarget>::new(4);
        let key = ShmTextureKey::next();

        // Populate both front and back writable slots via two normal CpuWorker commits.
        let (t1, dropped1) = FakeTarget::new(64, 4, None);
        let mut t1_opt = Some(t1);
        let tid1 = AsyncShmTransferId(100);
        let _ = state.begin_upload(
            tid1,
            make_upload_request(key, 64, 4, AsyncShmDamage::Full),
            |_, _, _| Ok(t1_opt.take().unwrap()),
        );
        assert!(matches!(
            state.advance_upload(tid1, AsyncShmEvent::CpuJobDone(CpuJobOutcome::Completed), false),
            AsyncShmStep::Ready
        ));
        assert!(state.commit_front(key, 1, &[], true).is_some());

        let (t2, dropped2) = FakeTarget::new(64, 4, None);
        let mut t2_opt = Some(t2);
        let tid2 = AsyncShmTransferId(101);
        let _ = state.begin_upload(
            tid2,
            make_upload_request(key, 64, 4, AsyncShmDamage::Full),
            |_, _, _| Ok(t2_opt.take().unwrap()),
        );
        assert!(matches!(
            state.advance_upload(tid2, AsyncShmEvent::CpuJobDone(CpuJobOutcome::Completed), false),
            AsyncShmStep::Ready
        ));
        assert!(state.commit_front(key, 2, &[], true).is_some());
        assert!(state.surfaces.peek(&key).is_some());
        assert!(!dropped1.get());
        assert!(!dropped2.get());

        // Stage and commit a zero-copy texture: both retained writable slots must be dropped.
        let mut zc_req = make_upload_request(key, 64, 4, AsyncShmDamage::Full);
        zc_req.udmabuf = Some(make_udmabuf(0, 4096));
        let (zc_target, dropped_zc) = FakeTarget::new(64, 4, None);
        let mut zc_opt = Some(zc_target);
        let zc_step = state.try_stage_zero_copy(&zc_req, |_| Ok(zc_opt.take().unwrap()));
        assert!(matches!(zc_step, Some(AsyncShmStep::Ready)));

        let (committed, w, h, fourcc) = state.commit_front(key, 3, &[], true).expect("zc commit");
        assert_eq!((w, h, fourcc), (64, 4, DrmFourcc::Argb8888));
        assert!(state.pending_zero_copy.is_empty());
        assert!(state.surfaces.peek(&key).is_none());
        assert!(dropped1.get());
        assert!(dropped2.get());
        assert!(!dropped_zc.get());
        drop(committed);
        assert!(dropped_zc.get());

        // Falling back to CpuWorker in begin_upload clears any uncommitted pending_zero_copy entry.
        let (zc_stale, dropped_stale) = FakeTarget::new(64, 4, None);
        let mut zc_stale_opt = Some(zc_stale);
        assert!(matches!(
            state.try_stage_zero_copy(&zc_req, |_| Ok(zc_stale_opt.take().unwrap())),
            Some(AsyncShmStep::Ready)
        ));
        assert!(state.pending_zero_copy.contains_key(&key));

        let (t3, dropped3) = FakeTarget::new(64, 4, None);
        let mut t3_opt = Some(t3);
        let tid3 = AsyncShmTransferId(102);
        let step3 = state.begin_upload(
            tid3,
            make_upload_request(key, 64, 4, AsyncShmDamage::Full),
            |_, _, _| Ok(t3_opt.take().unwrap()),
        );
        assert!(matches!(step3, AsyncShmStep::Pending(_)));
        assert!(!state.pending_zero_copy.contains_key(&key));
        assert!(dropped_stale.get());
        assert!(!dropped3.get());
    }
}
