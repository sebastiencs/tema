use std::{
    collections::{BTreeMap, BTreeSet},
    os::fd::{AsRawFd, OwnedFd},
};

use crate::{
    clients::{ClientAction, ClientId},
    cpu_worker::{CpuJobCompletion, CpuJobHandle, CpuJobId, CpuWorker},
    io_uring::{
        model::IoUringAction,
        ring::{PollCompleted, RingId},
    },
    render::{
        AsyncShmDamage, AsyncShmError, AsyncShmEvent, AsyncShmStep, AsyncShmTransferId,
        AsyncShmUploadRequest, Renderer, ShmTextureKey,
    },
    runner::{Dispatcher, Model, ModelAction, ModelFailure, Redispatcher},
    state::{DrmId, OutputId, State},
};

/// Stable 64-bit tag identifying a [`DrmId`] across index generations, used for
/// [`CpuWorker::drain_tag`].
pub(crate) fn drm_cpu_tag(drm_id: DrmId) -> u64 {
    drm_id.as_u64()
}

/// Terminal outcome of one async SHM upload, consumed by M2b's commit queue.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AsyncShmOutcome {
    Ready,
    Cancelled,
    Failed(AsyncShmError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct AsyncShmFinished {
    pub transfer_id: AsyncShmTransferId,
    pub drm_id: DrmId,
    pub client_id: Option<ClientId>,
    pub key: ShmTextureKey,
    pub outcome: AsyncShmOutcome,
}

#[derive(Debug)]
pub(crate) enum AsyncShmAction {
    SyncFileReady { transfer_id: AsyncShmTransferId, ring_id: RingId, ok: bool },
    Stop,
}

impl ModelAction for AsyncShmAction {}

pub(crate) struct AsyncShmModel {
    stopped: bool,
}

impl AsyncShmModel {
    pub(crate) fn new() -> Self {
        Self { stopped: false }
    }
}

impl Model for AsyncShmModel {
    type State = State;
    type Action = AsyncShmAction;
    const STOP: Option<Self::Action> = Some(AsyncShmAction::Stop);

    fn process(
        &mut self,
        state: &mut State,
        action: Self::Action,
        dispatcher: &mut Dispatcher,
    ) -> Result<(), ModelFailure> {
        match action {
            AsyncShmAction::SyncFileReady { transfer_id, ring_id, ok } => {
                if self.stopped {
                    return Ok(());
                }
                let _finished = on_sync_file_ready(state, dispatcher, transfer_id, ring_id, ok);
            }
            AsyncShmAction::Stop => {
                self.stopped = true;
                state.async_shm.cancel_all_polls(dispatcher);
            }
        }
        Ok(())
    }
}

macro_rules! resolve_renderer_mut {
    ($state:expr, $drm_id:expr) => {{
        let drm_id = $drm_id;
        #[cfg(test)]
        {
            if let Some(device) = $state.drm.try_get_mut(drm_id) {
                Some(device.renderer_mut() as &mut dyn Renderer)
            } else {
                $state
                    .test_async_shm_renderers
                    .get_mut(&drm_id)
                    .map(|renderer| renderer as &mut dyn Renderer)
            }
        }
        #[cfg(not(test))]
        {
            $state
                .drm
                .try_get_mut(drm_id)
                .map(|device| device.renderer_mut() as &mut dyn Renderer)
        }
    }};
}

fn record_finished(state: &mut State, finished: AsyncShmFinished) -> Option<ClientId> {
    let client_id = finished.client_id?;
    state
        .async_shm
        .finished
        .insert(finished.transfer_id, finished);
    Some(client_id)
}

fn record_and_wake_finished(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    finished: AsyncShmFinished,
) {
    if let Some(client_id) = record_finished(state, finished) {
        dispatcher.dispatch_to(client_id, ClientAction::FlushCommitQueues);
    }
}

fn drm_supports_async_shm(state: &State, drm_id: DrmId) -> bool {
    if let Some(device) = state.drm.try_get(drm_id) {
        return device.renderer().supports_async_shm();
    }
    #[cfg(test)]
    if let Some(renderer) = state.test_async_shm_renderers.get(&drm_id) {
        return renderer.supports_async_shm();
    }
    false
}

/// Pick the async-SHM-capable `DrmId` for `surface` (the DRM device of `surface`'s active
/// output if its renderer supports async SHM, otherwise the first async-SHM-capable DRM device
/// in `state.drm` / `#[cfg(test)] state.test_async_shm_renderers`). Returns `None` if no
/// async-capable renderer exists.
pub(crate) fn target_drm_for_surface(
    state: &State,
    active_output: Option<OutputId>,
) -> Option<DrmId> {
    if let Some(out_id) = active_output {
        if let Some(drm_id) = state
            .outputs
            .try_get(out_id)
            .and_then(|o| o.backend.drm_id())
        {
            if drm_supports_async_shm(state, drm_id) {
                return Some(drm_id);
            }
        }
    }
    if let Some((drm_id, _)) = state
        .drm
        .iter()
        .find(|(_, drm)| drm.renderer().supports_async_shm())
    {
        return Some(drm_id);
    }
    #[cfg(test)]
    if let Some((&drm_id, _)) = state
        .test_async_shm_renderers
        .iter()
        .find(|(_, r)| r.supports_async_shm())
    {
        return Some(drm_id);
    }
    None
}

pub(crate) fn begin_upload_on_state(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    drm_id: DrmId,
    client_id: ClientId,
    request: AsyncShmUploadRequest,
) -> Result<Option<AsyncShmTransferId>, AsyncShmError> {
    let Some(renderer) = resolve_renderer_mut!(state, drm_id) else {
        return Ok(None);
    };
    state.async_shm.begin_upload_for_client(
        drm_id,
        client_id,
        renderer,
        state.cpu_worker.as_ref(),
        dispatcher,
        request,
    )
}

pub(crate) fn cancel_upload_on_state(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    drm_id: DrmId,
    transfer_id: AsyncShmTransferId,
) {
    state.async_shm.discard_finished(transfer_id);
    if let Some(renderer) = resolve_renderer_mut!(state, drm_id) {
        state
            .async_shm
            .cancel_upload(transfer_id, renderer, dispatcher);
    }
}

pub(crate) fn commit_front_on_state(
    state: &mut State,
    drm_id: DrmId,
    key: ShmTextureKey,
    revision: u64,
    damage: &AsyncShmDamage,
) {
    let Some(renderer) = resolve_renderer_mut!(state, drm_id) else {
        return;
    };
    match damage {
        AsyncShmDamage::Full => renderer.commit_async_shm_front(key, revision, &[], true),
        AsyncShmDamage::Partial(rects) => {
            renderer.commit_async_shm_front(key, revision, rects, false);
        }
    }
}

pub(crate) fn on_sync_file_ready(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    transfer_id: AsyncShmTransferId,
    ring_id: RingId,
    ok: bool,
) -> Option<AsyncShmFinished> {
    let drm_id = state.async_shm.drm_id_for_transfer(transfer_id)?;
    let renderer = resolve_renderer_mut!(state, drm_id)?;
    let finished = state.async_shm.handle_sync_file_ready(
        transfer_id,
        ring_id,
        ok,
        renderer,
        state.cpu_worker.as_ref(),
        dispatcher,
    )?;
    record_and_wake_finished(state, dispatcher, finished);
    Some(finished)
}

pub(crate) fn on_cpu_completions(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    completions: Vec<CpuJobCompletion>,
) -> Vec<AsyncShmFinished> {
    let mut finished = Vec::new();
    let mut woken_clients = BTreeSet::new();
    for completion in completions {
        let Some(drm_id) = state.async_shm.drm_id_for_cpu_job(completion.id) else {
            continue;
        };
        let Some(renderer) = resolve_renderer_mut!(state, drm_id) else {
            continue;
        };
        if let Some(done) = state.async_shm.handle_cpu_completion(
            completion,
            renderer,
            state.cpu_worker.as_ref(),
            dispatcher,
        ) {
            if let Some(client_id) = record_finished(state, done) {
                woken_clients.insert(client_id);
            }
            finished.push(done);
        }
    }
    for client_id in woken_clients {
        dispatcher.dispatch_to(client_id, ClientAction::FlushCommitQueues);
    }
    finished
}

pub(crate) fn cancel_drm_device(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    drm_id: DrmId,
) -> Vec<AsyncShmFinished> {
    let Some(renderer) = resolve_renderer_mut!(state, drm_id) else {
        return Vec::new();
    };
    let finished =
        state
            .async_shm
            .cancel_drm_device(drm_id, renderer, state.cpu_worker.as_ref(), dispatcher);
    let mut woken_clients = BTreeSet::new();
    for &done in &finished {
        if let Some(client_id) = record_finished(state, done) {
            woken_clients.insert(client_id);
        }
    }
    for client_id in woken_clients {
        dispatcher.dispatch_to(client_id, ClientAction::FlushCommitQueues);
    }
    finished
}

struct ActiveTransfer {
    drm_id: DrmId,
    client_id: Option<ClientId>,
    key: ShmTextureKey,
    /// Holds the `sync_file` fd alive until the `IoUringAction::Poll` completes or is cancelled.
    sync_poll: Option<(RingId, OwnedFd)>,
    cpu_job: Option<CpuJobHandle>,
    /// Tombstone flag: retained while `cpu_job` is still running so its completion still reaches
    /// `renderer.advance_async_shm_upload` to release the destination BO safely.
    cancelled: bool,
}

pub(crate) struct AsyncShmDriver {
    transfers: BTreeMap<AsyncShmTransferId, ActiveTransfer>,
    by_cpu_job: BTreeMap<CpuJobId, AsyncShmTransferId>,
    finished: BTreeMap<AsyncShmTransferId, AsyncShmFinished>,
    next_id: u64,
}

impl Default for AsyncShmDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl AsyncShmDriver {
    pub(crate) fn new() -> Self {
        Self {
            transfers: BTreeMap::new(),
            by_cpu_job: BTreeMap::new(),
            finished: BTreeMap::new(),
            next_id: 0,
        }
    }

    /// Start an async SHM upload on `renderer`.
    /// Returns `Ok(None)` when the upload completed synchronously (`AsyncShmStep::Ready`),
    /// `Ok(Some(transfer_id))` when it is now in flight, or `Err(err)` on immediate failure.
    pub(crate) fn begin_upload(
        &mut self,
        drm_id: DrmId,
        renderer: &mut dyn Renderer,
        worker: Option<&CpuWorker>,
        dispatcher: &mut Dispatcher,
        request: AsyncShmUploadRequest,
    ) -> Result<Option<AsyncShmTransferId>, AsyncShmError> {
        self.begin_upload_inner(drm_id, None, renderer, worker, dispatcher, request)
    }

    /// Start an async SHM upload on `renderer` owned by `client_id`.
    /// Stamps `request.tag = drm_cpu_tag(drm_id)` and stores `client_id` so terminal completions
    /// wake the client via `ClientAction::FlushCommitQueues`.
    pub(crate) fn begin_upload_for_client(
        &mut self,
        drm_id: DrmId,
        client_id: ClientId,
        renderer: &mut dyn Renderer,
        worker: Option<&CpuWorker>,
        dispatcher: &mut Dispatcher,
        mut request: AsyncShmUploadRequest,
    ) -> Result<Option<AsyncShmTransferId>, AsyncShmError> {
        request.tag = drm_cpu_tag(drm_id);
        self.begin_upload_inner(drm_id, Some(client_id), renderer, worker, dispatcher, request)
    }

    fn begin_upload_inner(
        &mut self,
        drm_id: DrmId,
        client_id: Option<ClientId>,
        renderer: &mut dyn Renderer,
        worker: Option<&CpuWorker>,
        dispatcher: &mut Dispatcher,
        request: AsyncShmUploadRequest,
    ) -> Result<Option<AsyncShmTransferId>, AsyncShmError> {
        self.next_id += 1;
        let transfer_id = AsyncShmTransferId(self.next_id);
        let key = request.key;
        let step = renderer.begin_async_shm_upload(transfer_id, request);
        self.transfers.insert(
            transfer_id,
            ActiveTransfer {
                drm_id,
                client_id,
                key,
                sync_poll: None,
                cpu_job: None,
                cancelled: false,
            },
        );
        match self.apply_step(transfer_id, step, renderer, worker, dispatcher) {
            None => Ok(Some(transfer_id)),
            Some(finished) => match finished.outcome {
                AsyncShmOutcome::Ready => Ok(None),
                AsyncShmOutcome::Failed(err) => Err(err),
                AsyncShmOutcome::Cancelled => Err(AsyncShmError::UploadFailed),
            },
        }
    }

    /// Take and remove the stored terminal outcome of a previously finished transfer.
    pub(crate) fn take_finished(
        &mut self,
        transfer_id: AsyncShmTransferId,
    ) -> Option<AsyncShmFinished> {
        self.finished.remove(&transfer_id)
    }

    /// Remove any stored finished outcome for `transfer_id` without consuming it (used on cancel).
    pub(crate) fn discard_finished(&mut self, transfer_id: AsyncShmTransferId) {
        self.finished.remove(&transfer_id);
    }

    /// Handle an `io_uring` `Poll` completion for `(transfer_id, ring_id)`.
    /// Ignores stale multishot completions whose `ring_id` does not match the currently armed poll.
    /// Returns `Some(AsyncShmFinished)` if the transfer reached a terminal state.
    pub(crate) fn handle_sync_file_ready(
        &mut self,
        transfer_id: AsyncShmTransferId,
        ring_id: RingId,
        ok: bool,
        renderer: &mut dyn Renderer,
        worker: Option<&CpuWorker>,
        dispatcher: &mut Dispatcher,
    ) -> Option<AsyncShmFinished> {
        let transfer = self.transfers.get_mut(&transfer_id)?;
        if transfer.cancelled {
            return None;
        }
        if transfer.sync_poll.as_ref().map(|(id, _)| *id) != Some(ring_id) {
            return None;
        }
        let (ring_id, _fd) = transfer.sync_poll.take()?;
        // `IoUringAction::Poll` is multishot (`IORING_POLL_ADD_MULTI`); remove it once it fires
        // successfully. On error (`ok == false`), `IoUringState` already retired the operation.
        if ok {
            dispatcher.dispatch(IoUringAction::PollRemove { target: ring_id });
        }
        let step =
            renderer.advance_async_shm_upload(transfer_id, AsyncShmEvent::SyncFileReady { ok });
        self.apply_step(transfer_id, step, renderer, worker, dispatcher)
    }

    /// Route one `CpuJobCompletion` to its owning transfer and advance `renderer`.
    /// Returns `Some(AsyncShmFinished)` if the transfer reached a terminal state.
    pub(crate) fn handle_cpu_completion(
        &mut self,
        completion: CpuJobCompletion,
        renderer: &mut dyn Renderer,
        worker: Option<&CpuWorker>,
        dispatcher: &mut Dispatcher,
    ) -> Option<AsyncShmFinished> {
        let transfer_id = self.by_cpu_job.remove(&completion.id)?;
        let transfer = self.transfers.get_mut(&transfer_id)?;
        transfer.cpu_job = None;
        if transfer.cancelled {
            let _ = renderer.advance_async_shm_upload(
                transfer_id,
                AsyncShmEvent::CpuJobDone(completion.outcome),
            );
            self.transfers.remove(&transfer_id);
            return None;
        }
        let step = renderer
            .advance_async_shm_upload(transfer_id, AsyncShmEvent::CpuJobDone(completion.outcome));
        self.apply_step(transfer_id, step, renderer, worker, dispatcher)
    }

    /// Look up the owning `DrmId` of a pending transfer.
    pub(crate) fn drm_id_for_transfer(&self, transfer_id: AsyncShmTransferId) -> Option<DrmId> {
        self.transfers.get(&transfer_id).map(|t| t.drm_id)
    }

    /// Look up the owning `DrmId` of a pending `CpuJobId`.
    pub(crate) fn drm_id_for_cpu_job(&self, job_id: CpuJobId) -> Option<DrmId> {
        self.by_cpu_job
            .get(&job_id)
            .and_then(|id| self.transfers.get(id))
            .map(|t| t.drm_id)
    }

    /// Cancel one in-flight transfer (surface destroyed / commit dropped).
    /// Cancels any armed `io_uring` `Poll` and `CpuJobHandle`, notifies `renderer.cancel_async_shm_upload`,
    /// and retains a tombstone while a `CpuJob` is still in flight so its late completion is still
    /// delivered to `renderer.advance_async_shm_upload(id, CpuJobDone(...))` for safe BO cleanup.
    pub(crate) fn cancel_upload(
        &mut self,
        transfer_id: AsyncShmTransferId,
        renderer: &mut dyn Renderer,
        dispatcher: &mut Dispatcher,
    ) {
        self.finished.remove(&transfer_id);
        let Some(transfer) = self.transfers.get_mut(&transfer_id) else {
            return;
        };
        if transfer.cancelled {
            return;
        }
        if let Some((ring_id, _fd)) = transfer.sync_poll.take() {
            dispatcher.dispatch(IoUringAction::PollRemove { target: ring_id });
        }
        renderer.cancel_async_shm_upload(transfer_id);
        if let Some(handle) = &transfer.cpu_job {
            handle.cancel();
            transfer.cancelled = true;
        } else {
            self.transfers.remove(&transfer_id);
        }
    }

    /// Cancel all in-flight transfers for `drm_id` on DRM hot-unplug:
    /// 1. Cancels every armed `io_uring` `Poll` for `drm_id`.
    /// 2. Cancels every active `CpuJobHandle` for `drm_id`.
    /// 3. Synchronously calls `worker.drain_tag(drm_cpu_tag(drm_id))` so zero worker threads
    ///    are touching `drm_id`'s BOs.
    /// 4. Calls `renderer.cancel_all_async_shm()`.
    /// 5. Removes all transfers/tombstones for `drm_id` and returns `AsyncShmFinished` (`Cancelled`)
    ///    for every active (non-tombstone) transfer so waiting commit queues can wake.
    pub(crate) fn cancel_drm_device(
        &mut self,
        drm_id: DrmId,
        renderer: &mut dyn Renderer,
        worker: Option<&CpuWorker>,
        dispatcher: &mut Dispatcher,
    ) -> Vec<AsyncShmFinished> {
        let ids: Vec<AsyncShmTransferId> = self
            .transfers
            .iter()
            .filter(|(_, transfer)| transfer.drm_id == drm_id)
            .map(|(&id, _)| id)
            .collect();

        let mut finished = Vec::new();
        for &id in &ids {
            let transfer = self.transfers.get_mut(&id).expect("collected transfer id");
            if let Some((ring_id, _fd)) = transfer.sync_poll.take() {
                dispatcher.dispatch(IoUringAction::PollRemove { target: ring_id });
            }
            if let Some(handle) = &transfer.cpu_job {
                handle.cancel();
                self.by_cpu_job.remove(&handle.id());
            }
            if !transfer.cancelled {
                finished.push(AsyncShmFinished {
                    transfer_id: id,
                    drm_id,
                    client_id: transfer.client_id,
                    key: transfer.key,
                    outcome: AsyncShmOutcome::Cancelled,
                });
            }
        }

        if let Some(worker) = worker {
            let _ = worker.drain_tag(drm_cpu_tag(drm_id));
        }
        renderer.cancel_all_async_shm();

        for id in ids {
            self.transfers.remove(&id);
        }
        finished
    }

    /// Cancel all armed `io_uring` `Poll` operations on compositor shutdown (`AsyncShmModel::Stop`).
    pub(crate) fn cancel_all_polls(&mut self, dispatcher: &mut Dispatcher) {
        for transfer in self.transfers.values_mut() {
            if let Some((ring_id, _fd)) = transfer.sync_poll.take() {
                dispatcher.dispatch(IoUringAction::PollRemove { target: ring_id });
            }
        }
    }

    /// Number of active (non-tombstone) transfers currently tracked.
    pub(crate) fn active_count(&self) -> usize {
        self.transfers.values().filter(|t| !t.cancelled).count()
    }

    fn apply_step(
        &mut self,
        transfer_id: AsyncShmTransferId,
        step: AsyncShmStep,
        renderer: &mut dyn Renderer,
        worker: Option<&CpuWorker>,
        dispatcher: &mut Dispatcher,
    ) -> Option<AsyncShmFinished> {
        match step {
            AsyncShmStep::Ready => {
                Some(self.finish_transfer(transfer_id, AsyncShmOutcome::Ready, dispatcher))
            }
            AsyncShmStep::Failed(err) => {
                Some(self.finish_transfer(transfer_id, AsyncShmOutcome::Failed(err), dispatcher))
            }
            AsyncShmStep::Waiting => {
                let has_wait = {
                    let transfer = self
                        .transfers
                        .get(&transfer_id)
                        .expect("transfer must exist on Waiting");
                    transfer.sync_poll.is_some() || transfer.cpu_job.is_some()
                };
                if !has_wait {
                    renderer.cancel_async_shm_upload(transfer_id);
                    return Some(self.finish_transfer(
                        transfer_id,
                        AsyncShmOutcome::Failed(AsyncShmError::UploadFailed),
                        dispatcher,
                    ));
                }
                None
            }
            AsyncShmStep::Pending(pending) => {
                let invalid = {
                    let transfer = self
                        .transfers
                        .get(&transfer_id)
                        .expect("transfer must exist on Pending");
                    (pending.sync_file.is_none() && pending.cpu_job.is_none())
                        || (pending.cpu_job.is_some() && worker.is_none())
                        || (pending.sync_file.is_some() && transfer.sync_poll.is_some())
                        || (pending.cpu_job.is_some() && transfer.cpu_job.is_some())
                };
                if invalid {
                    renderer.cancel_async_shm_upload(transfer_id);
                    return Some(self.finish_transfer(
                        transfer_id,
                        AsyncShmOutcome::Failed(AsyncShmError::UploadFailed),
                        dispatcher,
                    ));
                }

                let transfer = self
                    .transfers
                    .get_mut(&transfer_id)
                    .expect("transfer must exist when arming waits");
                let drm_id = transfer.drm_id;

                if let Some(fd) = pending.sync_file {
                    let ring_id = RingId::fresh();
                    let raw_fd = fd.as_raw_fd();
                    dispatcher.dispatch(IoUringAction::Poll {
                        id: Some(ring_id),
                        fd: raw_fd,
                        dispatch_to: Redispatcher::to::<AsyncShmModel>(
                            move |res: std::io::Result<PollCompleted>| {
                                AsyncShmAction::SyncFileReady {
                                    transfer_id,
                                    ring_id,
                                    ok: res.is_ok(),
                                }
                            },
                        ),
                    });
                    transfer.sync_poll = Some((ring_id, fd));
                }

                if let Some(mut job) = pending.cpu_job {
                    job.tag = drm_cpu_tag(drm_id);
                    let handle = worker.expect("validated worker.is_some()").submit(job);
                    let job_id = handle.id();
                    self.by_cpu_job.insert(job_id, transfer_id);
                    transfer.cpu_job = Some(handle);
                }

                None
            }
        }
    }

    fn finish_transfer(
        &mut self,
        transfer_id: AsyncShmTransferId,
        outcome: AsyncShmOutcome,
        dispatcher: &mut Dispatcher,
    ) -> AsyncShmFinished {
        let transfer = self
            .transfers
            .get_mut(&transfer_id)
            .expect("transfer must exist when finishing");
        let drm_id = transfer.drm_id;
        let client_id = transfer.client_id;
        let key = transfer.key;
        if let Some((ring_id, _fd)) = transfer.sync_poll.take() {
            dispatcher.dispatch(IoUringAction::PollRemove { target: ring_id });
        }
        if let Some(handle) = &transfer.cpu_job {
            handle.cancel();
            transfer.cancelled = true;
        } else {
            self.transfers.remove(&transfer_id);
        }
        AsyncShmFinished { transfer_id, drm_id, client_id, key, outcome }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        ffi::CString,
        fs::File,
        os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        rc::Rc,
    };

    use {
        super::*,
        crate::{
            buffer_content::ShmReadDesc,
            cpu_worker::{RawDstSlice, ShmCopyError, ShmCopyJob},
            kms::DrmFourcc,
            region::RectI,
            render::{mock::MockRenderer, AsyncShmDamage, AsyncShmPending},
            wayland_objects::wl_shm_pool::{SharedMemory, ShmReadBacking},
        },
    };

    fn dummy_fd() -> OwnedFd {
        OwnedFd::from(File::open("/dev/null").expect("open /dev/null"))
    }

    fn dummy_request(key: ShmTextureKey) -> AsyncShmUploadRequest {
        AsyncShmUploadRequest {
            key,
            tag: 0,
            desc: ShmReadDesc {
                backing: crate::wayland_objects::wl_shm_pool::shared_memory_from_bytes(&[0u8; 4])
                    .read_backing(0, 4),
                width: 1,
                height: 1,
                stride: 4,
                bpp: 4,
            },
            fourcc: DrmFourcc::Argb8888,
            damage: AsyncShmDamage::Full,
            udmabuf: None,
        }
    }

    fn create_memfd(bytes: &[u8], seal_shrink: bool) -> (OwnedFd, Rc<SharedMemory>) {
        let name = CString::new("async-shm-test").unwrap();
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

    fn wait_for_eventfd(fd: RawFd) {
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
            return;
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

    fn make_copy_job(
        tag: u64,
        backing: ShmReadBacking,
        width: usize,
        height: usize,
        stride: usize,
        dst: &mut [u8],
    ) -> ShmCopyJob {
        ShmCopyJob {
            tag,
            backing,
            width,
            height,
            src_stride: stride,
            bpp: 4,
            dst: unsafe { RawDstSlice::new(dst.as_mut_ptr(), dst.len(), stride) },
            rects: vec![RectI { x: 0, y: 0, width: width as i32, height: height as i32 }],
        }
    }

    fn take_poll_id(dispatcher: &mut Dispatcher) -> RingId {
        let actions = dispatcher.test_take_queued_actions::<IoUringAction>();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            IoUringAction::Poll { id: Some(ring_id), .. } => *ring_id,
            other => panic!("expected IoUringAction::Poll, got {other:?}"),
        }
    }

    fn assert_poll_remove(dispatcher: &mut Dispatcher, expected_ring_id: RingId) {
        let actions = dispatcher.test_take_queued_actions::<IoUringAction>();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            IoUringAction::PollRemove { target } => assert_eq!(*target, expected_ring_id),
            other => panic!("expected IoUringAction::PollRemove, got {other:?}"),
        }
    }

    #[test]
    fn immediate_ready_returns_none_and_tracks_nothing() {
        let mut driver = AsyncShmDriver::new();
        let mut renderer = MockRenderer::default();
        renderer.set_async_shm_enabled(true);
        let mut dispatcher = Dispatcher::default();
        let drm_id = DrmId::from_parts(0, 1);
        let key = ShmTextureKey::next();

        let res =
            driver.begin_upload(drm_id, &mut renderer, None, &mut dispatcher, dummy_request(key));
        assert_eq!(res, Ok(None));
        assert_eq!(driver.active_count(), 0);
        assert!(dispatcher
            .test_take_queued_actions::<IoUringAction>()
            .is_empty());
        assert_eq!(renderer.async_shm_events(), &[(AsyncShmTransferId(1), "begin".to_string())]);
    }

    #[test]
    fn single_sync_file_step_polls_removes_poll_and_completes() {
        let mut driver = AsyncShmDriver::new();
        let mut renderer = MockRenderer::default();
        renderer.set_async_shm_enabled(true);
        let mut dispatcher = Dispatcher::default();
        let drm_id = DrmId::from_parts(1, 2);

        // Case 1: ok == true dispatches PollRemove and completes with Ready.
        let key1 = ShmTextureKey::next();
        renderer.push_async_shm_step(AsyncShmStep::Pending(AsyncShmPending {
            sync_file: Some(dummy_fd()),
            cpu_job: None,
        }));
        renderer.push_async_shm_step(AsyncShmStep::Ready);

        let tid1 = driver
            .begin_upload(drm_id, &mut renderer, None, &mut dispatcher, dummy_request(key1))
            .unwrap()
            .expect("transfer in flight");
        assert_eq!(driver.active_count(), 1);
        assert_eq!(driver.drm_id_for_transfer(tid1), Some(drm_id));
        let ring1 = take_poll_id(&mut dispatcher);

        let finished = driver
            .handle_sync_file_ready(tid1, ring1, true, &mut renderer, None, &mut dispatcher)
            .expect("should finish");
        assert_eq!(
            finished,
            AsyncShmFinished {
                transfer_id: tid1,
                drm_id,
                client_id: None,
                key: key1,
                outcome: AsyncShmOutcome::Ready,
            }
        );
        assert_poll_remove(&mut dispatcher, ring1);
        assert_eq!(driver.active_count(), 0);
        assert_eq!(driver.drm_id_for_transfer(tid1), None);

        // Case 2: ok == false does NOT dispatch PollRemove.
        let key2 = ShmTextureKey::next();
        renderer.push_async_shm_step(AsyncShmStep::Pending(AsyncShmPending {
            sync_file: Some(dummy_fd()),
            cpu_job: None,
        }));
        renderer.push_async_shm_step(AsyncShmStep::Failed(AsyncShmError::UploadFailed));

        let tid2 = driver
            .begin_upload(drm_id, &mut renderer, None, &mut dispatcher, dummy_request(key2))
            .unwrap()
            .expect("transfer in flight");
        let ring2 = take_poll_id(&mut dispatcher);

        let finished2 = driver
            .handle_sync_file_ready(tid2, ring2, false, &mut renderer, None, &mut dispatcher)
            .expect("should fail");
        assert_eq!(
            finished2,
            AsyncShmFinished {
                transfer_id: tid2,
                drm_id,
                client_id: None,
                key: key2,
                outcome: AsyncShmOutcome::Failed(AsyncShmError::UploadFailed),
            }
        );
        assert!(dispatcher
            .test_take_queued_actions::<IoUringAction>()
            .is_empty());
        assert_eq!(driver.active_count(), 0);
        assert_eq!(
            renderer.async_shm_events(),
            &[
                (tid1, "begin".to_string()),
                (tid1, "sync_file_ok".to_string()),
                (tid2, "begin".to_string()),
                (tid2, "sync_file_err".to_string()),
            ]
        );
    }

    #[test]
    fn stale_multishot_poll_ring_id_does_not_complete_second_sync_file() {
        let mut driver = AsyncShmDriver::new();
        let mut renderer = MockRenderer::default();
        renderer.set_async_shm_enabled(true);
        let mut dispatcher = Dispatcher::default();
        let drm_id = DrmId::from_parts(0, 1);
        let key = ShmTextureKey::next();

        renderer.push_async_shm_step(AsyncShmStep::Pending(AsyncShmPending {
            sync_file: Some(dummy_fd()),
            cpu_job: None,
        }));
        renderer.push_async_shm_step(AsyncShmStep::Pending(AsyncShmPending {
            sync_file: Some(dummy_fd()),
            cpu_job: None,
        }));
        renderer.push_async_shm_step(AsyncShmStep::Ready);

        let tid = driver
            .begin_upload(drm_id, &mut renderer, None, &mut dispatcher, dummy_request(key))
            .unwrap()
            .unwrap();
        let r1 = take_poll_id(&mut dispatcher);

        // Complete R1, which removes R1 and arms R2.
        assert!(driver
            .handle_sync_file_ready(tid, r1, true, &mut renderer, None, &mut dispatcher)
            .is_none());
        let actions = dispatcher.test_take_queued_actions::<IoUringAction>();
        assert_eq!(actions.len(), 2);
        match &actions[0] {
            IoUringAction::PollRemove { target } => assert_eq!(*target, r1),
            other => panic!("expected PollRemove(r1), got {other:?}"),
        }
        let r2 = match &actions[1] {
            IoUringAction::Poll { id: Some(ring_id), .. } => *ring_id,
            other => panic!("expected Poll(r2), got {other:?}"),
        };
        assert_ne!(r1, r2);

        // Stale multishot completion for R1 must be ignored and keep R2 armed.
        assert!(driver
            .handle_sync_file_ready(tid, r1, true, &mut renderer, None, &mut dispatcher)
            .is_none());
        assert!(dispatcher
            .test_take_queued_actions::<IoUringAction>()
            .is_empty());
        assert_eq!(driver.active_count(), 1);

        // Now R2 fires and completes the transfer.
        let finished = driver
            .handle_sync_file_ready(tid, r2, true, &mut renderer, None, &mut dispatcher)
            .expect("R2 should finish transfer");
        assert_eq!(finished.outcome, AsyncShmOutcome::Ready);
        assert_poll_remove(&mut dispatcher, r2);
        assert_eq!(driver.active_count(), 0);
    }

    #[test]
    fn single_cpu_job_step_submits_copies_and_completes() {
        let src_bytes: Vec<u8> = (0..64u8).collect();
        let (_fd, shm) = create_memfd(&src_bytes, true);
        let backing = shm.read_backing(0, 64);
        let worker = CpuWorker::new(1).unwrap();

        let mut dst = vec![0u8; 64];
        let job = make_copy_job(0, backing, 4, 4, 16, &mut dst);

        let mut driver = AsyncShmDriver::new();
        let mut renderer = MockRenderer::default();
        renderer.set_async_shm_enabled(true);
        let mut dispatcher = Dispatcher::default();
        let drm_id = DrmId::from_parts(2, 5);
        let key = ShmTextureKey::next();

        renderer.push_async_shm_step(AsyncShmStep::Pending(AsyncShmPending {
            sync_file: None,
            cpu_job: Some(job),
        }));
        renderer.push_async_shm_step(AsyncShmStep::Ready);

        let tid = driver
            .begin_upload(drm_id, &mut renderer, Some(&worker), &mut dispatcher, dummy_request(key))
            .unwrap()
            .unwrap();
        assert_eq!(driver.active_count(), 1);

        let mut completions = wait_for_completions(&worker, 1);
        let completion = completions.pop().unwrap();
        let job_id = completion.id;
        assert_eq!(completion.tag, drm_cpu_tag(drm_id));
        assert_eq!(driver.drm_id_for_cpu_job(job_id), Some(drm_id));

        let finished = driver
            .handle_cpu_completion(completion, &mut renderer, Some(&worker), &mut dispatcher)
            .expect("should finish");
        assert_eq!(
            finished,
            AsyncShmFinished {
                transfer_id: tid,
                drm_id,
                client_id: None,
                key,
                outcome: AsyncShmOutcome::Ready,
            }
        );
        assert_eq!(dst, src_bytes);
        assert_eq!(driver.active_count(), 0);
        assert_eq!(driver.drm_id_for_cpu_job(job_id), None);
    }

    #[test]
    fn parallel_sync_file_and_cpu_job_completes_in_either_order() {
        let src_bytes: Vec<u8> = (0..64u8).collect();
        let (_fd, shm) = create_memfd(&src_bytes, true);
        let backing = shm.read_backing(0, 64);
        let worker = CpuWorker::new(1).unwrap();
        let drm_id = DrmId::from_parts(0, 3);

        // Order A: SyncFile finishes first -> Waiting -> CpuJob finishes second -> Ready.
        {
            let mut dst = vec![0u8; 64];
            let mut driver = AsyncShmDriver::new();
            let mut renderer = MockRenderer::default();
            renderer.set_async_shm_enabled(true);
            let mut dispatcher = Dispatcher::default();
            let key = ShmTextureKey::next();

            renderer.push_async_shm_step(AsyncShmStep::Pending(AsyncShmPending {
                sync_file: Some(dummy_fd()),
                cpu_job: Some(make_copy_job(0, backing.clone(), 4, 4, 16, &mut dst)),
            }));
            renderer.push_async_shm_step(AsyncShmStep::Waiting);
            renderer.push_async_shm_step(AsyncShmStep::Ready);

            let tid = driver
                .begin_upload(
                    drm_id,
                    &mut renderer,
                    Some(&worker),
                    &mut dispatcher,
                    dummy_request(key),
                )
                .unwrap()
                .unwrap();
            let ring = take_poll_id(&mut dispatcher);
            let completion = wait_for_completions(&worker, 1).pop().unwrap();

            assert!(driver
                .handle_sync_file_ready(
                    tid,
                    ring,
                    true,
                    &mut renderer,
                    Some(&worker),
                    &mut dispatcher,
                )
                .is_none());
            assert_poll_remove(&mut dispatcher, ring);
            assert_eq!(driver.active_count(), 1);

            let finished = driver
                .handle_cpu_completion(completion, &mut renderer, Some(&worker), &mut dispatcher)
                .expect("should finish after sibling");
            assert_eq!(finished.outcome, AsyncShmOutcome::Ready);
            assert_eq!(driver.active_count(), 0);
            assert_eq!(dst, src_bytes);
        }

        // Order B: CpuJob finishes first -> Waiting -> SyncFile finishes second -> Ready.
        {
            let mut dst = vec![0u8; 64];
            let mut driver = AsyncShmDriver::new();
            let mut renderer = MockRenderer::default();
            renderer.set_async_shm_enabled(true);
            let mut dispatcher = Dispatcher::default();
            let key = ShmTextureKey::next();

            renderer.push_async_shm_step(AsyncShmStep::Pending(AsyncShmPending {
                sync_file: Some(dummy_fd()),
                cpu_job: Some(make_copy_job(0, backing, 4, 4, 16, &mut dst)),
            }));
            renderer.push_async_shm_step(AsyncShmStep::Waiting);
            renderer.push_async_shm_step(AsyncShmStep::Ready);

            let tid = driver
                .begin_upload(
                    drm_id,
                    &mut renderer,
                    Some(&worker),
                    &mut dispatcher,
                    dummy_request(key),
                )
                .unwrap()
                .unwrap();
            let ring = take_poll_id(&mut dispatcher);
            let completion = wait_for_completions(&worker, 1).pop().unwrap();

            assert!(driver
                .handle_cpu_completion(completion, &mut renderer, Some(&worker), &mut dispatcher)
                .is_none());
            assert_eq!(driver.active_count(), 1);

            let finished = driver
                .handle_sync_file_ready(
                    tid,
                    ring,
                    true,
                    &mut renderer,
                    Some(&worker),
                    &mut dispatcher,
                )
                .expect("should finish after sibling");
            assert_eq!(finished.outcome, AsyncShmOutcome::Ready);
            assert_poll_remove(&mut dispatcher, ring);
            assert_eq!(driver.active_count(), 0);
            assert_eq!(dst, src_bytes);
        }
    }

    #[test]
    fn truncated_cpu_job_propagates_truncated_error() {
        let src_bytes = vec![0x5Au8; 64];
        let (fd, shm) = create_memfd(&src_bytes, false);
        let backing = shm.read_backing(0, 64);
        drop(shm);
        assert_eq!(unsafe { libc::ftruncate(fd.as_raw_fd(), 0) }, 0);

        let worker = CpuWorker::new(1).unwrap();
        let mut dst = vec![0u8; 64];
        let job = make_copy_job(0, backing, 4, 4, 16, &mut dst);

        let mut driver = AsyncShmDriver::new();
        let mut renderer = MockRenderer::default();
        renderer.set_async_shm_enabled(true);
        let mut dispatcher = Dispatcher::default();
        let drm_id = DrmId::from_parts(0, 1);
        let key = ShmTextureKey::next();

        renderer.push_async_shm_step(AsyncShmStep::Pending(AsyncShmPending {
            sync_file: None,
            cpu_job: Some(job),
        }));
        renderer.push_async_shm_step(AsyncShmStep::Failed(AsyncShmError::Truncated));

        let tid = driver
            .begin_upload(drm_id, &mut renderer, Some(&worker), &mut dispatcher, dummy_request(key))
            .unwrap()
            .unwrap();

        let completion = wait_for_completions(&worker, 1).pop().unwrap();
        assert_eq!(
            completion.outcome,
            crate::cpu_worker::CpuJobOutcome::Failed(ShmCopyError::Truncated)
        );

        let finished = driver
            .handle_cpu_completion(completion, &mut renderer, Some(&worker), &mut dispatcher)
            .expect("should report Truncated");
        assert_eq!(
            finished,
            AsyncShmFinished {
                transfer_id: tid,
                drm_id,
                client_id: None,
                key,
                outcome: AsyncShmOutcome::Failed(AsyncShmError::Truncated),
            }
        );
        assert_eq!(driver.active_count(), 0);
    }

    #[test]
    fn cancel_upload_removes_poll_and_retains_tombstone_until_cpu_done() {
        let src_bytes = vec![0x33u8; 64];
        let (_fd, shm) = create_memfd(&src_bytes, true);
        let backing = shm.read_backing(0, 64);
        let worker = CpuWorker::new(1).unwrap();
        let mut dst = vec![0u8; 64];
        let job = make_copy_job(0, backing, 4, 4, 16, &mut dst);

        let mut driver = AsyncShmDriver::new();
        let mut renderer = MockRenderer::default();
        renderer.set_async_shm_enabled(true);
        let mut dispatcher = Dispatcher::default();
        let drm_id = DrmId::from_parts(3, 1);
        let key = ShmTextureKey::next();

        renderer.push_async_shm_step(AsyncShmStep::Pending(AsyncShmPending {
            sync_file: Some(dummy_fd()),
            cpu_job: Some(job),
        }));
        // Even if renderer returns Pending/Ready on late CpuJobDone, tombstone ignores it.
        renderer.push_async_shm_step(AsyncShmStep::Ready);

        let tid = driver
            .begin_upload(drm_id, &mut renderer, Some(&worker), &mut dispatcher, dummy_request(key))
            .unwrap()
            .unwrap();
        let ring = take_poll_id(&mut dispatcher);

        driver.cancel_upload(tid, &mut renderer, &mut dispatcher);
        assert_poll_remove(&mut dispatcher, ring);
        assert_eq!(driver.active_count(), 0);
        // Stale sync_file completion for cancelled tombstone must be ignored.
        assert!(driver
            .handle_sync_file_ready(tid, ring, true, &mut renderer, Some(&worker), &mut dispatcher)
            .is_none());

        let completion = wait_for_completions(&worker, 1).pop().unwrap();
        let job_id = completion.id;
        assert_eq!(driver.drm_id_for_cpu_job(job_id), Some(drm_id));

        let res =
            driver.handle_cpu_completion(completion, &mut renderer, Some(&worker), &mut dispatcher);
        assert_eq!(res, None);
        assert_eq!(driver.drm_id_for_transfer(tid), None);
        assert_eq!(driver.drm_id_for_cpu_job(job_id), None);

        let events = renderer.async_shm_events();
        assert_eq!(events[0], (tid, "begin".to_string()));
        assert_eq!(events[1], (tid, "cancel".to_string()));
        assert_eq!(events.len(), 3);
        assert_eq!(events[2].0, tid);
        assert!(events[2].1 == "cpu_cancelled" || events[2].1 == "cpu_completed");
    }

    #[test]
    fn pending_cpu_job_without_worker_fails_cleanly_without_leaking_poll() {
        let (_fd, shm) = create_memfd(&[0u8; 64], true);
        let backing = shm.read_backing(0, 64);
        let mut dst = vec![0u8; 64];
        let job = make_copy_job(0, backing, 4, 4, 16, &mut dst);

        let mut driver = AsyncShmDriver::new();
        let mut renderer = MockRenderer::default();
        renderer.set_async_shm_enabled(true);
        let mut dispatcher = Dispatcher::default();
        let drm_id = DrmId::from_parts(0, 1);
        let key = ShmTextureKey::next();

        renderer.push_async_shm_step(AsyncShmStep::Pending(AsyncShmPending {
            sync_file: Some(dummy_fd()),
            cpu_job: Some(job),
        }));

        let res =
            driver.begin_upload(drm_id, &mut renderer, None, &mut dispatcher, dummy_request(key));
        assert_eq!(res, Err(AsyncShmError::UploadFailed));
        assert_eq!(driver.active_count(), 0);
        assert!(dispatcher
            .test_take_queued_actions::<IoUringAction>()
            .is_empty());
        assert_eq!(
            renderer.async_shm_events(),
            &[
                (AsyncShmTransferId(1), "begin".to_string()),
                (AsyncShmTransferId(1), "cancel".to_string()),
            ]
        );
    }

    #[test]
    fn cancel_drm_device_drains_worker_tag_and_cancels_all_device_transfers() {
        let src_bytes: Vec<u8> = (0..64u8).collect();
        let (_fd, shm) = create_memfd(&src_bytes, true);
        let backing = shm.read_backing(0, 64);
        let worker = CpuWorker::new(1).unwrap();

        let drm1 = DrmId::from_parts(1, 1);
        let drm2 = DrmId::from_parts(2, 1);

        let mut dst1 = vec![0u8; 64];
        let mut dst2 = vec![0u8; 64];
        let mut dst_other = vec![0u8; 64];

        let mut driver = AsyncShmDriver::new();
        let mut renderer1 = MockRenderer::default();
        renderer1.set_async_shm_enabled(true);
        let mut renderer2 = MockRenderer::default();
        renderer2.set_async_shm_enabled(true);
        let mut dispatcher = Dispatcher::default();

        // Transfer 1 on drm1: sync_file + cpu_job (active).
        let key1 = ShmTextureKey::next();
        renderer1.push_async_shm_step(AsyncShmStep::Pending(AsyncShmPending {
            sync_file: Some(dummy_fd()),
            cpu_job: Some(make_copy_job(0, backing.clone(), 4, 4, 16, &mut dst1)),
        }));
        let tid1 = driver
            .begin_upload(drm1, &mut renderer1, Some(&worker), &mut dispatcher, dummy_request(key1))
            .unwrap()
            .unwrap();
        let ring1 = take_poll_id(&mut dispatcher);

        // Transfer 2 on drm1: cpu_job already turned into a tombstone via cancel_upload.
        let key2 = ShmTextureKey::next();
        renderer1.push_async_shm_step(AsyncShmStep::Pending(AsyncShmPending {
            sync_file: None,
            cpu_job: Some(make_copy_job(0, backing.clone(), 4, 4, 16, &mut dst2)),
        }));
        let tid2 = driver
            .begin_upload(drm1, &mut renderer1, Some(&worker), &mut dispatcher, dummy_request(key2))
            .unwrap()
            .unwrap();
        driver.cancel_upload(tid2, &mut renderer1, &mut dispatcher);

        // Transfer 3 on drm2: must remain untouched.
        let key3 = ShmTextureKey::next();
        renderer2.push_async_shm_step(AsyncShmStep::Pending(AsyncShmPending {
            sync_file: None,
            cpu_job: Some(make_copy_job(0, backing, 4, 4, 16, &mut dst_other)),
        }));
        renderer2.push_async_shm_step(AsyncShmStep::Ready);
        let tid3 = driver
            .begin_upload(drm2, &mut renderer2, Some(&worker), &mut dispatcher, dummy_request(key3))
            .unwrap()
            .unwrap();

        let finished =
            driver.cancel_drm_device(drm1, &mut renderer1, Some(&worker), &mut dispatcher);

        // Only the active (non-tombstone) drm1 transfer is reported as Cancelled.
        assert_eq!(
            finished,
            vec![AsyncShmFinished {
                transfer_id: tid1,
                drm_id: drm1,
                client_id: None,
                key: key1,
                outcome: AsyncShmOutcome::Cancelled,
            }]
        );
        assert_poll_remove(&mut dispatcher, ring1);
        assert_eq!(driver.active_count(), 1);
        assert_eq!(driver.drm_id_for_transfer(tid1), None);
        assert_eq!(driver.drm_id_for_transfer(tid2), None);
        assert_eq!(driver.drm_id_for_transfer(tid3), Some(drm2));
        assert!(renderer1
            .async_shm_events()
            .contains(&(AsyncShmTransferId(0), "cancel_all".to_string())));

        // drm2's job was not drained and completes normally.
        let completions = wait_for_completions(&worker, 1);
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].tag, drm_cpu_tag(drm2));
        let done3 = driver
            .handle_cpu_completion(
                completions.into_iter().next().unwrap(),
                &mut renderer2,
                Some(&worker),
                &mut dispatcher,
            )
            .expect("drm2 transfer should complete");
        assert_eq!(
            done3,
            AsyncShmFinished {
                transfer_id: tid3,
                drm_id: drm2,
                client_id: None,
                key: key3,
                outcome: AsyncShmOutcome::Ready,
            }
        );
        assert_eq!(dst_other, src_bytes);
        assert_eq!(driver.active_count(), 0);
    }

    #[test]
    fn model_stop_cancels_all_pending_polls_and_ignores_late_ready() {
        let mut state = crate::test_support::state_for_tests();
        let drm_id = DrmId::from_parts(1, 0);
        let key = ShmTextureKey::next();

        let mut renderer = MockRenderer::default();
        renderer.set_async_shm_enabled(true);
        renderer.push_async_shm_step(AsyncShmStep::Pending(AsyncShmPending {
            sync_file: Some(dummy_fd()),
            cpu_job: None,
        }));
        renderer.push_async_shm_step(AsyncShmStep::Ready);
        state.test_async_shm_renderers.insert(drm_id, renderer);

        let mut dispatcher = Dispatcher::default();
        let tid = state
            .async_shm
            .begin_upload(
                drm_id,
                state.test_async_shm_renderers.get_mut(&drm_id).unwrap(),
                None,
                &mut dispatcher,
                dummy_request(key),
            )
            .unwrap()
            .expect("transfer should be in flight");
        let ring_id = take_poll_id(&mut dispatcher);
        assert_eq!(state.async_shm.active_count(), 1);

        let mut model = AsyncShmModel::new();
        let mut stop_dispatcher = Dispatcher::default();
        model
            .process(&mut state, AsyncShmAction::Stop, &mut stop_dispatcher)
            .unwrap();
        assert_poll_remove(&mut stop_dispatcher, ring_id);

        // Late SyncFileReady after Stop must be ignored.
        let mut late_dispatcher = Dispatcher::default();
        model
            .process(
                &mut state,
                AsyncShmAction::SyncFileReady { transfer_id: tid, ring_id, ok: true },
                &mut late_dispatcher,
            )
            .unwrap();
        assert!(late_dispatcher
            .test_take_queued_actions::<IoUringAction>()
            .is_empty());
        assert_eq!(
            state.test_async_shm_renderers[&drm_id].async_shm_events(),
            &[(tid, "begin".to_string())]
        );
    }

    #[test]
    fn cpu_worker_model_wake_routes_completions_through_async_shm_driver() {
        let src_bytes: Vec<u8> = (0..64u8).collect();
        let (_fd, shm) = create_memfd(&src_bytes, true);
        let backing = shm.read_backing(0, 64);

        let mut state = crate::test_support::state_for_tests();
        state.cpu_worker = Some(CpuWorker::new(1).unwrap());
        let eventfd = state.cpu_worker.as_ref().unwrap().eventfd_raw();

        let drm_id = DrmId::from_parts(2, 1);
        let key = ShmTextureKey::next();
        let mut dst = vec![0u8; 64];
        let job = make_copy_job(0, backing, 4, 4, 16, &mut dst);

        let mut renderer = MockRenderer::default();
        renderer.set_async_shm_enabled(true);
        renderer.push_async_shm_step(AsyncShmStep::Pending(AsyncShmPending {
            sync_file: None,
            cpu_job: Some(job),
        }));
        renderer.push_async_shm_step(AsyncShmStep::Ready);
        state.test_async_shm_renderers.insert(drm_id, renderer);

        let mut cpu_model = crate::cpu_worker::CpuWorkerModel::new();
        let mut start_dispatcher = Dispatcher::default();
        cpu_model
            .process(&mut state, crate::cpu_worker::CpuWorkerAction::Start, &mut start_dispatcher)
            .unwrap();
        assert_eq!(
            start_dispatcher
                .test_take_queued_actions::<IoUringAction>()
                .len(),
            1
        );

        let mut upload_dispatcher = Dispatcher::default();
        let tid = state
            .async_shm
            .begin_upload(
                drm_id,
                state.test_async_shm_renderers.get_mut(&drm_id).unwrap(),
                state.cpu_worker.as_ref(),
                &mut upload_dispatcher,
                dummy_request(key),
            )
            .unwrap()
            .expect("transfer should be in flight");
        assert_eq!(state.async_shm.active_count(), 1);

        // Wait until worker signals eventfd, then deliver CpuWorkerAction::Wake.
        let mut pfd = libc::pollfd { fd: eventfd, events: libc::POLLIN, revents: 0 };
        loop {
            let rc = unsafe { libc::poll(&mut pfd, 1, 5000) };
            if rc < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            assert_eq!(rc, 1);
            break;
        }

        let mut wake_dispatcher = Dispatcher::default();
        cpu_model
            .process(&mut state, crate::cpu_worker::CpuWorkerAction::Wake, &mut wake_dispatcher)
            .unwrap();

        assert_eq!(state.async_shm.active_count(), 0);
        assert_eq!(state.async_shm.drm_id_for_transfer(tid), None);
        assert_eq!(dst, src_bytes);
        assert_eq!(
            state.test_async_shm_renderers[&drm_id].async_shm_events(),
            &[(tid, "begin".to_string()), (tid, "cpu_completed".to_string())]
        );
    }

    #[test]
    fn finalize_backend_removal_cancels_and_drains_device_transfers() {
        let src_bytes: Vec<u8> = (0..64u8).collect();
        let (_fd, shm) = create_memfd(&src_bytes, true);
        let backing = shm.read_backing(0, 64);

        let mut state = crate::test_support::state_for_tests();
        state.cpu_worker = Some(CpuWorker::new(1).unwrap());

        let drm_id = DrmId::from_parts(4, 2);
        let key = ShmTextureKey::next();
        let mut dst = vec![0u8; 64];
        let job = make_copy_job(0, backing, 4, 4, 16, &mut dst);

        let mut renderer = MockRenderer::default();
        renderer.set_async_shm_enabled(true);
        renderer.push_async_shm_step(AsyncShmStep::Pending(AsyncShmPending {
            sync_file: Some(dummy_fd()),
            cpu_job: Some(job),
        }));
        state.test_async_shm_renderers.insert(drm_id, renderer);

        let mut upload_dispatcher = Dispatcher::default();
        let tid = state
            .async_shm
            .begin_upload(
                drm_id,
                state.test_async_shm_renderers.get_mut(&drm_id).unwrap(),
                state.cpu_worker.as_ref(),
                &mut upload_dispatcher,
                dummy_request(key),
            )
            .unwrap()
            .expect("transfer should be in flight");
        let ring_id = take_poll_id(&mut upload_dispatcher);
        assert_eq!(state.async_shm.active_count(), 1);

        let mut udev = crate::udev::Udev::new().expect("udev monitor");
        let mut udev_dispatcher = Dispatcher::default();
        udev.process(
            &mut state,
            crate::udev::UdevAction::FinalizeBackendRemoval { drm_id },
            &mut udev_dispatcher,
        )
        .unwrap();

        assert_poll_remove(&mut udev_dispatcher, ring_id);
        assert_eq!(state.async_shm.active_count(), 0);
        assert_eq!(state.async_shm.drm_id_for_transfer(tid), None);
        assert!(state.test_async_shm_renderers[&drm_id]
            .async_shm_events()
            .contains(&(AsyncShmTransferId(0), "cancel_all".to_string())));
    }

    #[test]
    fn sync_file_and_cpu_completions_store_finished_and_wake_client() {
        let src_bytes: Vec<u8> = (0..64u8).collect();
        let (_fd, shm) = create_memfd(&src_bytes, true);
        let backing = shm.read_backing(0, 64);

        let mut state = crate::test_support::state_for_tests();
        state.cpu_worker = Some(CpuWorker::new(1).unwrap());

        let drm_id = DrmId::from_parts(1, 0);
        let client_id = ClientId::from_raw(7);

        let mut dst1 = vec![0u8; 64];
        let mut dst2 = vec![0u8; 64];
        let mut renderer = MockRenderer::default();
        renderer.set_async_shm_enabled(true);
        // Transfer 1: sync_file -> Ready.
        renderer.push_async_shm_step(AsyncShmStep::Pending(AsyncShmPending {
            sync_file: Some(dummy_fd()),
            cpu_job: None,
        }));
        renderer.push_async_shm_step(AsyncShmStep::Ready);
        // Transfer 2 & 3: cpu_job -> Ready (both for same client to verify batch wakeup dedup).
        renderer.push_async_shm_step(AsyncShmStep::Pending(AsyncShmPending {
            sync_file: None,
            cpu_job: Some(make_copy_job(0, backing.clone(), 4, 4, 16, &mut dst1)),
        }));
        renderer.push_async_shm_step(AsyncShmStep::Pending(AsyncShmPending {
            sync_file: None,
            cpu_job: Some(make_copy_job(0, backing, 4, 4, 16, &mut dst2)),
        }));
        renderer.push_async_shm_step(AsyncShmStep::Ready);
        renderer.push_async_shm_step(AsyncShmStep::Ready);
        state.test_async_shm_renderers.insert(drm_id, renderer);

        let key1 = ShmTextureKey::next();
        let mut upload_dispatcher = Dispatcher::default();
        let tid1 = begin_upload_on_state(
            &mut state,
            &mut upload_dispatcher,
            drm_id,
            client_id,
            dummy_request(key1),
        )
        .unwrap()
        .expect("tid1 should be in flight");
        let ring1 = take_poll_id(&mut upload_dispatcher);

        let mut sync_dispatcher = Dispatcher::default();
        let fin1 = on_sync_file_ready(&mut state, &mut sync_dispatcher, tid1, ring1, true)
            .expect("sync_file should finish tid1");
        assert_eq!(
            fin1,
            AsyncShmFinished {
                transfer_id: tid1,
                drm_id,
                client_id: Some(client_id),
                key: key1,
                outcome: AsyncShmOutcome::Ready,
            }
        );
        let sync_wakes = sync_dispatcher.test_take_actions_for::<ClientAction, _>(client_id);
        assert_eq!(sync_wakes.len(), 1);
        assert!(matches!(sync_wakes[0], ClientAction::FlushCommitQueues));
        assert_eq!(state.async_shm.take_finished(tid1), Some(fin1));
        assert_eq!(state.async_shm.take_finished(tid1), None);

        let key2 = ShmTextureKey::next();
        let key3 = ShmTextureKey::next();
        let tid2 = begin_upload_on_state(
            &mut state,
            &mut upload_dispatcher,
            drm_id,
            client_id,
            dummy_request(key2),
        )
        .unwrap()
        .expect("tid2 should be in flight");
        let tid3 = begin_upload_on_state(
            &mut state,
            &mut upload_dispatcher,
            drm_id,
            client_id,
            dummy_request(key3),
        )
        .unwrap()
        .expect("tid3 should be in flight");

        let completions = wait_for_completions(state.cpu_worker.as_ref().unwrap(), 2);
        assert!(completions.iter().all(|c| c.tag == drm_cpu_tag(drm_id)));

        let mut cpu_dispatcher = Dispatcher::default();
        let finished_batch = on_cpu_completions(&mut state, &mut cpu_dispatcher, completions);
        assert_eq!(finished_batch.len(), 2);
        let cpu_wakes = cpu_dispatcher.test_take_actions_for::<ClientAction, _>(client_id);
        assert_eq!(cpu_wakes.len(), 1);
        assert!(matches!(cpu_wakes[0], ClientAction::FlushCommitQueues));

        assert_eq!(
            state
                .async_shm
                .take_finished(tid2)
                .map(|f| (f.client_id, f.key, f.outcome)),
            Some((Some(client_id), key2, AsyncShmOutcome::Ready))
        );
        // cancel_upload_on_state discards any unconsumed finished entry too.
        cancel_upload_on_state(&mut state, &mut cpu_dispatcher, drm_id, tid3);
        assert_eq!(state.async_shm.take_finished(tid3), None);
    }

    #[test]
    fn cancel_drm_device_stores_cancelled_and_wakes_client() {
        let src_bytes: Vec<u8> = (0..64u8).collect();
        let (_fd, shm) = create_memfd(&src_bytes, true);
        let backing = shm.read_backing(0, 64);

        let mut state = crate::test_support::state_for_tests();
        state.cpu_worker = Some(CpuWorker::new(1).unwrap());

        let drm_id = DrmId::from_parts(2, 0);
        let client1 = ClientId::from_raw(11);
        let client2 = ClientId::from_raw(12);

        let mut dst1 = vec![0u8; 64];
        let mut dst2 = vec![0u8; 64];
        let mut dst3 = vec![0u8; 64];
        let mut renderer = MockRenderer::default();
        renderer.set_async_shm_enabled(true);
        renderer.push_async_shm_step(AsyncShmStep::Pending(AsyncShmPending {
            sync_file: Some(dummy_fd()),
            cpu_job: Some(make_copy_job(0, backing.clone(), 4, 4, 16, &mut dst1)),
        }));
        renderer.push_async_shm_step(AsyncShmStep::Pending(AsyncShmPending {
            sync_file: None,
            cpu_job: Some(make_copy_job(0, backing.clone(), 4, 4, 16, &mut dst2)),
        }));
        renderer.push_async_shm_step(AsyncShmStep::Pending(AsyncShmPending {
            sync_file: Some(dummy_fd()),
            cpu_job: Some(make_copy_job(0, backing, 4, 4, 16, &mut dst3)),
        }));
        state.test_async_shm_renderers.insert(drm_id, renderer);

        let mut upload_dispatcher = Dispatcher::default();
        let key1 = ShmTextureKey::next();
        let key2 = ShmTextureKey::next();
        let key3 = ShmTextureKey::next();
        let t1 = begin_upload_on_state(
            &mut state,
            &mut upload_dispatcher,
            drm_id,
            client1,
            dummy_request(key1),
        )
        .unwrap()
        .unwrap();
        let t2 = begin_upload_on_state(
            &mut state,
            &mut upload_dispatcher,
            drm_id,
            client1,
            dummy_request(key2),
        )
        .unwrap()
        .unwrap();
        let t3 = begin_upload_on_state(
            &mut state,
            &mut upload_dispatcher,
            drm_id,
            client2,
            dummy_request(key3),
        )
        .unwrap()
        .unwrap();

        let mut cancel_dispatcher = Dispatcher::default();
        let cancelled = cancel_drm_device(&mut state, &mut cancel_dispatcher, drm_id);
        assert_eq!(cancelled.len(), 3);

        let wakes1 = cancel_dispatcher.test_take_actions_for::<ClientAction, _>(client1);
        assert_eq!(wakes1.len(), 1);
        assert!(matches!(wakes1[0], ClientAction::FlushCommitQueues));

        let wakes2 = cancel_dispatcher.test_take_actions_for::<ClientAction, _>(client2);
        assert_eq!(wakes2.len(), 1);
        assert!(matches!(wakes2[0], ClientAction::FlushCommitQueues));

        assert_eq!(
            state.async_shm.take_finished(t1),
            Some(AsyncShmFinished {
                transfer_id: t1,
                drm_id,
                client_id: Some(client1),
                key: key1,
                outcome: AsyncShmOutcome::Cancelled,
            })
        );
        assert_eq!(
            state.async_shm.take_finished(t2),
            Some(AsyncShmFinished {
                transfer_id: t2,
                drm_id,
                client_id: Some(client1),
                key: key2,
                outcome: AsyncShmOutcome::Cancelled,
            })
        );
        assert_eq!(
            state.async_shm.take_finished(t3),
            Some(AsyncShmFinished {
                transfer_id: t3,
                drm_id,
                client_id: Some(client2),
                key: key3,
                outcome: AsyncShmOutcome::Cancelled,
            })
        );
    }

    #[test]
    fn target_drm_for_surface_prefers_active_output_and_falls_back() {
        let mut state = crate::test_support::state_for_tests();
        assert_eq!(target_drm_for_surface(&state, None), None);

        let drm_disabled = DrmId::from_parts(0, 1);
        let drm1 = DrmId::from_parts(1, 1);
        let drm2 = DrmId::from_parts(2, 1);

        let disabled_renderer = MockRenderer::default();
        let mut r1 = MockRenderer::default();
        r1.set_async_shm_enabled(true);
        let mut r2 = MockRenderer::default();
        r2.set_async_shm_enabled(true);

        state
            .test_async_shm_renderers
            .insert(drm_disabled, disabled_renderer);
        state.test_async_shm_renderers.insert(drm1, r1);
        state.test_async_shm_renderers.insert(drm2, r2);

        let out_disabled = state.insert_output(crate::test_support::test_output(
            crate::state::BackendOutputRef::new(drm_disabled),
            10,
            0,
            0,
            1920,
            1080,
            "OUT-DISABLED",
        ));
        let out2 = state.insert_output(crate::test_support::test_output(
            crate::state::BackendOutputRef::new(drm2),
            20,
            1920,
            0,
            1920,
            1080,
            "OUT-2",
        ));

        // Active output's async-capable DRM is preferred over the first one in the map.
        assert_eq!(target_drm_for_surface(&state, Some(out2)), Some(drm2));
        // Active output with async-disabled DRM falls back to first async-capable DRM.
        assert_eq!(target_drm_for_surface(&state, Some(out_disabled)), Some(drm1));
        // Missing / None active output falls back to first async-capable DRM.
        assert_eq!(target_drm_for_surface(&state, None), Some(drm1));
        assert_eq!(target_drm_for_surface(&state, Some(OutputId::invalid())), Some(drm1));

        // If no async-capable renderer remains, returns None.
        state.test_async_shm_renderers.remove(&drm1);
        state.test_async_shm_renderers.remove(&drm2);
        assert_eq!(target_drm_for_surface(&state, Some(out_disabled)), None);
        assert_eq!(target_drm_for_surface(&state, None), None);
    }

    #[test]
    fn commit_front_on_state_forwards_full_and_partial_damage() {
        let mut state = crate::test_support::state_for_tests();
        let drm_id = DrmId::from_parts(0, 1);
        let mut renderer = MockRenderer::default();
        renderer.set_async_shm_enabled(true);
        state.test_async_shm_renderers.insert(drm_id, renderer);

        let key1 = ShmTextureKey::next();
        let key2 = ShmTextureKey::next();
        let r1 = RectI::new(0, 0, 10, 20).unwrap();
        let r2 = RectI::new(5, 5, 15, 25).unwrap();

        commit_front_on_state(&mut state, drm_id, key1, 5, &AsyncShmDamage::Full);
        commit_front_on_state(&mut state, drm_id, key2, 6, &AsyncShmDamage::Partial(vec![r1, r2]));
        // Absent DRM device is a safe no-op.
        commit_front_on_state(&mut state, DrmId::from_parts(9, 9), key2, 7, &AsyncShmDamage::Full);

        assert_eq!(
            state.test_async_shm_renderers[&drm_id].committed_async_shm_fronts(),
            &[(key1, 5, Vec::new(), true), (key2, 6, vec![r1, r2], false)]
        );
    }
}
