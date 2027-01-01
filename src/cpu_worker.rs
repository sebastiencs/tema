use std::{
    collections::{HashMap, VecDeque},
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::JoinHandle,
};

use crate::{
    io_uring::{model::IoUringAction, ring::RingId},
    region::RectI,
    runner::{Dispatcher, Model, ModelAction, ModelFailure, Redispatcher},
    state::State,
    wayland_objects::wl_shm_pool::ShmReadBacking,
};

/// Unique non-zero identifier for one submitted `CpuWorker` job.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub(crate) struct CpuJobId(u64);

impl CpuJobId {
    pub(crate) fn raw(self) -> u64 {
        self.0
    }
}

/// Raw writable destination buffer owned by the main thread for the duration of a job.
///
/// # Safety
/// The caller must guarantee that `ptr..ptr + len` remains valid, mapped, writable, and
/// exclusively written by this job until either the job's [`CpuJobCompletion`] is drained
/// on the main thread, [`CpuWorker::drain_tag`] returns, or [`CpuWorker`] is dropped.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawDstSlice {
    ptr: *mut u8,
    len: usize,
    stride: usize,
}

unsafe impl Send for RawDstSlice {}

impl RawDstSlice {
    /// # Safety
    /// See [`RawDstSlice`] type-level safety contract.
    pub(crate) unsafe fn new(ptr: *mut u8, len: usize, stride: usize) -> Self {
        Self { ptr, len, stride }
    }
}

#[derive(Debug)]
pub(crate) struct ShmCopyJob {
    /// Opaque tag (e.g. `DrmId` raw value) used by [`CpuWorker::drain_tag`] on hot-unplug.
    pub tag: u64,
    pub backing: ShmReadBacking,
    pub width: usize,
    pub height: usize,
    pub src_stride: usize,
    pub bpp: usize,
    pub dst: RawDstSlice,
    /// Buffer-space rectangles to copy. Clamped to `0..width x 0..height`; empty rects skipped.
    pub rects: Vec<RectI>,
}

/// Handle returned by [`CpuWorker::submit`] that can cancel the job before or during execution.
#[derive(Clone, Debug)]
pub(crate) struct CpuJobHandle {
    id: CpuJobId,
    cancelled: Arc<AtomicBool>,
}

impl CpuJobHandle {
    pub(crate) fn id(&self) -> CpuJobId {
        self.id
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ShmCopyError {
    /// Client's unsealed SHM file was truncated / shorter than the requested byte range.
    Truncated,
    /// Unexpected OS I/O error during `pread`.
    Io(i32),
    /// Invalid dimensions, stride, bpp, or destination buffer size.
    InvalidGeometry,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum CpuJobOutcome {
    Completed,
    Cancelled,
    Failed(ShmCopyError),
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct CpuJobCompletion {
    pub id: CpuJobId,
    pub tag: u64,
    pub outcome: CpuJobOutcome,
}

struct QueuedJob {
    id: CpuJobId,
    job: ShmCopyJob,
    cancelled: Arc<AtomicBool>,
}

#[derive(Default)]
struct QueueState {
    pending: VecDeque<QueuedJob>,
    in_flight_by_tag: HashMap<u64, usize>,
    shutting_down: bool,
}

#[cfg(test)]
type TestExecuteHook = Arc<dyn Fn(CpuJobId) + Send + Sync>;

struct Shared {
    queue: Mutex<QueueState>,
    work_ready: Condvar,
    tag_idle: Condvar,
    completions: Mutex<VecDeque<CpuJobCompletion>>,
    eventfd: OwnedFd,
    next_id: AtomicU64,
    #[cfg(test)]
    test_before_execute: Mutex<Option<TestExecuteHook>>,
}

pub(crate) struct CpuWorker {
    shared: Arc<Shared>,
    worker_count: usize,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl CpuWorker {
    /// Default worker count: `std::thread::available_parallelism().map(usize::from).unwrap_or(1).clamp(1, 4)`.
    pub(crate) fn new_default() -> std::io::Result<Self> {
        let count = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1)
            .clamp(1, 4);
        Self::new(count)
    }

    pub(crate) fn new(worker_count: usize) -> std::io::Result<Self> {
        let worker_count = worker_count.max(1);
        let raw_fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if raw_fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let eventfd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        let shared = Arc::new(Shared {
            queue: Mutex::new(QueueState::default()),
            work_ready: Condvar::new(),
            tag_idle: Condvar::new(),
            completions: Mutex::new(VecDeque::new()),
            eventfd,
            next_id: AtomicU64::new(1),
            #[cfg(test)]
            test_before_execute: Mutex::new(None),
        });

        Ok(Self { shared, worker_count, threads: Mutex::new(Vec::new()) })
    }

    fn ensure_workers_started(&self) -> std::io::Result<()> {
        let mut threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
        if !threads.is_empty() {
            return Ok(());
        }
        {
            let q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            if q.shutting_down {
                return Ok(());
            }
        }

        let mut spawned = Vec::with_capacity(self.worker_count);
        for i in 0..self.worker_count {
            let thread_shared = Arc::clone(&self.shared);
            match std::thread::Builder::new()
                .name(format!("cpu-worker-{i}"))
                .spawn(move || worker_main(thread_shared))
            {
                Ok(handle) => spawned.push(handle),
                Err(err) => {
                    {
                        let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                        q.shutting_down = true;
                        self.shared.work_ready.notify_all();
                    }
                    for handle in spawned {
                        let _ = handle.join();
                    }
                    return Err(err);
                }
            }
        }
        *threads = spawned;
        Ok(())
    }

    pub(crate) fn eventfd_raw(&self) -> RawFd {
        self.shared.eventfd.as_raw_fd()
    }

    pub(crate) fn submit(&self, job: ShmCopyJob) -> CpuJobHandle {
        let id = CpuJobId(self.shared.next_id.fetch_add(1, Ordering::Relaxed));
        let cancelled = Arc::new(AtomicBool::new(false));
        let tag = job.tag;

        if let Err(err) = self.ensure_workers_started() {
            log::error!("failed to spawn cpu-worker threads: {err}");
            {
                let mut completions = self
                    .shared
                    .completions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                completions.push_back(CpuJobCompletion {
                    id,
                    tag,
                    outcome: CpuJobOutcome::Failed(ShmCopyError::Io(
                        err.raw_os_error().unwrap_or(libc::EAGAIN),
                    )),
                });
            }
            signal_eventfd(self.shared.eventfd.as_raw_fd());
            return CpuJobHandle { id, cancelled };
        }

        let mut queue = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        if queue.shutting_down {
            drop(queue);
            {
                let mut completions = self
                    .shared
                    .completions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                completions.push_back(CpuJobCompletion {
                    id,
                    tag,
                    outcome: CpuJobOutcome::Cancelled,
                });
            }
            signal_eventfd(self.shared.eventfd.as_raw_fd());
            return CpuJobHandle { id, cancelled };
        }

        queue
            .pending
            .push_back(QueuedJob { id, job, cancelled: Arc::clone(&cancelled) });
        self.shared.work_ready.notify_one();

        CpuJobHandle { id, cancelled }
    }

    pub(crate) fn drain_completions(&self) -> Vec<CpuJobCompletion> {
        let mut completions = self
            .shared
            .completions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        completions.drain(..).collect()
    }

    pub(crate) fn drain_tag(&self, tag: u64) -> Vec<CpuJobCompletion> {
        let mut out = Vec::new();

        let mut queue = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        let mut remaining_pending = VecDeque::with_capacity(queue.pending.len());
        while let Some(queued) = queue.pending.pop_front() {
            if queued.job.tag == tag {
                out.push(CpuJobCompletion {
                    id: queued.id,
                    tag,
                    outcome: CpuJobOutcome::Cancelled,
                });
            } else {
                remaining_pending.push_back(queued);
            }
        }
        queue.pending = remaining_pending;

        while queue.in_flight_by_tag.get(&tag).copied().unwrap_or(0) > 0 {
            queue = self
                .shared
                .tag_idle
                .wait(queue)
                .unwrap_or_else(|e| e.into_inner());
        }
        drop(queue);

        let mut completions = self
            .shared
            .completions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut remaining_completions = VecDeque::with_capacity(completions.len());
        while let Some(completion) = completions.pop_front() {
            if completion.tag == tag {
                out.push(completion);
            } else {
                remaining_completions.push_back(completion);
            }
        }
        *completions = remaining_completions;

        out
    }

    /// Idempotently stop and join all worker threads without closing `eventfd`.
    /// Called by `CpuWorkerModel::Stop` (so `eventfd` stays valid until `IoUringAction::Drain`)
    /// and by `Drop`.
    pub(crate) fn shutdown(&mut self) {
        {
            let mut queue = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            queue.shutting_down = true;
            queue.pending.clear();
            self.shared.work_ready.notify_all();
        }

        for handle in self
            .threads
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
        {
            let _ = handle.join();
        }
    }

    #[cfg(test)]
    pub(crate) fn is_shut_down(&self) -> bool {
        let threads_empty = self
            .threads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty();
        let queue = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        queue.shutting_down && threads_empty
    }

    #[cfg(test)]
    pub(crate) fn spawned_thread_count(&self) -> usize {
        self.threads.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

impl Drop for CpuWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub(crate) struct CpuWorkerModel {
    read: Option<RingId>,
    stopped: bool,
}

#[derive(Debug)]
pub(crate) enum CpuWorkerAction {
    Start,
    Wake,
    ReadFailed,
    Stop,
}

impl ModelAction for CpuWorkerAction {}

impl CpuWorkerModel {
    pub(crate) fn new() -> Self {
        Self { read: None, stopped: false }
    }

    fn arm_read(&mut self, state: &State, dispatcher: &mut Dispatcher) {
        if self.stopped || self.read.is_some() {
            return;
        }
        let Some(worker) = &state.cpu_worker else {
            return;
        };
        let id = RingId::fresh();
        self.read = Some(id);
        dispatcher.dispatch(IoUringAction::Read {
            id: Some(id),
            fd: worker.eventfd_raw(),
            offset: 0,
            length: std::mem::size_of::<u64>(),
            dispatch_to: Redispatcher::to::<CpuWorkerModel>(|res| match res {
                Ok(_) => CpuWorkerAction::Wake,
                Err(err) => {
                    log::warn!("cpu_worker eventfd read failed: {err}");
                    CpuWorkerAction::ReadFailed
                }
            }),
        });
    }
}

impl Model for CpuWorkerModel {
    type State = State;
    type Action = CpuWorkerAction;

    const START: Option<Self::Action> = Some(CpuWorkerAction::Start);
    const STOP: Option<Self::Action> = Some(CpuWorkerAction::Stop);

    fn process(
        &mut self,
        state: &mut State,
        action: Self::Action,
        dispatcher: &mut Dispatcher,
    ) -> Result<(), ModelFailure> {
        match action {
            CpuWorkerAction::Start => self.arm_read(state, dispatcher),
            CpuWorkerAction::Wake => {
                self.read = None;
                if self.stopped {
                    return Ok(());
                }
                if let Some(worker) = &state.cpu_worker {
                    let completions = worker.drain_completions();
                    let _finished =
                        crate::async_shm::on_cpu_completions(state, dispatcher, completions);
                }
                self.arm_read(state, dispatcher);
            }
            CpuWorkerAction::ReadFailed => {
                self.read = None;
            }
            CpuWorkerAction::Stop => {
                self.stopped = true;
                if let Some(id) = self.read.take() {
                    dispatcher.dispatch(IoUringAction::Cancel { target: id });
                }
                if let Some(worker) = state.cpu_worker.as_mut() {
                    worker.shutdown();
                }
            }
        }
        Ok(())
    }
}

fn signal_eventfd(fd: RawFd) {
    let bytes = 1u64.to_ne_bytes();
    loop {
        let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        if written >= 0 {
            return;
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EAGAIN) => return,
            _ => {
                log::warn!("cpu_worker failed to signal eventfd: {err}");
                return;
            }
        }
    }
}

fn worker_main(shared: Arc<Shared>) {
    loop {
        let queued = {
            let mut queue = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            while !queue.shutting_down && queue.pending.is_empty() {
                queue = shared
                    .work_ready
                    .wait(queue)
                    .unwrap_or_else(|e| e.into_inner());
            }
            if queue.shutting_down {
                return;
            }
            let queued = queue
                .pending
                .pop_front()
                .expect("pending queue checked non-empty");
            *queue.in_flight_by_tag.entry(queued.job.tag).or_insert(0) += 1;
            queued
        };

        let id = queued.id;
        let tag = queued.job.tag;

        #[cfg(test)]
        {
            let hook = shared
                .test_before_execute
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(hook) = hook {
                hook(id);
            }
        }

        let outcome = execute_shm_copy(&queued.job, &queued.cancelled);

        {
            let mut completions = shared.completions.lock().unwrap_or_else(|e| e.into_inner());
            completions.push_back(CpuJobCompletion { id, tag, outcome });
        }
        signal_eventfd(shared.eventfd.as_raw_fd());

        {
            let mut queue = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(count) = queue.in_flight_by_tag.get_mut(&tag) {
                *count -= 1;
                if *count == 0 {
                    queue.in_flight_by_tag.remove(&tag);
                }
            }
            shared.tag_idle.notify_all();
        }
    }
}

fn execute_shm_copy(job: &ShmCopyJob, cancelled: &AtomicBool) -> CpuJobOutcome {
    if cancelled.load(Ordering::Acquire) {
        return CpuJobOutcome::Cancelled;
    }

    let Some((width_i32, height_i32)) = validate_geometry(job) else {
        return CpuJobOutcome::Failed(ShmCopyError::InvalidGeometry);
    };

    let bounds = RectI { x: 0, y: 0, width: width_i32, height: height_i32 };
    let clamped: Vec<RectI> = job
        .rects
        .iter()
        .filter_map(|rect| rect.intersection(bounds))
        .filter(|rect| !rect.is_empty())
        .collect();
    if clamped.is_empty() {
        return CpuJobOutcome::Completed;
    }

    let (src, unsealed_mapping) = match &job.backing {
        ShmReadBacking::Sealed { mapping, offset, length } => {
            (mapping.bytes_at(*offset, *length), None)
        }
        ShmReadBacking::Unsealed { mapping, offset, length } => {
            (mapping.bytes_at(*offset, *length), Some(mapping))
        }
    };
    if unsealed_mapping.is_some_and(|m| m.faulted()) {
        return CpuJobOutcome::Failed(ShmCopyError::Truncated);
    }

    let dst = unsafe { std::slice::from_raw_parts_mut(job.dst.ptr, job.dst.len) };
    for rect in &clamped {
        if cancelled.load(Ordering::Acquire) {
            return CpuJobOutcome::Cancelled;
        }
        let rx = rect.x as usize;
        let ry = rect.y as usize;
        let rw = rect.width as usize;
        let rh = rect.height as usize;
        let copy_bytes = rw * job.bpp;
        let x_byte = rx * job.bpp;
        for row in ry..(ry + rh) {
            let src_off = row * job.src_stride + x_byte;
            let dst_off = row * job.dst.stride + x_byte;
            dst[dst_off..dst_off + copy_bytes].copy_from_slice(&src[src_off..src_off + copy_bytes]);
        }
        if unsealed_mapping.is_some_and(|m| m.faulted()) {
            return CpuJobOutcome::Failed(ShmCopyError::Truncated);
        }
    }
    CpuJobOutcome::Completed
}

fn validate_geometry(job: &ShmCopyJob) -> Option<(i32, i32)> {
    if job.dst.ptr.is_null() || job.bpp == 0 || job.width == 0 || job.height == 0 {
        return None;
    }
    let width_i32 = i32::try_from(job.width).ok()?;
    let height_i32 = i32::try_from(job.height).ok()?;
    let row_bytes = job.width.checked_mul(job.bpp)?;
    if job.src_stride < row_bytes || job.dst.stride < row_bytes {
        return None;
    }
    let src_needed = job.src_stride.checked_mul(job.height)?;
    if src_needed > job.backing.len() {
        return None;
    }
    let dst_needed = job.dst.stride.checked_mul(job.height)?;
    if dst_needed > job.dst.len || isize::try_from(job.dst.len).is_err() {
        return None;
    }
    Some((width_i32, height_i32))
}

#[cfg(test)]
mod tests {
    use std::{ffi::CString, rc::Rc, sync::Barrier, time::Duration};

    use {
        super::*,
        crate::{test_support::state_for_tests, wayland_objects::wl_shm_pool::SharedMemory},
    };

    fn create_memfd(bytes: &[u8], seal_shrink: bool) -> (OwnedFd, Rc<SharedMemory>) {
        let name = CString::new("cpu-worker-test").unwrap();
        let flags = if seal_shrink {
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING
        } else {
            libc::MFD_CLOEXEC
        };
        let raw_fd = unsafe { libc::memfd_create(name.as_ptr(), flags) };
        assert!(raw_fd >= 0);
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        assert_eq!(unsafe { libc::ftruncate(fd.as_raw_fd(), bytes.len() as libc::off_t) }, 0);

        let mut written = 0;
        while written < bytes.len() {
            let n = unsafe {
                libc::pwrite(
                    fd.as_raw_fd(),
                    bytes[written..].as_ptr().cast(),
                    bytes.len() - written,
                    written as libc::off_t,
                )
            };
            assert!(n > 0);
            written += n as usize;
        }

        if seal_shrink {
            assert_eq!(
                unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) },
                0
            );
        }

        let shm = SharedMemory::try_mmap(fd.as_raw_fd(), bytes.len()).unwrap();
        (fd, shm)
    }

    fn wait_for_eventfd(fd: RawFd) -> u64 {
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        loop {
            let rc = unsafe { libc::poll(&mut pfd, 1, 5000) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                panic!("poll failed: {err}");
            }
            assert_eq!(rc, 1, "timed out waiting for eventfd");
            assert_ne!(pfd.revents & libc::POLLIN, 0);
            break;
        }

        let mut buf = [0u8; 8];
        loop {
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                panic!("read(eventfd) failed: {err}");
            }
            assert_eq!(n as usize, 8);
            return u64::from_ne_bytes(buf);
        }
    }

    fn wait_for_completions(worker: &CpuWorker, expected: usize) -> Vec<CpuJobCompletion> {
        let mut collected = Vec::with_capacity(expected);
        while collected.len() < expected {
            wait_for_eventfd(worker.eventfd_raw());
            collected.extend(worker.drain_completions());
        }
        collected
    }

    fn make_pattern_pool(
        pool_offset: usize,
        width: usize,
        height: usize,
        src_stride: usize,
        bpp: usize,
    ) -> Vec<u8> {
        let mut data = vec![0x55u8; pool_offset + src_stride * height + 32];
        for y in 0..height {
            for x in 0..width {
                let base = pool_offset + y * src_stride + x * bpp;
                for b in 0..bpp {
                    data[base + b] = ((y * 37 + x * 13 + b * 7) & 0xff) as u8;
                }
            }
        }
        data
    }

    #[test]
    fn sealed_full_and_partial_rect_copy_with_different_dst_stride() {
        let width = 8;
        let height = 6;
        let bpp = 4;
        let src_stride = 40;
        let dst_stride = 48;
        let pool_offset = 64;

        let src_bytes = make_pattern_pool(pool_offset, width, height, src_stride, bpp);
        let (_fd, shm) = create_memfd(&src_bytes, true);
        let backing = shm.read_backing(pool_offset, src_stride * height);
        assert!(matches!(backing, ShmReadBacking::Sealed { .. }));

        let worker = CpuWorker::new(2).unwrap();

        // Full copy with out-of-bounds rect clamping.
        let mut dst_full = vec![0xAAu8; dst_stride * height];
        let full_handle = worker.submit(ShmCopyJob {
            tag: 1,
            backing: backing.clone(),
            width,
            height,
            src_stride,
            bpp,
            dst: unsafe { RawDstSlice::new(dst_full.as_mut_ptr(), dst_full.len(), dst_stride) },
            rects: vec![RectI { x: -3, y: -2, width: 20, height: 20 }],
        });

        let completions = wait_for_completions(&worker, 1);
        assert_eq!(
            completions,
            vec![CpuJobCompletion {
                id: full_handle.id(),
                tag: 1,
                outcome: CpuJobOutcome::Completed,
            }]
        );

        for y in 0..height {
            let src_row = pool_offset + y * src_stride;
            let dst_row = y * dst_stride;
            assert_eq!(
                &dst_full[dst_row..dst_row + width * bpp],
                &src_bytes[src_row..src_row + width * bpp]
            );
            assert!(dst_full[dst_row + width * bpp..dst_row + dst_stride]
                .iter()
                .all(|&b| b == 0xAA));
        }

        // Partial rects copy + skipped empty/out-of-bounds rect.
        let mut dst_partial = vec![0xAAu8; dst_stride * height];
        let rects = vec![
            RectI { x: 1, y: 1, width: 2, height: 2 },
            RectI { x: 5, y: 3, width: 10, height: 2 },
            RectI { x: 100, y: 100, width: 4, height: 4 },
        ];
        let partial_handle = worker.submit(ShmCopyJob {
            tag: 2,
            backing,
            width,
            height,
            src_stride,
            bpp,
            dst: unsafe {
                RawDstSlice::new(dst_partial.as_mut_ptr(), dst_partial.len(), dst_stride)
            },
            rects,
        });

        let completions = wait_for_completions(&worker, 1);
        assert_eq!(
            completions,
            vec![CpuJobCompletion {
                id: partial_handle.id(),
                tag: 2,
                outcome: CpuJobOutcome::Completed,
            }]
        );

        for y in 0..height {
            for x in 0..width {
                let in_rect1 = (1..3).contains(&x) && (1..3).contains(&y);
                let in_rect2 = (5..8).contains(&x) && (3..5).contains(&y);
                let dst_off = y * dst_stride + x * bpp;
                if in_rect1 || in_rect2 {
                    let src_off = pool_offset + y * src_stride + x * bpp;
                    assert_eq!(
                        &dst_partial[dst_off..dst_off + bpp],
                        &src_bytes[src_off..src_off + bpp]
                    );
                } else {
                    assert_eq!(&dst_partial[dst_off..dst_off + bpp], &[0xAA; 4]);
                }
            }
        }
    }

    #[test]
    fn unsealed_mmap_full_and_partial_rect_copy() {
        let width = 8;
        let height = 6;
        let bpp = 4;
        let src_stride = 40;
        let dst_stride = 36;
        let pool_offset = 128;

        let src_bytes = make_pattern_pool(pool_offset, width, height, src_stride, bpp);
        let (_fd, shm) = create_memfd(&src_bytes, false);
        let backing = shm.read_backing(pool_offset, src_stride * height);
        assert!(matches!(backing, ShmReadBacking::Unsealed { .. }));
        drop(shm);

        let worker = CpuWorker::new(2).unwrap();

        let mut dst_full = vec![0xBBu8; dst_stride * height];
        let full_handle = worker.submit(ShmCopyJob {
            tag: 10,
            backing: backing.clone(),
            width,
            height,
            src_stride,
            bpp,
            dst: unsafe { RawDstSlice::new(dst_full.as_mut_ptr(), dst_full.len(), dst_stride) },
            rects: vec![RectI { x: 0, y: 0, width: width as i32, height: height as i32 }],
        });
        assert_eq!(
            wait_for_completions(&worker, 1),
            vec![CpuJobCompletion {
                id: full_handle.id(),
                tag: 10,
                outcome: CpuJobOutcome::Completed,
            }]
        );
        for y in 0..height {
            let src_row = pool_offset + y * src_stride;
            let dst_row = y * dst_stride;
            assert_eq!(
                &dst_full[dst_row..dst_row + width * bpp],
                &src_bytes[src_row..src_row + width * bpp]
            );
            assert!(dst_full[dst_row + width * bpp..dst_row + dst_stride]
                .iter()
                .all(|&b| b == 0xBB));
        }

        let mut dst_partial = vec![0xBBu8; dst_stride * height];
        let partial_handle = worker.submit(ShmCopyJob {
            tag: 11,
            backing,
            width,
            height,
            src_stride,
            bpp,
            dst: unsafe {
                RawDstSlice::new(dst_partial.as_mut_ptr(), dst_partial.len(), dst_stride)
            },
            rects: vec![
                RectI { x: 2, y: 1, width: 3, height: 2 },
                RectI { x: 0, y: 4, width: 2, height: 2 },
            ],
        });
        assert_eq!(
            wait_for_completions(&worker, 1),
            vec![CpuJobCompletion {
                id: partial_handle.id(),
                tag: 11,
                outcome: CpuJobOutcome::Completed,
            }]
        );
        for y in 0..height {
            for x in 0..width {
                let in_rect1 = (2..5).contains(&x) && (1..3).contains(&y);
                let in_rect2 = (0..2).contains(&x) && (4..6).contains(&y);
                let dst_off = y * dst_stride + x * bpp;
                if in_rect1 || in_rect2 {
                    let src_off = pool_offset + y * src_stride + x * bpp;
                    assert_eq!(
                        &dst_partial[dst_off..dst_off + bpp],
                        &src_bytes[src_off..src_off + bpp]
                    );
                } else {
                    assert_eq!(&dst_partial[dst_off..dst_off + bpp], &[0xBB; 4]);
                }
            }
        }
    }

    #[test]
    fn truncated_unsealed_mmap_returns_truncated_error_without_sigbus() {
        let width = 16;
        let height = 8;
        let bpp = 4;
        let stride = width * bpp;
        let src_bytes = make_pattern_pool(0, width, height, stride, bpp);
        let (fd, shm) = create_memfd(&src_bytes, false);
        let backing = shm.read_backing(0, stride * height);
        drop(shm);

        // Shrink underlying file before the worker reads it.
        assert_eq!(unsafe { libc::ftruncate(fd.as_raw_fd(), 0) }, 0);

        let worker = CpuWorker::new(1).unwrap();
        let mut dst = vec![0u8; stride * height];
        let handle = worker.submit(ShmCopyJob {
            tag: 99,
            backing,
            width,
            height,
            src_stride: stride,
            bpp,
            dst: unsafe { RawDstSlice::new(dst.as_mut_ptr(), dst.len(), stride) },
            rects: vec![RectI { x: 0, y: 0, width: width as i32, height: height as i32 }],
        });

        let completions = wait_for_completions(&worker, 1);
        assert_eq!(
            completions,
            vec![CpuJobCompletion {
                id: handle.id(),
                tag: 99,
                outcome: CpuJobOutcome::Failed(ShmCopyError::Truncated),
            }]
        );
    }

    #[test]
    fn unsealed_mapping_stays_mapped_and_registered_until_worker_drops_it() {
        let width = 8;
        let height = 4;
        let bpp = 4;
        let stride = width * bpp;
        let pool_offset = 64;
        let src_bytes = make_pattern_pool(pool_offset, width, height, stride, bpp);
        let (_fd, shm) = create_memfd(&src_bytes, false);
        let backing = shm.read_backing(pool_offset, stride * height);
        let weak = match &backing {
            ShmReadBacking::Unsealed { mapping, .. } => Arc::downgrade(mapping),
            ShmReadBacking::Sealed { .. } => unreachable!("expected Unsealed backing"),
        };
        drop(shm);
        assert_eq!(weak.strong_count(), 1);

        let worker = CpuWorker::new(1).unwrap();
        let gate_entered = Arc::new(Barrier::new(2));
        let gate_release = Arc::new(Barrier::new(2));
        let entered_clone = Arc::clone(&gate_entered);
        let release_clone = Arc::clone(&gate_release);
        *worker.shared.test_before_execute.lock().unwrap() = Some(Arc::new(move |_job_id| {
            entered_clone.wait();
            release_clone.wait();
        }));

        let mut dst = vec![0u8; stride * height];
        let handle = worker.submit(ShmCopyJob {
            tag: 42,
            backing,
            width,
            height,
            src_stride: stride,
            bpp,
            dst: unsafe { RawDstSlice::new(dst.as_mut_ptr(), dst.len(), stride) },
            rects: vec![RectI { x: 0, y: 0, width: width as i32, height: height as i32 }],
        });

        gate_entered.wait();
        assert_eq!(weak.strong_count(), 1);
        gate_release.wait();

        assert_eq!(
            wait_for_completions(&worker, 1),
            vec![CpuJobCompletion { id: handle.id(), tag: 42, outcome: CpuJobOutcome::Completed }]
        );
        assert_eq!(dst, src_bytes[pool_offset..pool_offset + stride * height]);

        drop(worker);
        assert_eq!(weak.strong_count(), 0);
    }

    #[test]
    fn concurrent_workers_faulting_on_same_truncated_unsealed_pool_all_report_truncated() {
        let width = 16;
        let height = 128;
        let bpp = 4;
        let stride = width * bpp;
        let pool_bytes = stride * height;
        assert_eq!(pool_bytes, 8192);
        let src_bytes = vec![0x55u8; pool_bytes];
        let (fd, shm) = create_memfd(&src_bytes, false);
        let backing = shm.read_backing(0, pool_bytes);
        assert_eq!(unsafe { libc::ftruncate(fd.as_raw_fd(), 0) }, 0);

        let worker = CpuWorker::new(4).unwrap();
        let sync_start = Arc::new(Barrier::new(4));
        *worker.shared.test_before_execute.lock().unwrap() = Some(Arc::new(move |_job_id| {
            sync_start.wait();
        }));

        let mut dsts = vec![vec![0u8; pool_bytes]; 4];
        let mut handles = Vec::with_capacity(4);
        for (i, dst) in dsts.iter_mut().enumerate() {
            handles.push(worker.submit(ShmCopyJob {
                tag: 100 + i as u64,
                backing: backing.clone(),
                width,
                height,
                src_stride: stride,
                bpp,
                dst: unsafe { RawDstSlice::new(dst.as_mut_ptr(), dst.len(), stride) },
                rects: vec![RectI { x: 0, y: 0, width: width as i32, height: height as i32 }],
            }));
        }

        let completions = wait_for_completions(&worker, 4);
        assert_eq!(completions.len(), 4);
        for handle in &handles {
            let completion = completions
                .iter()
                .find(|c| c.id == handle.id())
                .expect("missing completion for submitted job");
            assert_eq!(completion.outcome, CpuJobOutcome::Failed(ShmCopyError::Truncated));
        }
        assert!(shm.faulted());
    }

    #[test]
    fn already_faulted_unsealed_mapping_short_circuits_with_truncated() {
        let width = 8;
        let height = 4;
        let bpp = 4;
        let stride = width * bpp;
        let src_bytes = vec![0x55u8; 4096];
        let (fd, shm) = create_memfd(&src_bytes, false);
        assert_eq!(unsafe { libc::ftruncate(fd.as_raw_fd(), 0) }, 0);

        assert_eq!(shm.bytes_at(0, 4), &[0u8; 4]);
        assert!(shm.faulted());

        let backing = shm.read_backing(0, stride * height);
        let worker = CpuWorker::new(1).unwrap();
        let mut dst = vec![0xCCu8; stride * height];
        let handle = worker.submit(ShmCopyJob {
            tag: 77,
            backing,
            width,
            height,
            src_stride: stride,
            bpp,
            dst: unsafe { RawDstSlice::new(dst.as_mut_ptr(), dst.len(), stride) },
            rects: vec![RectI { x: 0, y: 0, width: width as i32, height: height as i32 }],
        });

        assert_eq!(
            wait_for_completions(&worker, 1),
            vec![CpuJobCompletion {
                id: handle.id(),
                tag: 77,
                outcome: CpuJobOutcome::Failed(ShmCopyError::Truncated),
            }]
        );
        assert!(dst.iter().all(|&b| b == 0xCC));
    }

    #[test]
    fn cancelled_job_skips_copy_and_reports_cancelled() {
        let width = 4;
        let height = 4;
        let bpp = 4;
        let stride = width * bpp;
        let src_bytes = make_pattern_pool(0, width, height, stride, bpp);
        let (_fd, shm) = create_memfd(&src_bytes, true);
        let backing = shm.read_backing(0, stride * height);

        let worker = CpuWorker::new(1).unwrap();
        let gate_entered = Arc::new(Barrier::new(2));
        let gate_release = Arc::new(Barrier::new(2));
        let entered_clone = Arc::clone(&gate_entered);
        let release_clone = Arc::clone(&gate_release);
        *worker.shared.test_before_execute.lock().unwrap() = Some(Arc::new(move |job_id| {
            if job_id.raw() == 1 {
                entered_clone.wait();
                release_clone.wait();
            }
        }));

        let mut dst1 = vec![0u8; stride * height];
        let h1 = worker.submit(ShmCopyJob {
            tag: 1,
            backing: backing.clone(),
            width,
            height,
            src_stride: stride,
            bpp,
            dst: unsafe { RawDstSlice::new(dst1.as_mut_ptr(), dst1.len(), stride) },
            rects: vec![RectI { x: 0, y: 0, width: 4, height: 4 }],
        });

        // Wait until worker is busy inside job 1 so job 2 stays pending.
        gate_entered.wait();

        let mut dst2 = vec![0xCCu8; stride * height];
        let h2 = worker.submit(ShmCopyJob {
            tag: 1,
            backing,
            width,
            height,
            src_stride: stride,
            bpp,
            dst: unsafe { RawDstSlice::new(dst2.as_mut_ptr(), dst2.len(), stride) },
            rects: vec![RectI { x: 0, y: 0, width: 4, height: 4 }],
        });
        h2.cancel();

        // Let job 1 finish so job 2 is picked up and observes cancellation.
        gate_release.wait();

        let completions = wait_for_completions(&worker, 2);
        assert_eq!(
            completions,
            vec![
                CpuJobCompletion { id: h1.id(), tag: 1, outcome: CpuJobOutcome::Completed },
                CpuJobCompletion { id: h2.id(), tag: 1, outcome: CpuJobOutcome::Cancelled },
            ]
        );
        assert!(dst2.iter().all(|&b| b == 0xCC));
    }

    #[test]
    fn drain_tag_waits_for_in_flight_job_and_preserves_other_tags() {
        let width = 4;
        let height = 4;
        let bpp = 4;
        let stride = width * bpp;
        let src_bytes = make_pattern_pool(0, width, height, stride, bpp);
        let (_fd, shm) = create_memfd(&src_bytes, true);
        let backing = shm.read_backing(0, stride * height);

        let worker = Arc::new(CpuWorker::new(1).unwrap());
        let in_flight_entered = Arc::new(Barrier::new(2));
        let in_flight_release = Arc::new(Barrier::new(2));
        let entered_clone = Arc::clone(&in_flight_entered);
        let release_clone = Arc::clone(&in_flight_release);
        *worker.shared.test_before_execute.lock().unwrap() = Some(Arc::new(move |job_id| {
            if job_id.raw() == 1 {
                entered_clone.wait();
                release_clone.wait();
            }
        }));

        // Job 1 (tag 7): enters worker and blocks on barrier.
        let mut dst1 = vec![0u8; stride * height];
        let h1 = worker.submit(ShmCopyJob {
            tag: 7,
            backing: backing.clone(),
            width,
            height,
            src_stride: stride,
            bpp,
            dst: unsafe { RawDstSlice::new(dst1.as_mut_ptr(), dst1.len(), stride) },
            rects: vec![RectI { x: 0, y: 0, width: 4, height: 4 }],
        });
        in_flight_entered.wait();

        // Job 2 (tag 8): queued for a different tag.
        let mut dst2 = vec![0u8; stride * height];
        let h2 = worker.submit(ShmCopyJob {
            tag: 8,
            backing: backing.clone(),
            width,
            height,
            src_stride: stride,
            bpp,
            dst: unsafe { RawDstSlice::new(dst2.as_mut_ptr(), dst2.len(), stride) },
            rects: vec![RectI { x: 0, y: 0, width: 4, height: 4 }],
        });

        // Job 3 (tag 7): queued for the drained tag; should be cancelled immediately by drain_tag.
        let mut dst3 = vec![0xDDu8; stride * height];
        let h3 = worker.submit(ShmCopyJob {
            tag: 7,
            backing,
            width,
            height,
            src_stride: stride,
            bpp,
            dst: unsafe { RawDstSlice::new(dst3.as_mut_ptr(), dst3.len(), stride) },
            rects: vec![RectI { x: 0, y: 0, width: 4, height: 4 }],
        });

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker_for_drain = Arc::clone(&worker);
        let drain_thread = std::thread::spawn(move || {
            let drained = worker_for_drain.drain_tag(7);
            done_tx.send(drained).unwrap();
        });

        // drain_tag(7) must wait until in-flight job 1 completes.
        assert!(done_rx.recv_timeout(Duration::from_millis(50)).is_err());

        in_flight_release.wait();
        let drained = done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        drain_thread.join().unwrap();

        assert_eq!(
            drained,
            vec![
                CpuJobCompletion { id: h3.id(), tag: 7, outcome: CpuJobOutcome::Cancelled },
                CpuJobCompletion { id: h1.id(), tag: 7, outcome: CpuJobOutcome::Completed },
            ]
        );
        assert!(dst3.iter().all(|&b| b == 0xDD));

        // Job 2 (tag 8) must remain intact and complete normally.
        let remaining = wait_for_completions(&worker, 1);
        assert_eq!(
            remaining,
            vec![CpuJobCompletion { id: h2.id(), tag: 8, outcome: CpuJobOutcome::Completed }]
        );
        assert_eq!(dst2, src_bytes[..stride * height]);
    }

    #[test]
    fn completion_signals_eventfd() {
        let width = 4;
        let height = 4;
        let bpp = 4;
        let stride = width * bpp;
        let src_bytes = make_pattern_pool(0, width, height, stride, bpp);
        let (_fd, shm) = create_memfd(&src_bytes, true);
        let backing = shm.read_backing(0, stride * height);

        let worker = CpuWorker::new(1).unwrap();
        let mut dst = vec![0u8; stride * height];
        let handle = worker.submit(ShmCopyJob {
            tag: 5,
            backing,
            width,
            height,
            src_stride: stride,
            bpp,
            dst: unsafe { RawDstSlice::new(dst.as_mut_ptr(), dst.len(), stride) },
            rects: vec![RectI { x: 0, y: 0, width: 4, height: 4 }],
        });

        let counter = wait_for_eventfd(worker.eventfd_raw());
        assert!(counter >= 1);
        let completions = worker.drain_completions();
        assert_eq!(
            completions,
            vec![CpuJobCompletion { id: handle.id(), tag: 5, outcome: CpuJobOutcome::Completed }]
        );
    }

    #[test]
    fn drop_joins_workers_cleanly_with_pending_work() {
        let width = 4;
        let height = 4;
        let bpp = 4;
        let stride = width * bpp;
        let src_bytes = make_pattern_pool(0, width, height, stride, bpp);
        let (_fd, shm) = create_memfd(&src_bytes, true);
        let backing = shm.read_backing(0, stride * height);
        let weak_mapping = match &backing {
            ShmReadBacking::Sealed { mapping, .. } => Arc::downgrade(mapping),
            ShmReadBacking::Unsealed { .. } => unreachable!(),
        };

        let worker = CpuWorker::new(2).unwrap();
        let mut dsts = vec![vec![0u8; stride * height]; 8];
        for (i, dst) in dsts.iter_mut().enumerate() {
            worker.submit(ShmCopyJob {
                tag: i as u64,
                backing: backing.clone(),
                width,
                height,
                src_stride: stride,
                bpp,
                dst: unsafe { RawDstSlice::new(dst.as_mut_ptr(), dst.len(), stride) },
                rects: vec![RectI { x: 0, y: 0, width: 4, height: 4 }],
            });
        }
        drop(backing);
        drop(shm);

        // Dropping CpuWorker discards pending jobs, joins all threads, and releases all backings.
        drop(worker);
        assert_eq!(weak_mapping.strong_count(), 0);
    }

    #[test]
    fn invalid_geometry_returns_error() {
        let width = 4;
        let height = 4;
        let bpp = 4;
        let stride = width * bpp;
        let src_bytes = make_pattern_pool(0, width, height, stride, bpp);
        let (_fd, shm) = create_memfd(&src_bytes, true);
        let backing = shm.read_backing(0, stride * height);
        let worker = CpuWorker::new(1).unwrap();

        let mut dst = vec![0u8; stride * height];
        let valid_dst = unsafe { RawDstSlice::new(dst.as_mut_ptr(), dst.len(), stride) };

        let invalid_jobs = [
            // null dst ptr
            ShmCopyJob {
                tag: 1,
                backing: backing.clone(),
                width,
                height,
                src_stride: stride,
                bpp,
                dst: unsafe { RawDstSlice::new(std::ptr::null_mut(), dst.len(), stride) },
                rects: vec![],
            },
            // zero width
            ShmCopyJob {
                tag: 1,
                backing: backing.clone(),
                width: 0,
                height,
                src_stride: stride,
                bpp,
                dst: valid_dst,
                rects: vec![],
            },
            // zero height
            ShmCopyJob {
                tag: 1,
                backing: backing.clone(),
                width,
                height: 0,
                src_stride: stride,
                bpp,
                dst: valid_dst,
                rects: vec![],
            },
            // zero bpp
            ShmCopyJob {
                tag: 1,
                backing: backing.clone(),
                width,
                height,
                src_stride: stride,
                bpp: 0,
                dst: valid_dst,
                rects: vec![],
            },
            // src_stride too small
            ShmCopyJob {
                tag: 1,
                backing: backing.clone(),
                width,
                height,
                src_stride: stride - 1,
                bpp,
                dst: valid_dst,
                rects: vec![],
            },
            // dst stride too small
            ShmCopyJob {
                tag: 1,
                backing: backing.clone(),
                width,
                height,
                src_stride: stride,
                bpp,
                dst: unsafe { RawDstSlice::new(dst.as_mut_ptr(), dst.len(), stride - 1) },
                rects: vec![],
            },
            // backing too short for src_stride * height
            ShmCopyJob {
                tag: 1,
                backing: backing.clone(),
                width,
                height,
                src_stride: stride + 4,
                bpp,
                dst: valid_dst,
                rects: vec![],
            },
            // dst len too small
            ShmCopyJob {
                tag: 1,
                backing,
                width,
                height,
                src_stride: stride,
                bpp,
                dst: unsafe { RawDstSlice::new(dst.as_mut_ptr(), dst.len() - 1, stride) },
                rects: vec![],
            },
        ];

        for job in invalid_jobs {
            let h = worker.submit(job);
            let completions = wait_for_completions(&worker, 1);
            assert_eq!(
                completions,
                vec![CpuJobCompletion {
                    id: h.id(),
                    tag: 1,
                    outcome: CpuJobOutcome::Failed(ShmCopyError::InvalidGeometry),
                }]
            );
        }
    }

    fn poll_eventfd_readable(fd: RawFd) {
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        loop {
            let rc = unsafe { libc::poll(&mut pfd, 1, 5000) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                panic!("poll failed: {err}");
            }
            assert_eq!(rc, 1, "timed out waiting for eventfd");
            assert_ne!(pfd.revents & libc::POLLIN, 0);
            return;
        }
    }

    fn queued_reads(dispatcher: &Dispatcher) -> Vec<(Option<RingId>, RawFd, usize, usize)> {
        let mut reads = Vec::new();
        dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
            if let IoUringAction::Read { id, fd, offset, length, .. } = action {
                reads.push((*id, *fd, *offset, *length));
            }
        });
        reads
    }

    #[test]
    fn model_arms_io_uring_read_on_start_and_rearms_on_wake() {
        let mut state = state_for_tests();
        state.cpu_worker = Some(CpuWorker::new(1).unwrap());
        let eventfd = state.cpu_worker.as_ref().unwrap().eventfd_raw();

        let mut model = CpuWorkerModel::new();
        let mut dispatcher = Dispatcher::default();
        model
            .process(&mut state, CpuWorkerAction::Start, &mut dispatcher)
            .unwrap();

        let reads = queued_reads(&dispatcher);
        assert_eq!(reads.len(), 1);
        let (first_id, fd, offset, length) = reads[0];
        assert!(first_id.is_some());
        assert_eq!(fd, eventfd);
        assert_eq!(offset, 0);
        assert_eq!(length, std::mem::size_of::<u64>());

        let width = 4;
        let height = 4;
        let bpp = 4;
        let stride = width * bpp;
        let src_bytes = make_pattern_pool(0, width, height, stride, bpp);
        let (_fd, shm) = create_memfd(&src_bytes, true);
        let backing = shm.read_backing(0, stride * height);
        let mut dst = vec![0u8; stride * height];
        state.cpu_worker.as_ref().unwrap().submit(ShmCopyJob {
            tag: 1,
            backing,
            width,
            height,
            src_stride: stride,
            bpp,
            dst: unsafe { RawDstSlice::new(dst.as_mut_ptr(), dst.len(), stride) },
            rects: vec![RectI { x: 0, y: 0, width: 4, height: 4 }],
        });

        poll_eventfd_readable(eventfd);

        let mut wake_dispatcher = Dispatcher::default();
        model
            .process(&mut state, CpuWorkerAction::Wake, &mut wake_dispatcher)
            .unwrap();

        assert!(state
            .cpu_worker
            .as_ref()
            .unwrap()
            .drain_completions()
            .is_empty());

        let rearmed_reads = queued_reads(&wake_dispatcher);
        assert_eq!(rearmed_reads.len(), 1);
        assert_ne!(rearmed_reads[0].0, first_id);
        assert_eq!(rearmed_reads[0].1, eventfd);
    }

    #[test]
    fn model_stop_cancels_read_and_shuts_down_worker() {
        let mut state = state_for_tests();
        state.cpu_worker = Some(CpuWorker::new(1).unwrap());

        let mut model = CpuWorkerModel::new();
        let mut start_dispatcher = Dispatcher::default();
        model
            .process(&mut state, CpuWorkerAction::Start, &mut start_dispatcher)
            .unwrap();

        let armed_id = queued_reads(&start_dispatcher)[0].0.unwrap();

        let mut stop_dispatcher = Dispatcher::default();
        model
            .process(&mut state, CpuWorkerAction::Stop, &mut stop_dispatcher)
            .unwrap();

        let mut cancels = Vec::new();
        stop_dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
            if let IoUringAction::Cancel { target } = action {
                cancels.push(*target);
            }
        });
        assert_eq!(cancels, vec![armed_id]);
        assert!(queued_reads(&stop_dispatcher).is_empty());

        let worker = state
            .cpu_worker
            .as_ref()
            .expect("cpu_worker must stay alive until State drops so eventfd stays valid for IoUringAction::Drain");
        assert!(worker.is_shut_down());
    }

    #[test]
    fn model_ignores_late_wake_after_stop() {
        let mut state = state_for_tests();
        state.cpu_worker = Some(CpuWorker::new(1).unwrap());

        let mut model = CpuWorkerModel::new();
        let mut dispatcher = Dispatcher::default();
        model
            .process(&mut state, CpuWorkerAction::Start, &mut dispatcher)
            .unwrap();
        model
            .process(&mut state, CpuWorkerAction::Stop, &mut dispatcher)
            .unwrap();

        let mut wake_dispatcher = Dispatcher::default();
        model
            .process(&mut state, CpuWorkerAction::Wake, &mut wake_dispatcher)
            .unwrap();
        assert!(queued_reads(&wake_dispatcher).is_empty());
        assert!(model.read.is_none());
    }

    #[test]
    fn model_read_failed_does_not_rearm() {
        let mut state = state_for_tests();
        state.cpu_worker = Some(CpuWorker::new(1).unwrap());

        let mut model = CpuWorkerModel::new();
        let mut start_dispatcher = Dispatcher::default();
        model
            .process(&mut state, CpuWorkerAction::Start, &mut start_dispatcher)
            .unwrap();
        assert_eq!(queued_reads(&start_dispatcher).len(), 1);

        let mut failed_dispatcher = Dispatcher::default();
        model
            .process(&mut state, CpuWorkerAction::ReadFailed, &mut failed_dispatcher)
            .unwrap();
        assert!(queued_reads(&failed_dispatcher).is_empty());
        assert!(model.read.is_none());
    }

    #[test]
    fn cpu_worker_spawns_threads_lazily_on_first_submit_and_shuts_down_cleanly_when_unused() {
        let width = 4;
        let height = 4;
        let bpp = 4;
        let stride = width * bpp;
        let src_bytes = make_pattern_pool(0, width, height, stride, bpp);
        let (_fd, shm) = create_memfd(&src_bytes, true);
        let backing = shm.read_backing(0, stride * height);

        let mut unused = CpuWorker::new(2).unwrap();
        assert_eq!(unused.spawned_thread_count(), 0);
        assert!(!unused.is_shut_down());
        unused.shutdown();
        assert_eq!(unused.spawned_thread_count(), 0);
        assert!(unused.is_shut_down());

        let mut dst_unused = vec![0u8; stride * height];
        let unused_handle = unused.submit(ShmCopyJob {
            tag: 1,
            backing: backing.clone(),
            width,
            height,
            src_stride: stride,
            bpp,
            dst: unsafe { RawDstSlice::new(dst_unused.as_mut_ptr(), dst_unused.len(), stride) },
            rects: vec![RectI { x: 0, y: 0, width: 4, height: 4 }],
        });
        assert_eq!(unused.spawned_thread_count(), 0);
        assert_eq!(
            wait_for_completions(&unused, 1),
            vec![CpuJobCompletion {
                id: unused_handle.id(),
                tag: 1,
                outcome: CpuJobOutcome::Cancelled,
            }]
        );

        let mut worker = CpuWorker::new(2).unwrap();
        assert_eq!(worker.spawned_thread_count(), 0);
        assert!(!worker.is_shut_down());

        let mut dst1 = vec![0u8; stride * height];
        let h1 = worker.submit(ShmCopyJob {
            tag: 2,
            backing: backing.clone(),
            width,
            height,
            src_stride: stride,
            bpp,
            dst: unsafe { RawDstSlice::new(dst1.as_mut_ptr(), dst1.len(), stride) },
            rects: vec![RectI { x: 0, y: 0, width: 4, height: 4 }],
        });
        assert_eq!(worker.spawned_thread_count(), 2);
        assert!(!worker.is_shut_down());
        assert_eq!(
            wait_for_completions(&worker, 1),
            vec![CpuJobCompletion { id: h1.id(), tag: 2, outcome: CpuJobOutcome::Completed }]
        );
        assert_eq!(dst1, src_bytes[..stride * height]);

        let mut dst2 = vec![0u8; stride * height];
        let h2 = worker.submit(ShmCopyJob {
            tag: 3,
            backing,
            width,
            height,
            src_stride: stride,
            bpp,
            dst: unsafe { RawDstSlice::new(dst2.as_mut_ptr(), dst2.len(), stride) },
            rects: vec![RectI { x: 0, y: 0, width: 4, height: 4 }],
        });
        assert_eq!(worker.spawned_thread_count(), 2);
        assert_eq!(
            wait_for_completions(&worker, 1),
            vec![CpuJobCompletion { id: h2.id(), tag: 3, outcome: CpuJobOutcome::Completed }]
        );
        assert_eq!(dst2, src_bytes[..stride * height]);

        worker.shutdown();
        assert_eq!(worker.spawned_thread_count(), 0);
        assert!(worker.is_shut_down());
    }
}
