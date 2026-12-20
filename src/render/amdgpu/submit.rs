#![allow(dead_code)]

use std::{
    any::Any,
    hint::spin_loop,
    os::fd::OwnedFd,
    ptr,
    rc::Rc,
    sync::atomic::{fence, Ordering},
    thread,
    time::{Duration, Instant},
};

use super::{
    device::AmdGpuDevice,
    ioctl::{
        amdgpu_cs_raw, amdgpu_ctx_alloc, amdgpu_ctx_free, amdgpu_info_uq_fw_areas_gfx,
        amdgpu_userq_create, amdgpu_userq_free, amdgpu_userq_signal_raw, amdgpu_userq_wait_raw,
        is_device_lost_errno, AmdGpuBoListEntry, AmdGpuBoListIn, AmdGpuCsChunk, AmdGpuCsChunkIb,
        AmdGpuCsChunkSem, AmdGpuUserqFenceInfo, AmdGpuUserqMqdGfx11, AmdGpuUserqSignal,
        AmdGpuUserqWait, AMDGPU_CHUNK_ID_BO_HANDLES, AMDGPU_CHUNK_ID_IB,
        AMDGPU_CHUNK_ID_SYNCOBJ_IN, AMDGPU_CHUNK_ID_SYNCOBJ_OUT, AMDGPU_HW_IP_GFX,
        AMDGPU_USERQ_CREATE_FLAGS_QUEUE_PRIORITY_NORMAL_LOW,
    },
    memory::{BoDomain, GpuBo},
    pm4::Pm4Builder,
    sync::{SyncObj, SyncPollStatus, SyncWaitError},
    va::VaZone,
};

const RING_BYTES: u64 = 65536;
const RING_DWORDS: u64 = 16384;
const RING_USABLE_DWORDS: u64 = RING_DWORDS - 16;
const MAX_IB_DWORDS: u32 = 0xFFFFF;
const RELEASE_MEM_DWORDS: u64 = 8;
const PROTECTED_FENCE_SIGNAL_DWORDS: u64 = 2;
const RING_SPACE_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const DRAIN_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const VM_TIMELINE_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
pub const MAX_FREE_SYNCOBJS: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransportKind {
    Userq,
    Cs,
}

pub struct SubmitRequest<'a> {
    /// 32-byte aligned GPU VA of the PM4 indirect buffer.
    pub ib_va: u64,
    /// Number of dwords in the IB; must satisfy `0 < ib_dwords <= 0xFFFFF` and `ib_dwords % 8 == 0`.
    pub ib_dwords: u32,
    /// Foreign PRIME dma-buf BO handles read by this submission (sampled textures).
    pub foreign_read_bos: &'a [u32],
    /// Foreign PRIME dma-buf BO handles written by this submission (external output target).
    pub foreign_write_bos: &'a [u32],
    /// Binary drm_syncobj handles to wait on before executing this submission.
    pub wait_syncobjs: &'a [u32],
    /// Latest VM timeline point to wait on (used by USERQ; ignored by CS).
    pub vm_timeline_point: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SubmitError {
    DeviceLost(String),
    Timeout(String),
    Other(String),
}

impl std::fmt::Display for SubmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DeviceLost(msg) | Self::Timeout(msg) | Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl SubmitError {
    pub fn is_terminal_loss(&self) -> bool {
        matches!(self, Self::DeviceLost(_) | Self::Timeout(_))
    }
}

pub struct PendingFrame {
    completion: Option<SyncObj>,
    resources: Option<Box<dyn Any>>,
    skip_wait_on_drop: bool,
}

impl Drop for PendingFrame {
    fn drop(&mut self) {
        if !self.skip_wait_on_drop {
            if let Some(ref completion) = self.completion {
                if matches!(completion.poll_status(), SyncPollStatus::Pending) {
                    if let Err(err) = completion.wait_cpu(DRAIN_WAIT_TIMEOUT) {
                        log::warn!("PendingFrame dropped while unsignaled and wait failed: {err}");
                    }
                }
            }
        }
        self.resources.take();
    }
}

impl PendingFrame {
    #[cfg(test)]
    pub(crate) fn from_syncobj_for_test(completion: SyncObj) -> Self {
        Self {
            completion: Some(completion),
            resources: None,
            skip_wait_on_drop: false,
        }
    }

    pub fn poll_status(&self) -> SyncPollStatus {
        self.completion
            .as_ref()
            .map_or(SyncPollStatus::Signaled, SyncObj::poll_status)
    }

    pub fn is_signaled(&self) -> bool {
        self.completion.as_ref().is_none_or(SyncObj::is_signaled)
    }

    pub fn wait_cpu_typed(&self, timeout: Duration) -> Result<(), SyncWaitError> {
        self.completion
            .as_ref()
            .ok_or_else(|| SyncWaitError::Other("missing completion syncobj".to_string()))?
            .wait_cpu_typed(timeout)
    }

    pub fn wait_cpu(&self, timeout: Duration) -> Result<(), String> {
        self.completion
            .as_ref()
            .ok_or_else(|| "missing completion syncobj".to_string())?
            .wait_cpu(timeout)
    }

    pub fn export_sync_file(&self) -> Result<OwnedFd, String> {
        self.completion
            .as_ref()
            .ok_or_else(|| "missing completion syncobj".to_string())?
            .export_sync_file()
    }

    pub fn syncobj_handle(&self) -> u32 {
        self.completion.as_ref().map_or(0, SyncObj::handle)
    }

    /// Release retained resources immediately without blocking on a wedged/lost GPU fence.
    pub fn abandon(mut self) {
        self.skip_wait_on_drop = true;
        self.resources.take();
    }

    /// Consume a frame whose completion fence is ALREADY known signaled (`Signaled` or `wait_cpu_typed == Ok(())`).
    /// Disables Drop wait and hands back `(completion, resources)` for pooling.
    pub fn into_completed(mut self) -> (Option<SyncObj>, Option<Box<dyn Any>>) {
        self.skip_wait_on_drop = true;
        (self.completion.take(), self.resources.take())
    }
}

pub struct QueueSubmitter {
    device: Rc<AmdGpuDevice>,
    inner: SubmitterInner,
    free_syncobjs: Vec<SyncObj>,
}

enum SubmitterInner {
    Userq(UserqSubmitter),
    Cs(CsSubmitter),
}

impl QueueSubmitter {
    pub fn new(device: &Rc<AmdGpuDevice>) -> Result<Self, String> {
        if device.supports_gfx_userq() {
            match UserqSubmitter::new(device) {
                Ok(userq) => Ok(Self {
                    device: Rc::clone(device),
                    inner: SubmitterInner::Userq(userq),
                    free_syncobjs: Vec::new(),
                }),
                Err(err) => {
                    if device.info().available_gfx_rings != 0 {
                        log::warn!(
                            "AMDGPU USERQ initialization failed ({err}); falling back to AMDGPU_CS"
                        );
                        let cs = CsSubmitter::new(device)?;
                        Ok(Self {
                            device: Rc::clone(device),
                            inner: SubmitterInner::Cs(cs),
                            free_syncobjs: Vec::new(),
                        })
                    } else {
                        Err(err)
                    }
                }
            }
        } else {
            log::info!("AMDGPU kernel user queues are disabled; using AMDGPU_CS transport");
            let cs = CsSubmitter::new(device)?;
            Ok(Self {
                device: Rc::clone(device),
                inner: SubmitterInner::Cs(cs),
                free_syncobjs: Vec::new(),
            })
        }
    }

    pub fn kind(&self) -> TransportKind {
        match self.inner {
            SubmitterInner::Userq(_) => TransportKind::Userq,
            SubmitterInner::Cs(_) => TransportKind::Cs,
        }
    }

    pub fn mark_lost(&mut self) {
        self.clear_syncobj_pool();
        if let SubmitterInner::Userq(userq) = &mut self.inner {
            userq.lost = true;
        }
    }

    fn checkout_syncobj(&mut self) -> Result<SyncObj, String> {
        while let Some(syncobj) = self.free_syncobjs.pop() {
            if syncobj.reset().is_ok() {
                return Ok(syncobj);
            }
        }
        SyncObj::new(&self.device, false)
    }

    pub fn recycle_syncobj(&mut self, syncobj: SyncObj) {
        if let SubmitterInner::Userq(ref userq) = self.inner {
            if userq.lost {
                return;
            }
        }
        if self.free_syncobjs.len() < MAX_FREE_SYNCOBJS {
            self.free_syncobjs.push(syncobj);
        }
    }

    pub fn clear_syncobj_pool(&mut self) {
        self.free_syncobjs.clear();
    }

    #[cfg(test)]
    pub fn free_syncobjs_len(&self) -> usize {
        self.free_syncobjs.len()
    }

    pub fn submit_typed(
        &mut self,
        request: &SubmitRequest<'_>,
        retained: Box<dyn Any>,
    ) -> Result<PendingFrame, SubmitError> {
        if let SubmitterInner::Userq(ref userq) = self.inner {
            if userq.lost {
                return Err(SubmitError::DeviceLost("AMDGPU USERQ already lost".to_string()));
            }
        }
        let completion = self.checkout_syncobj().map_err(SubmitError::Other)?;
        match &mut self.inner {
            SubmitterInner::Userq(userq) => userq.submit_typed(request, completion, retained),
            SubmitterInner::Cs(cs) => cs.submit_typed(request, completion, retained),
        }
    }

    pub fn submit(
        &mut self,
        request: &SubmitRequest<'_>,
        retained: Box<dyn Any>,
    ) -> Result<PendingFrame, String> {
        self.submit_typed(request, retained)
            .map_err(|e| e.to_string())
    }
}

fn validate_submit_request(request: &SubmitRequest<'_>) -> Result<(), String> {
    if request.ib_va % 32 != 0 {
        return Err(format!("IB GPU VA {:#x} is not 32-byte aligned", request.ib_va));
    }
    if request.ib_dwords == 0 || request.ib_dwords > MAX_IB_DWORDS {
        return Err(format!(
            "IB dword count {} must be in 1..={MAX_IB_DWORDS:#x}",
            request.ib_dwords
        ));
    }
    if request.ib_dwords % 8 != 0 {
        return Err(format!(
            "IB dword count {} is not a multiple of 8 dwords (32 bytes)",
            request.ib_dwords
        ));
    }
    Ok(())
}

/// Deduplicates foreign write and read BO handles, ensuring `WRITE` strictly dominates `READ`.
fn dedup_foreign_bos(foreign_read_bos: &[u32], foreign_write_bos: &[u32]) -> (Vec<u32>, Vec<u32>) {
    let mut write_bos = Vec::with_capacity(foreign_write_bos.len());
    for &handle in foreign_write_bos {
        if !write_bos.contains(&handle) {
            write_bos.push(handle);
        }
    }
    let mut read_bos = Vec::with_capacity(foreign_read_bos.len());
    for &handle in foreign_read_bos {
        if !write_bos.contains(&handle) && !read_bos.contains(&handle) {
            read_bos.push(handle);
        }
    }
    (read_bos, write_bos)
}

#[inline]
fn slice_ptr_u32(slice: &[u32]) -> u64 {
    if slice.is_empty() {
        0
    } else {
        slice.as_ptr() as u64
    }
}

#[inline]
fn slice_ptr_u64(slice: &[u64]) -> u64 {
    if slice.is_empty() {
        0
    } else {
        slice.as_ptr() as u64
    }
}

fn build_userq_wait_args(
    queue_id: u32,
    write_bos: &[u32],
    read_bos: &[u32],
    wait_syncobjs: &[u32],
    timeline_handles: &[u32],
    timeline_points: &[u64],
) -> Result<AmdGpuUserqWait, String> {
    if timeline_handles.len() != timeline_points.len() {
        return Err("USERQ_WAIT timeline handles and points length mismatch".to_string());
    }
    let num_syncobj_handles = u16::try_from(wait_syncobjs.len())
        .map_err(|_| "too many wait syncobjs for AMDGPU_USERQ_WAIT".to_string())?;
    let num_syncobj_timeline_handles = u16::try_from(timeline_handles.len())
        .map_err(|_| "too many timeline syncobjs for AMDGPU_USERQ_WAIT".to_string())?;
    let num_bo_read_handles = u32::try_from(write_bos.len())
        .map_err(|_| "too many write BOs for AMDGPU_USERQ_WAIT".to_string())?;
    let num_bo_write_handles = u32::try_from(read_bos.len())
        .map_err(|_| "too many read BOs for AMDGPU_USERQ_WAIT".to_string())?;

    // Polarity: write_bos wait on DMA_RESV_USAGE_READ (bo_read_handles),
    // while read_bos wait on DMA_RESV_USAGE_WRITE (bo_write_handles).
    Ok(AmdGpuUserqWait {
        waitq_id: queue_id,
        pad: 0,
        syncobj_handles: slice_ptr_u32(wait_syncobjs),
        syncobj_timeline_handles: slice_ptr_u32(timeline_handles),
        syncobj_timeline_points: slice_ptr_u64(timeline_points),
        bo_read_handles: slice_ptr_u32(write_bos),
        bo_write_handles: slice_ptr_u32(read_bos),
        num_syncobj_timeline_handles,
        num_fences: 0,
        num_syncobj_handles,
        pad0: 0,
        num_bo_read_handles,
        num_bo_write_handles,
        out_fences: 0,
    })
}

fn build_userq_signal_args(
    queue_id: u32,
    completion_handles: &[u32],
    read_bos: &[u32],
    write_bos: &[u32],
) -> Result<AmdGpuUserqSignal, String> {
    let num_syncobj_handles = u16::try_from(completion_handles.len())
        .map_err(|_| "too many signal syncobjs for AMDGPU_USERQ_SIGNAL".to_string())?;
    let num_bo_read_handles = u32::try_from(read_bos.len())
        .map_err(|_| "too many read BOs for AMDGPU_USERQ_SIGNAL".to_string())?;
    let num_bo_write_handles = u32::try_from(write_bos.len())
        .map_err(|_| "too many write BOs for AMDGPU_USERQ_SIGNAL".to_string())?;

    Ok(AmdGpuUserqSignal {
        queue_id,
        pad: 0,
        syncobj_handles: slice_ptr_u32(completion_handles),
        num_syncobj_handles,
        pad0: 0,
        pad1: 0,
        bo_read_handles: slice_ptr_u32(read_bos),
        bo_write_handles: slice_ptr_u32(write_bos),
        num_bo_read_handles,
        num_bo_write_handles,
    })
}

fn build_userq_ring_packets(
    next_wptr: u64,
    user_fence_va: u64,
    ib_va: u64,
    ib_dwords: u32,
    fences: &[AmdGpuUserqFenceInfo],
) -> (Pm4Builder, u64) {
    let mut builder = Pm4Builder::new();
    if !fences.is_empty() {
        let wait_pairs: Vec<(u64, u64)> = fences.iter().map(|f| (f.va, f.value)).collect();
        builder.fence_wait_multi(&wait_pairs);
    }
    builder.indirect_buffer(ib_va, ib_dwords, true);

    let final_next_wptr =
        next_wptr + builder.len() as u64 + RELEASE_MEM_DWORDS + PROTECTED_FENCE_SIGNAL_DWORDS;
    builder.release_mem_fence64(user_fence_va, final_next_wptr, true);
    builder.protected_fence_signal();
    debug_assert_eq!(next_wptr + builder.len() as u64, final_next_wptr);

    (builder, final_next_wptr)
}

unsafe fn write_ring_dwords(ring_ptr: *mut u32, next_wptr: u64, dwords: &[u32]) {
    for (i, &dw) in dwords.iter().enumerate() {
        let idx = ((next_wptr + i as u64) & (RING_DWORDS - 1)) as usize;
        unsafe { ptr::write_volatile(ring_ptr.add(idx), dw) };
    }
}

fn wait_user_fence(
    user_fence_ptr: *const u64,
    target: u64,
    timeout: Duration,
) -> Result<(), String> {
    let start = Instant::now();
    let mut spins = 0u32;
    loop {
        let cur = unsafe { ptr::read_volatile(user_fence_ptr) };
        if cur >= target {
            return Ok(());
        }
        if start.elapsed() >= timeout {
            return Err(format!(
                "timed out waiting for AMDGPU USERQ fence (observed={cur}, target={target}) after {timeout:?}"
            ));
        }
        if spins < 64 {
            spins += 1;
            spin_loop();
        } else {
            thread::sleep(Duration::from_micros(50));
        }
    }
}

struct UserqSubmitter {
    device: Rc<AmdGpuDevice>,
    queue_id: u32,
    ring_ptr: *mut u32,
    user_fence_va: u64,
    user_fence_ptr: *mut u64,
    wptr_ptr: *mut u64,
    doorbell_ptr: *mut u64,
    next_wptr: u64,
    lost: bool,
    // Keep queue-backing BOs below `queue_id` and `device` so `Drop::drop` frees
    // the queue via `AMDGPU_USERQ_OP_FREE` before any BO is unmapped/closed.
    _ring_bo: GpuBo,
    _wptr_bo: GpuBo,
    _rptr_bo: GpuBo,
    _shadow_bo: GpuBo,
    _csa_bo: GpuBo,
    _doorbell_bo: GpuBo,
}

impl Drop for UserqSubmitter {
    fn drop(&mut self) {
        if !self.lost {
            if let Err(err) = wait_user_fence(
                self.user_fence_ptr.cast_const(),
                self.next_wptr,
                DRAIN_WAIT_TIMEOUT,
            ) {
                log::warn!("AMDGPU USERQ drain on drop failed: {err}");
            }
        }
        if let Err(err) = amdgpu_userq_free(self.device.raw_fd(), self.queue_id) {
            log::warn!("AMDGPU_USERQ_OP_FREE failed for queue_id={}: {err}", self.queue_id);
        }
    }
}

impl UserqSubmitter {
    fn new(device: &Rc<AmdGpuDevice>) -> Result<Self, String> {
        let uq_meta = amdgpu_info_uq_fw_areas_gfx(device.raw_fd())?;
        if uq_meta.shadow_size == 0 || uq_meta.csa_size == 0 {
            return Err(format!(
                "invalid GFX11 USERQ FW areas: shadow_size={}, csa_size={}",
                uq_meta.shadow_size, uq_meta.csa_size
            ));
        }

        let page_size = device.info().gart_page_size as u64;
        if page_size == 0 || page_size > 4096 {
            return Err(format!(
                "unsupported gart_page_size={page_size} for AMDGPU USERQ (must be in 1..=4096)"
            ));
        }

        let ring_bo = device.alloc_bo(
            BoDomain::GttUncached,
            VaZone::Main,
            RING_BYTES + page_size,
            page_size,
            true,
            true,
        )?;
        let ring_va = ring_bo
            .va()
            .ok_or_else(|| "USERQ ring BO missing GPU VA".to_string())?;
        let ring_mapped = ring_bo
            .mapped_ptr()
            .ok_or_else(|| "USERQ ring BO missing CPU mapping".to_string())?;
        let ring_ptr = ring_mapped.cast::<u32>();
        let user_fence_va = ring_va + RING_BYTES;
        let user_fence_ptr = unsafe { ring_mapped.add(RING_BYTES as usize) }.cast::<u64>();
        unsafe { ptr::write_volatile(user_fence_ptr, 0u64) };

        let wptr_bo = device.alloc_bo(
            BoDomain::GttUncached,
            VaZone::Main,
            page_size,
            page_size,
            true,
            false,
        )?;
        let wptr_va = wptr_bo
            .va()
            .ok_or_else(|| "USERQ wptr BO missing GPU VA".to_string())?;
        let wptr_ptr = wptr_bo
            .mapped_ptr()
            .ok_or_else(|| "USERQ wptr BO missing CPU mapping".to_string())?
            .cast::<u64>();
        unsafe { ptr::write_volatile(wptr_ptr, 0u64) };

        let rptr_bo = device.alloc_bo(
            BoDomain::VramUncached,
            VaZone::Main,
            page_size,
            page_size,
            false,
            false,
        )?;
        let rptr_va = rptr_bo
            .va()
            .ok_or_else(|| "USERQ rptr BO missing GPU VA".to_string())?;

        let shadow_bo = device.alloc_bo(
            BoDomain::Vram,
            VaZone::Main,
            uq_meta.shadow_size as u64,
            (uq_meta.shadow_alignment as u64).max(page_size),
            false,
            false,
        )?;
        let shadow_va = shadow_bo
            .va()
            .ok_or_else(|| "USERQ shadow BO missing GPU VA".to_string())?;

        let csa_bo = device.alloc_bo(
            BoDomain::Vram,
            VaZone::Main,
            uq_meta.csa_size as u64,
            (uq_meta.csa_alignment as u64).max(page_size),
            false,
            false,
        )?;
        let csa_va = csa_bo
            .va()
            .ok_or_else(|| "USERQ csa BO missing GPU VA".to_string())?;

        let doorbell_bo =
            device.alloc_bo(BoDomain::Doorbell, VaZone::Main, page_size, page_size, true, false)?;
        let doorbell_ptr = doorbell_bo
            .mapped_ptr()
            .ok_or_else(|| "USERQ doorbell BO missing CPU mapping".to_string())?
            .cast::<u64>();

        device.wait_vm_timeline_cpu(VM_TIMELINE_WAIT_TIMEOUT)?;

        let mqd = AmdGpuUserqMqdGfx11 { shadow_va, csa_va };
        let queue_id = amdgpu_userq_create(
            device.raw_fd(),
            AMDGPU_HW_IP_GFX,
            doorbell_bo.handle(),
            0,
            AMDGPU_USERQ_CREATE_FLAGS_QUEUE_PRIORITY_NORMAL_LOW,
            ring_va,
            RING_BYTES,
            rptr_va,
            wptr_va,
            &mqd,
        )?;

        Ok(Self {
            device: Rc::clone(device),
            queue_id,
            ring_ptr,
            user_fence_va,
            user_fence_ptr,
            wptr_ptr,
            doorbell_ptr,
            next_wptr: 0,
            lost: false,
            _ring_bo: ring_bo,
            _wptr_bo: wptr_bo,
            _rptr_bo: rptr_bo,
            _shadow_bo: shadow_bo,
            _csa_bo: csa_bo,
            _doorbell_bo: doorbell_bo,
        })
    }

    fn wait_ring_space(&self, needed_dwords: u64, timeout: Duration) -> Result<(), SubmitError> {
        let start = Instant::now();
        let mut spins = 0u32;
        loop {
            let completed = unsafe { ptr::read_volatile(self.user_fence_ptr.cast_const()) };
            if (self.next_wptr + needed_dwords).saturating_sub(completed) <= RING_USABLE_DWORDS {
                return Ok(());
            }
            if start.elapsed() >= timeout {
                return Err(SubmitError::Timeout(format!(
                    "timed out waiting for AMDGPU USERQ ring space (next_wptr={}, needed={needed_dwords}, completed={completed})",
                    self.next_wptr
                )));
            }
            if spins < 64 {
                spins += 1;
                spin_loop();
            } else {
                thread::sleep(Duration::from_micros(50));
            }
        }
    }

    fn submit_typed(
        &mut self,
        request: &SubmitRequest<'_>,
        completion: SyncObj,
        retained: Box<dyn Any>,
    ) -> Result<PendingFrame, SubmitError> {
        if self.lost {
            return Err(SubmitError::DeviceLost("AMDGPU USERQ already lost".to_string()));
        }
        validate_submit_request(request).map_err(SubmitError::Other)?;

        let (read_bos, write_bos) =
            dedup_foreign_bos(request.foreign_read_bos, request.foreign_write_bos);

        let tl_handles_storage = [self.device.vm_timeline_syncobj()];
        let tl_points_storage = [request.vm_timeline_point];
        let (tl_handles, tl_points): (&[u32], &[u64]) = if request.vm_timeline_point > 0 {
            (&tl_handles_storage, &tl_points_storage)
        } else {
            (&[], &[])
        };

        let mut wait_args = build_userq_wait_args(
            self.queue_id,
            &write_bos,
            &read_bos,
            request.wait_syncobjs,
            tl_handles,
            tl_points,
        )
        .map_err(SubmitError::Other)?;
        if let Err(err) = amdgpu_userq_wait_raw(self.device.raw_fd(), &mut wait_args) {
            let msg = format!(
                "DRM_IOCTL_AMDGPU_USERQ_WAIT failed (waitq_id={}): {err}",
                wait_args.waitq_id
            );
            if is_device_lost_errno(err.raw_os_error()) {
                self.lost = true;
                return Err(SubmitError::DeviceLost(msg));
            }
            return Err(SubmitError::Other(msg));
        }

        let fences = if wait_args.num_fences == 0 {
            Vec::new()
        } else {
            let count = wait_args.num_fences as usize;
            let mut fences = vec![AmdGpuUserqFenceInfo::default(); count];
            wait_args.out_fences = fences.as_mut_ptr() as u64;
            if let Err(err) = amdgpu_userq_wait_raw(self.device.raw_fd(), &mut wait_args) {
                let msg = format!(
                    "DRM_IOCTL_AMDGPU_USERQ_WAIT failed (waitq_id={}): {err}",
                    wait_args.waitq_id
                );
                if is_device_lost_errno(err.raw_os_error()) {
                    self.lost = true;
                    return Err(SubmitError::DeviceLost(msg));
                }
                return Err(SubmitError::Other(msg));
            }
            fences.truncate(wait_args.num_fences as usize);
            fences
        };

        let (builder, final_next_wptr) = build_userq_ring_packets(
            self.next_wptr,
            self.user_fence_va,
            request.ib_va,
            request.ib_dwords,
            &fences,
        );
        let needed_dwords = builder.len() as u64;
        if needed_dwords > RING_USABLE_DWORDS {
            return Err(SubmitError::Other(format!(
                "USERQ submission packet size ({needed_dwords} dwords) exceeds RING_USABLE_DWORDS ({RING_USABLE_DWORDS})"
            )));
        }

        let completion_handle = [completion.handle()];
        let mut signal_args =
            build_userq_signal_args(self.queue_id, &completion_handle, &read_bos, &write_bos)
                .map_err(SubmitError::Other)?;

        if let Err(err) = self.wait_ring_space(needed_dwords, RING_SPACE_WAIT_TIMEOUT) {
            if err.is_terminal_loss() {
                self.lost = true;
            }
            return Err(err);
        }

        unsafe { write_ring_dwords(self.ring_ptr, self.next_wptr, builder.as_slice()) };
        self.next_wptr = final_next_wptr;

        fence(Ordering::SeqCst);
        unsafe { ptr::write_volatile(self.wptr_ptr, final_next_wptr) };
        fence(Ordering::SeqCst);
        unsafe { ptr::write_volatile(self.doorbell_ptr, final_next_wptr) };

        if let Err(err) = amdgpu_userq_signal_raw(self.device.raw_fd(), &mut signal_args) {
            let msg = format!(
                "DRM_IOCTL_AMDGPU_USERQ_SIGNAL failed (queue_id={}): {err}",
                signal_args.queue_id
            );
            if is_device_lost_errno(err.raw_os_error()) {
                self.lost = true;
                return Err(SubmitError::DeviceLost(msg));
            }
            if let Err(wait_err) = wait_user_fence(
                self.user_fence_ptr.cast_const(),
                final_next_wptr,
                DRAIN_WAIT_TIMEOUT,
            ) {
                log::warn!(
                    "AMDGPU USERQ fallback poll after USERQ_SIGNAL error also failed: {wait_err}"
                );
                self.lost = true;
                return Err(SubmitError::Timeout(format!(
                    "{msg}; fallback wait failed: {wait_err}"
                )));
            }
            return Err(SubmitError::Other(msg));
        }

        Ok(PendingFrame {
            completion: Some(completion),
            resources: Some(retained),
            skip_wait_on_drop: false,
        })
    }
}

struct CsSubmitter {
    device: Rc<AmdGpuDevice>,
    ctx_id: u32,
}

impl Drop for CsSubmitter {
    fn drop(&mut self) {
        if let Err(err) = amdgpu_ctx_free(self.device.raw_fd(), self.ctx_id) {
            log::warn!("AMDGPU_CTX_OP_FREE_CTX failed for ctx_id={}: {err}", self.ctx_id);
        }
    }
}

impl CsSubmitter {
    fn new(device: &Rc<AmdGpuDevice>) -> Result<Self, String> {
        let ctx_id = amdgpu_ctx_alloc(device.raw_fd())?;
        Ok(Self { device: Rc::clone(device), ctx_id })
    }

    fn submit_typed(
        &mut self,
        request: &SubmitRequest<'_>,
        completion: SyncObj,
        retained: Box<dyn Any>,
    ) -> Result<PendingFrame, SubmitError> {
        validate_submit_request(request).map_err(SubmitError::Other)?;

        let (read_bos, write_bos) =
            dedup_foreign_bos(request.foreign_read_bos, request.foreign_write_bos);

        let entries: Vec<AmdGpuBoListEntry> = write_bos
            .iter()
            .chain(read_bos.iter())
            .map(|&bo_handle| AmdGpuBoListEntry { bo_handle, bo_priority: 0 })
            .collect();

        let ib_data = AmdGpuCsChunkIb {
            _pad: 0,
            flags: 0,
            va_start: request.ib_va,
            ib_bytes: request.ib_dwords * 4,
            ip_type: AMDGPU_HW_IP_GFX,
            ip_instance: 0,
            ring: 0,
        };

        let bo_list_in = AmdGpuBoListIn {
            operation: 0,
            list_handle: 0,
            bo_number: u32::try_from(entries.len()).map_err(|_| {
                SubmitError::Other("too many foreign BO handles for AMDGPU_CS".to_string())
            })?,
            bo_info_size: core::mem::size_of::<AmdGpuBoListEntry>() as u32,
            bo_info_ptr: if entries.is_empty() { 0 } else { entries.as_ptr() as u64 },
        };

        let wait_sems: Vec<AmdGpuCsChunkSem> = request
            .wait_syncobjs
            .iter()
            .map(|&handle| AmdGpuCsChunkSem { handle })
            .collect();
        let out_sem = [AmdGpuCsChunkSem { handle: completion.handle() }];

        let mut chunks = Vec::with_capacity(4);
        chunks.push(AmdGpuCsChunk {
            chunk_id: AMDGPU_CHUNK_ID_IB,
            length_dw: 8,
            chunk_data: (&raw const ib_data) as u64,
        });
        if !entries.is_empty() {
            chunks.push(AmdGpuCsChunk {
                chunk_id: AMDGPU_CHUNK_ID_BO_HANDLES,
                length_dw: 6,
                chunk_data: (&raw const bo_list_in) as u64,
            });
        }
        if !wait_sems.is_empty() {
            let wait_len = u32::try_from(wait_sems.len()).map_err(|_| {
                SubmitError::Other("too many wait syncobjs for AMDGPU_CS".to_string())
            })?;
            chunks.push(AmdGpuCsChunk {
                chunk_id: AMDGPU_CHUNK_ID_SYNCOBJ_IN,
                length_dw: wait_len,
                chunk_data: wait_sems.as_ptr() as u64,
            });
        }
        chunks.push(AmdGpuCsChunk {
            chunk_id: AMDGPU_CHUNK_ID_SYNCOBJ_OUT,
            length_dw: 1,
            chunk_data: out_sem.as_ptr() as u64,
        });

        let chunk_ptrs: Vec<u64> = chunks
            .iter()
            .map(|chunk| (chunk as *const AmdGpuCsChunk) as u64)
            .collect();
        if let Err(err) = amdgpu_cs_raw(self.device.raw_fd(), self.ctx_id, 0, &chunk_ptrs) {
            let msg = format!("DRM_IOCTL_AMDGPU_CS failed (ctx_id={}): {err}", self.ctx_id);
            if is_device_lost_errno(err.raw_os_error()) {
                return Err(SubmitError::DeviceLost(msg));
            }
            return Err(SubmitError::Other(msg));
        }

        Ok(PendingFrame {
            completion: Some(completion),
            resources: Some(retained),
            skip_wait_on_drop: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsFd;

    use crate::{
        drm::{node::open_matching_render_node, DrmFd, Modifier},
        gbm::{GbmDevice, UseFlags},
        render::amdgpu::{
            open_test_navi31,
            pm4::{
                pkt3_header, PKT3_FENCE_WAIT_MULTI, PKT3_INDIRECT_BUFFER,
                PKT3_PROTECTED_FENCE_SIGNAL, PKT3_RELEASE_MEM,
            },
        },
        sync::wait_sync_file_cpu,
    };

    use super::*;

    fn make_ib_bo(device: &Rc<AmdGpuDevice>, builder: &Pm4Builder) -> GpuBo {
        assert!(!builder.is_empty());
        assert_eq!(builder.len() % 8, 0);
        let byte_len = (builder.len() * 4) as u64;
        let mut bo = device
            .alloc_bo(BoDomain::GttUncached, VaZone::Main, byte_len.max(4096), 32, true, true)
            .expect("alloc IB BO");
        let dst = bo.as_mut_slice().expect("IB BO mapped");
        for (i, &dw) in builder.as_slice().iter().enumerate() {
            let off = i * 4;
            dst[off..off + 4].copy_from_slice(&dw.to_le_bytes());
        }
        bo
    }

    fn read_u32_volatile(bo: &GpuBo, byte_offset: usize) -> u32 {
        let base = bo.mapped_ptr().expect("mapped BO");
        unsafe { ptr::read_volatile(base.add(byte_offset).cast::<u32>()) }
    }

    fn read_u64_volatile(bo: &GpuBo, byte_offset: usize) -> u64 {
        let base = bo.mapped_ptr().expect("mapped BO");
        unsafe { ptr::read_volatile(base.add(byte_offset).cast::<u64>()) }
    }

    #[test]
    fn userq_ring_wrapping_final_wptr_and_bo_polarity() {
        // 35 fences -> FENCE_WAIT_MULTI chunking into 32 + 3
        let fences: Vec<AmdGpuUserqFenceInfo> = (0..35)
            .map(|i| AmdGpuUserqFenceInfo {
                va: 0x0001_0000_0000_0000 + (i as u64) * 8,
                value: 100 + i as u64,
            })
            .collect();
        let initial_wptr = 16380u64;
        let user_fence_va = 0x0002_0000_0001_0000u64;
        let ib_va = 0x0003_0000_0000_0020u64;
        let ib_dwords = 16u32;

        let (builder, final_next_wptr) =
            build_userq_ring_packets(initial_wptr, user_fence_va, ib_va, ib_dwords, &fences);
        let dwords = builder.as_slice();

        let wait_pkt1_len = 1 + (1 + 4 * 32);
        let wait_pkt2_len = 1 + (1 + 4 * 3);
        let ib_pkt_len = 4;
        let rm_pkt_len = 8;
        let pfs_pkt_len = 2;
        let total_len = wait_pkt1_len + wait_pkt2_len + ib_pkt_len + rm_pkt_len + pfs_pkt_len;
        assert_eq!(dwords.len(), total_len);
        assert_eq!(final_next_wptr, initial_wptr + total_len as u64);

        // Verify FENCE_WAIT_MULTI chunk headers (32 + 3)
        assert_eq!(dwords[0], pkt3_header(PKT3_FENCE_WAIT_MULTI, 1 + 4 * 32));
        assert_eq!(dwords[wait_pkt1_len], pkt3_header(PKT3_FENCE_WAIT_MULTI, 1 + 4 * 3));

        // Verify INDIRECT_BUFFER
        let ib_off = wait_pkt1_len + wait_pkt2_len;
        assert_eq!(dwords[ib_off], pkt3_header(PKT3_INDIRECT_BUFFER, 3));

        // Verify RELEASE_MEM writes exact final_next_wptr and precedes PROTECTED_FENCE_SIGNAL
        let rm_off = ib_off + ib_pkt_len;
        assert_eq!(dwords[rm_off], pkt3_header(PKT3_RELEASE_MEM, 7));
        assert_eq!(dwords[rm_off + 3], user_fence_va as u32);
        assert_eq!(dwords[rm_off + 4], (user_fence_va >> 32) as u32);
        assert_eq!(dwords[rm_off + 5], final_next_wptr as u32);
        assert_eq!(dwords[rm_off + 6], (final_next_wptr >> 32) as u32);

        let pfs_off = rm_off + rm_pkt_len;
        assert_eq!(dwords[pfs_off], pkt3_header(PKT3_PROTECTED_FENCE_SIGNAL, 1));
        assert_eq!(dwords[pfs_off + 1], 0);

        // Verify ring wrap at 16384 dwords
        let mut ring = vec![0u32; RING_DWORDS as usize];
        unsafe { write_ring_dwords(ring.as_mut_ptr(), initial_wptr, dwords) };
        assert_eq!(&ring[16380..16384], &dwords[0..4]);
        assert_eq!(&ring[0..total_len - 4], &dwords[4..]);

        // Verify BO dedup (WRITE dominates READ) and USERQ_WAIT vs USERQ_SIGNAL polarity
        let (read_bos, write_bos) = dedup_foreign_bos(&[20, 30, 40, 30], &[10, 20, 10]);
        assert_eq!(write_bos, vec![10, 20]);
        assert_eq!(read_bos, vec![30, 40]);

        let wait_syncobjs = [77u32];
        let tl_handles = [88u32];
        let tl_points = [99u64];
        let wait_args = build_userq_wait_args(
            5,
            &write_bos,
            &read_bos,
            &wait_syncobjs,
            &tl_handles,
            &tl_points,
        )
        .expect("build_userq_wait_args");
        assert_eq!(wait_args.waitq_id, 5);
        assert_eq!(wait_args.bo_read_handles, write_bos.as_ptr() as u64);
        assert_eq!(wait_args.num_bo_read_handles, 2);
        assert_eq!(wait_args.bo_write_handles, read_bos.as_ptr() as u64);
        assert_eq!(wait_args.num_bo_write_handles, 2);
        assert_eq!(wait_args.syncobj_handles, wait_syncobjs.as_ptr() as u64);
        assert_eq!(wait_args.num_syncobj_handles, 1);
        assert_eq!(wait_args.syncobj_timeline_handles, tl_handles.as_ptr() as u64);
        assert_eq!(wait_args.syncobj_timeline_points, tl_points.as_ptr() as u64);
        assert_eq!(wait_args.num_syncobj_timeline_handles, 1);

        let completion_handles = [123u32];
        let signal_args = build_userq_signal_args(5, &completion_handles, &read_bos, &write_bos)
            .expect("build_userq_signal_args");
        assert_eq!(signal_args.queue_id, 5);
        assert_eq!(signal_args.syncobj_handles, completion_handles.as_ptr() as u64);
        assert_eq!(signal_args.num_syncobj_handles, 1);
        assert_eq!(signal_args.bo_read_handles, read_bos.as_ptr() as u64);
        assert_eq!(signal_args.num_bo_read_handles, 2);
        assert_eq!(signal_args.bo_write_handles, write_bos.as_ptr() as u64);
        assert_eq!(signal_args.num_bo_write_handles, 2);

        // Empty slices must produce 0u64 pointers in both ioctl structs
        let empty_wait = build_userq_wait_args(5, &[], &[], &[], &[], &[]).unwrap();
        assert_eq!(empty_wait.syncobj_handles, 0);
        assert_eq!(empty_wait.syncobj_timeline_handles, 0);
        assert_eq!(empty_wait.syncobj_timeline_points, 0);
        assert_eq!(empty_wait.bo_read_handles, 0);
        assert_eq!(empty_wait.bo_write_handles, 0);

        let empty_signal = build_userq_signal_args(5, &[], &[], &[]).unwrap();
        assert_eq!(empty_signal.syncobj_handles, 0);
        assert_eq!(empty_signal.bo_read_handles, 0);
        assert_eq!(empty_signal.bo_write_handles, 0);
    }

    #[test]
    fn submit_rejects_invalid_ib_bounds_and_alignment() {
        let base_req = SubmitRequest {
            ib_va: 0x0001_0000_0000_0020,
            ib_dwords: 8,
            foreign_read_bos: &[],
            foreign_write_bos: &[],
            wait_syncobjs: &[],
            vm_timeline_point: 0,
        };
        assert!(validate_submit_request(&base_req).is_ok());
        assert!(validate_submit_request(&SubmitRequest { ib_dwords: 0xFFFF8, ..base_req }).is_ok());

        // Unaligned ib_va
        assert!(validate_submit_request(&SubmitRequest {
            ib_va: 0x0001_0000_0000_0004,
            ..base_req
        })
        .is_err());
        assert!(validate_submit_request(&SubmitRequest {
            ib_va: 0x0001_0000_0000_0010,
            ..base_req
        })
        .is_err());

        // Zero dwords
        assert!(validate_submit_request(&SubmitRequest { ib_dwords: 0, ..base_req }).is_err());

        // Non-8-multiple dwords
        assert!(validate_submit_request(&SubmitRequest { ib_dwords: 4, ..base_req }).is_err());
        assert!(validate_submit_request(&SubmitRequest { ib_dwords: 9, ..base_req }).is_err());

        // > 0xFFFFF dwords
        assert!(
            validate_submit_request(&SubmitRequest { ib_dwords: 0x10_0000, ..base_req }).is_err()
        );
    }

    #[test]
    fn submit_error_classifies_terminal_loss_and_errno() {
        assert!(is_device_lost_errno(Some(libc::ECANCELED)));
        assert!(is_device_lost_errno(Some(libc::ENODEV)));
        assert!(!is_device_lost_errno(Some(libc::EINVAL)));
        assert!(!is_device_lost_errno(Some(libc::ETIME)));
        assert!(!is_device_lost_errno(None));

        assert!(SubmitError::DeviceLost("lost".to_string()).is_terminal_loss());
        assert!(SubmitError::Timeout("timeout".to_string()).is_terminal_loss());
        assert!(!SubmitError::Other("other".to_string()).is_terminal_loss());
    }

    #[test]
    fn live_gpu_write_data_and_release_mem_roundtrip() {
        let Some(dev) = open_test_navi31() else {
            return;
        };

        let mut submitter = QueueSubmitter::new(&dev).expect("create QueueSubmitter");
        let mut target_bo = dev
            .alloc_bo(BoDomain::GttUncached, VaZone::Main, 4096, 256, true, false)
            .expect("alloc target BO");
        target_bo.as_mut_slice().unwrap().fill(0);
        let target_bo = Rc::new(target_bo);
        let target_va = target_bo.va().unwrap();

        let mut ib = Pm4Builder::new();
        ib.write_data_mem(target_va, &[0x1234_5678, 0x9ABC_DEF0]);
        ib.release_mem_fence64(target_va + 16, 0xCAFE_BABE_DEAD_BEEF, true);
        ib.pad_to_dwords(8);
        let ib_bo = make_ib_bo(&dev, &ib);

        let frame = submitter
            .submit(
                &SubmitRequest {
                    ib_va: ib_bo.va().unwrap(),
                    ib_dwords: ib.len() as u32,
                    foreign_read_bos: &[],
                    foreign_write_bos: &[],
                    wait_syncobjs: &[],
                    vm_timeline_point: dev.latest_vm_timeline_point(),
                },
                Box::new((ib_bo, Rc::clone(&target_bo))),
            )
            .expect("submit write_data + release_mem IB");

        let sync_file = frame
            .export_sync_file()
            .expect("export completion sync_file");
        wait_sync_file_cpu(sync_file.as_fd()).expect("wait_sync_file_cpu");
        assert!(frame.is_signaled());
        frame
            .wait_cpu(Duration::from_secs(1))
            .expect("frame wait_cpu");

        assert_eq!(read_u32_volatile(&target_bo, 0), 0x1234_5678);
        assert_eq!(read_u32_volatile(&target_bo, 4), 0x9ABC_DEF0);
        assert_eq!(read_u64_volatile(&target_bo, 16), 0xCAFE_BABE_DEAD_BEEF);
    }

    #[test]
    fn live_gpu_sync_file_chaining() {
        let Some(dev) = open_test_navi31() else {
            return;
        };

        let mut submitter = QueueSubmitter::new(&dev).expect("create QueueSubmitter");
        let mut target_bo = dev
            .alloc_bo(BoDomain::GttUncached, VaZone::Main, 4096, 256, true, false)
            .expect("alloc target BO");
        target_bo.as_mut_slice().unwrap().fill(0);
        let target_bo = Rc::new(target_bo);
        let target_va = target_bo.va().unwrap();

        let mut ib1 = Pm4Builder::new();
        ib1.write_data_mem(target_va, &[1u32]);
        ib1.pad_to_dwords(8);
        let ib1_bo = make_ib_bo(&dev, &ib1);

        let mut ib2 = Pm4Builder::new();
        ib2.write_data_mem(target_va, &[2u32]);
        ib2.pad_to_dwords(8);
        let ib2_bo = make_ib_bo(&dev, &ib2);

        let frame1 = submitter
            .submit(
                &SubmitRequest {
                    ib_va: ib1_bo.va().unwrap(),
                    ib_dwords: ib1.len() as u32,
                    foreign_read_bos: &[],
                    foreign_write_bos: &[],
                    wait_syncobjs: &[],
                    vm_timeline_point: dev.latest_vm_timeline_point(),
                },
                Box::new((ib1_bo, Rc::clone(&target_bo))),
            )
            .expect("submit job 1");

        let sync_file1 = frame1
            .export_sync_file()
            .expect("export sync_file from job 1");
        let wait_syncobj =
            Rc::new(SyncObj::from_sync_file(&dev, sync_file1.as_fd()).expect("import sync_file"));

        let frame2 = submitter
            .submit(
                &SubmitRequest {
                    ib_va: ib2_bo.va().unwrap(),
                    ib_dwords: ib2.len() as u32,
                    foreign_read_bos: &[],
                    foreign_write_bos: &[],
                    wait_syncobjs: &[wait_syncobj.handle()],
                    vm_timeline_point: dev.latest_vm_timeline_point(),
                },
                Box::new((ib2_bo, Rc::clone(&target_bo), Rc::clone(&wait_syncobj))),
            )
            .expect("submit job 2");

        frame2.wait_cpu(Duration::from_secs(5)).expect("wait job 2");
        assert!(frame1.is_signaled());
        assert!(frame2.is_signaled());
        assert_eq!(read_u32_volatile(&target_bo, 0), 2u32);
    }

    #[test]
    fn live_gpu_submit_with_foreign_prime_bo() {
        let Some(dev) = open_test_navi31() else {
            return;
        };

        let gbm_fd = open_matching_render_node(dev.raw_fd()).expect("open render node for GBM");
        let gbm = GbmDevice::new(&DrmFd::from_owned(gbm_fd)).expect("create GbmDevice");

        let gbm_bo_read = gbm.create_bo_with_size(
            64,
            64,
            drm::buffer::DrmFourcc::Argb8888,
            UseFlags::RENDERING | UseFlags::LINEAR,
            &[Modifier::LINEAR],
        );
        let gbm_bo_write = gbm.create_bo_with_size(
            64,
            64,
            drm::buffer::DrmFourcc::Argb8888,
            UseFlags::RENDERING | UseFlags::LINEAR,
            &[Modifier::LINEAR],
        );

        let dmabuf_read = gbm_bo_read.dmabuf().expect("export read DmaBuf");
        let dmabuf_write = gbm_bo_write.dmabuf().expect("export write DmaBuf");

        let foreign_read = Rc::new(
            dev.import_dmabuf_bo(dmabuf_read.planes[0].fd.as_fd(), 64 * 64 * 4)
                .expect("import read PRIME BO"),
        );
        let foreign_write = Rc::new(
            dev.import_dmabuf_bo(dmabuf_write.planes[0].fd.as_fd(), 64 * 64 * 4)
                .expect("import write PRIME BO"),
        );
        assert_ne!(foreign_read.handle(), foreign_write.handle());

        let mut submitter = QueueSubmitter::new(&dev).expect("create QueueSubmitter");
        let mut scratch_bo = dev
            .alloc_bo(BoDomain::GttUncached, VaZone::Main, 4096, 256, true, false)
            .expect("alloc scratch BO");
        scratch_bo.as_mut_slice().unwrap().fill(0);
        let scratch_bo = Rc::new(scratch_bo);
        let scratch_va = scratch_bo.va().unwrap();

        let mut ib_a = Pm4Builder::new();
        ib_a.nop(1);
        ib_a.write_data_mem(scratch_va, &[0xA5A5_5A5A]);
        ib_a.pad_to_dwords(8);
        let ib_a_bo = make_ib_bo(&dev, &ib_a);

        let frame_a = submitter
            .submit(
                &SubmitRequest {
                    ib_va: ib_a_bo.va().unwrap(),
                    ib_dwords: ib_a.len() as u32,
                    foreign_read_bos: &[foreign_read.handle()],
                    foreign_write_bos: &[foreign_write.handle()],
                    wait_syncobjs: &[],
                    vm_timeline_point: dev.latest_vm_timeline_point(),
                },
                Box::new((
                    ib_a_bo,
                    Rc::clone(&scratch_bo),
                    Rc::clone(&foreign_read),
                    Rc::clone(&foreign_write),
                )),
            )
            .expect("submit with disjoint foreign read/write BOs");
        frame_a
            .wait_cpu(Duration::from_secs(5))
            .expect("wait frame A");
        assert_eq!(read_u32_volatile(&scratch_bo, 0), 0xA5A5_5A5A);

        // Overlapping + duplicate foreign BO handles
        let mut ib_b = Pm4Builder::new();
        ib_b.nop(2);
        ib_b.write_data_mem(scratch_va, &[0x55AA_1234]);
        ib_b.pad_to_dwords(8);
        let ib_b_bo = make_ib_bo(&dev, &ib_b);

        let frame_b = submitter
            .submit(
                &SubmitRequest {
                    ib_va: ib_b_bo.va().unwrap(),
                    ib_dwords: ib_b.len() as u32,
                    foreign_read_bos: &[
                        foreign_read.handle(),
                        foreign_write.handle(),
                        foreign_read.handle(),
                    ],
                    foreign_write_bos: &[foreign_write.handle(), foreign_write.handle()],
                    wait_syncobjs: &[],
                    vm_timeline_point: dev.latest_vm_timeline_point(),
                },
                Box::new((ib_b_bo, Rc::clone(&scratch_bo), foreign_read, foreign_write)),
            )
            .expect("submit with overlapping/duplicate foreign BOs");
        frame_b
            .wait_cpu(Duration::from_secs(5))
            .expect("wait frame B");
        assert_eq!(read_u32_volatile(&scratch_bo, 0), 0x55AA_1234);
    }
}
