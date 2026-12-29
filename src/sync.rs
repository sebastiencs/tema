use std::{
    io,
    os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};

use nix::unistd::dup;

use crate::{
    clients::{ClientDispatcher, Resolved},
    drm::DrmFd,
    io_uring::{model::IoUringAction, ring::RingId},
    kms::{SyncobjHandleFlags, SyncobjId, SyncobjWaitFlags},
    protocol_generated::{WlBufferId, WlSurfaceId},
    runner::{Dispatcher, Model, ModelAction, Redispatcher},
    state::State,
};

#[derive(Debug)]
struct SyncTimelineInner {
    drm: DrmFd,
    handle: SyncobjId,
}

impl Drop for SyncTimelineInner {
    fn drop(&mut self) {
        if let Err(error) = self.drm.kms().destroy_syncobj(self.handle) {
            log::warn!(
                "failed to destroy imported syncobj timeline handle={:?}: {:?}",
                self.handle,
                error
            );
        }
    }
}

#[derive(Debug, Clone)]
pub struct SyncTimeline {
    inner: Rc<SyncTimelineInner>,
}

impl SyncTimeline {
    pub fn new(drm: DrmFd, handle: SyncobjId) -> Self {
        Self { inner: Rc::new(SyncTimelineInner { drm, handle }) }
    }

    pub fn handle(&self) -> SyncobjId {
        self.inner.handle
    }

    pub fn drm(&self) -> &DrmFd {
        &self.inner.drm
    }
}

#[derive(Debug, Clone)]
pub enum AcquireSync {
    None,
    SyncFile(Rc<OwnedFd>),
    TimelinePoint { timeline: SyncTimeline, point: u64 },
}

impl Default for AcquireSync {
    fn default() -> Self {
        Self::None
    }
}

/// What an `AcquireReadyWaiter` waits on.
#[derive(Debug)]
pub enum AcquireWaitFd {
    /// An eventfd armed by `syncobj_eventfd`: it is read once.
    Eventfd(OwnedFd),
    /// A sync file (a copy of the acquire's fd): it is polled for `POLLIN`.
    SyncFile(OwnedFd),
}

#[derive(Debug, Clone)]
pub enum ReleasePoint {
    None,
    TimelinePoint { timeline: SyncTimeline, point: u64 },
}

impl Default for ReleasePoint {
    fn default() -> Self {
        Self::None
    }
}

#[derive(Debug, Clone, Default)]
pub struct SurfaceSyncState {
    pub acquire: AcquireSync,
    pub release: ReleasePoint,
}

#[derive(Debug, Clone)]
pub struct RetiredBufferCandidate {
    pub buffer: Resolved<WlBufferId>,
    pub sync: SurfaceSyncState,
    pub release_callbacks: Vec<Resolved<crate::protocol_generated::WlCallbackId>>,
}

#[derive(Debug, Clone)]
pub struct DeferredRelease {
    pub buffer: Resolved<WlBufferId>,
    pub release: ReleasePoint,
    pub release_callbacks: Vec<Resolved<crate::protocol_generated::WlCallbackId>>,
}

impl AcquireSync {
    pub fn from_sync_file(fd: OwnedFd) -> Self {
        Self::SyncFile(Rc::new(fd))
    }

    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    pub fn is_ready_now(&self) -> bool {
        match self {
            Self::None => true,
            Self::SyncFile(fd) => poll_fd_ready(fd.as_fd(), 0),
            Self::TimelinePoint { timeline, point } => {
                match timeline.drm().kms().syncobj_timeline_wait(
                    &[timeline.handle()],
                    &[*point],
                    0,
                    SyncobjWaitFlags::empty(),
                ) {
                    Ok(_) => true,
                    Err(error) => {
                        let raw = error.raw_os_error();
                        #[cfg(target_os = "linux")]
                        let is_timeout = raw == Some(libc::ETIME) || raw == Some(libc::ETIMEDOUT);
                        #[cfg(not(target_os = "linux"))]
                        let is_timeout = raw == Some(libc::ETIMEDOUT);

                        if is_timeout {
                            false
                        } else {
                            log::warn!(
                            "explicit acquire readiness check failed for syncobj timeline: {:?}",
                            error
                        );
                            false
                        }
                    }
                }
            }
        }
    }

    pub fn prepare_wait_fd(&self) -> io::Result<Option<OwnedFd>> {
        match self {
            Self::None => Ok(None),
            _ => self.export_sync_file().map(Some),
        }
    }

    pub fn prepare_waiter_fd(&self) -> io::Result<Option<AcquireWaitFd>> {
        match self {
            Self::None => Ok(None),
            Self::SyncFile(fd) => dup(fd.as_fd())
                .map(|fd| Some(AcquireWaitFd::SyncFile(fd)))
                .map_err(io::Error::from),
            Self::TimelinePoint { timeline, point } => {
                let raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
                if raw < 0 {
                    return Err(io::Error::last_os_error());
                }
                let eventfd = unsafe { OwnedFd::from_raw_fd(raw) };
                timeline.drm().kms().syncobj_eventfd(
                    timeline.handle(),
                    *point,
                    eventfd.as_fd(),
                    0,
                )?;
                Ok(Some(AcquireWaitFd::Eventfd(eventfd)))
            }
        }
    }

    pub(crate) fn export_sync_file(&self) -> io::Result<OwnedFd> {
        match self {
            Self::None => Err(io::Error::new(io::ErrorKind::InvalidInput, "no acquire sync")),
            Self::SyncFile(fd) => dup(fd.as_fd()).map_err(io::Error::from),
            Self::TimelinePoint { timeline, point } => {
                export_timeline_point_sync_file(timeline.drm(), timeline.handle(), *point)
            }
        }
    }
}

impl ReleasePoint {
    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    pub fn signal(&self) {
        match self {
            Self::None => {}
            Self::TimelinePoint { timeline, point } => {
                if let Err(error) = timeline
                    .drm()
                    .kms()
                    .syncobj_timeline_signal(&[timeline.handle()], &[*point])
                {
                    log::warn!(
                        "failed to signal release timeline point handle={:?} point={}: {:?}",
                        timeline.handle(),
                        point,
                        error
                    );
                } else {
                    log::debug!(
                        "signaled release timeline point handle={:?} point={}",
                        timeline.handle(),
                        point
                    );
                }
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct BufferReleaseQueue {
    pending: Rc<std::cell::RefCell<Vec<DeferredRelease>>>,
}

impl BufferReleaseQueue {
    pub fn push(&self, release: DeferredRelease) {
        self.pending.borrow_mut().push(release);
    }

    pub fn drain_into(&self, dispatcher: &mut Dispatcher) {
        let releases = std::mem::take(&mut *self.pending.borrow_mut());
        for release in releases {
            release.dispatch_client_events(dispatcher);
        }
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.pending.borrow().is_empty()
    }
}

#[derive(Debug)]
struct BufferReleaseInner {
    buffer: Resolved<WlBufferId>,
    release: ReleasePoint,
    release_callbacks: Vec<Resolved<crate::protocol_generated::WlCallbackId>>,
    queue: BufferReleaseQueue,
}

impl Drop for BufferReleaseInner {
    fn drop(&mut self) {
        // Explicit-sync timeline signal runs immediately on drop (even during
        // teardown/unplug), before client Wayland release events are queued.
        self.release.signal();
        let release_callbacks = std::mem::take(&mut self.release_callbacks);
        self.queue.push(DeferredRelease {
            buffer: self.buffer,
            release: ReleasePoint::None,
            release_callbacks,
        });
    }
}

#[derive(Clone, Debug)]
pub struct BufferReleaseToken(Rc<BufferReleaseInner>);

impl BufferReleaseToken {
    pub fn new(
        buffer: Resolved<WlBufferId>,
        release: ReleasePoint,
        release_callbacks: Vec<Resolved<crate::protocol_generated::WlCallbackId>>,
        queue: BufferReleaseQueue,
    ) -> Self {
        Self(Rc::new(BufferReleaseInner { buffer, release, release_callbacks, queue }))
    }

    #[cfg(test)]
    pub fn strong_count(&self) -> usize {
        Rc::strong_count(&self.0)
    }
}

impl DeferredRelease {
    pub fn from_candidate(candidate: RetiredBufferCandidate) -> Self {
        Self {
            buffer: candidate.buffer,
            release: candidate.sync.release,
            release_callbacks: candidate.release_callbacks,
        }
    }

    pub fn dispatch_client_events(self, dispatcher: &mut Dispatcher) {
        // A destroyed buffer is already gone. ReleaseBuffer skips a stale handle,
        // so a reused wayland id does not receive this buffer's release.
        dispatcher.dispatch_to(
            self.buffer.client_id(),
            crate::clients::ClientAction::ReleaseBuffer { buffer: self.buffer },
        );
        if !self.release_callbacks.is_empty() {
            dispatcher.dispatch_to(
                self.buffer.client_id(),
                crate::clients::ClientAction::CompleteBufferReleaseCallbacks {
                    callbacks: self.release_callbacks,
                },
            );
        }
    }

    pub fn resolve(self, _state: &mut State, dispatcher: &mut Dispatcher) {
        self.release.signal();
        self.dispatch_client_events(dispatcher);
    }
}

/// Export one timeline point from the render/allocator device. KMS consumes the
/// resulting sync file through `IN_FENCE_FD` and never receives this syncobj handle.
fn export_timeline_point_sync_file(
    drm: &DrmFd,
    handle: SyncobjId,
    point: u64,
) -> io::Result<OwnedFd> {
    let tmp = drm.kms().create_syncobj(false)?;
    let result = (|| {
        drm.kms()
            .syncobj_timeline_transfer(tmp, 0, handle, point, 0)?;
        drm.kms()
            .syncobj_to_fd(tmp, SyncobjHandleFlags::EXPORT_SYNC_FILE)
    })();
    if let Err(error) = drm.kms().destroy_syncobj(tmp) {
        log::warn!("failed to destroy temporary syncobj {:?}: {:?}", tmp, error);
    }
    result
}

fn poll_fd_ready(fd: std::os::fd::BorrowedFd<'_>, timeout_ms: i32) -> bool {
    let mut pfd = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    ready > 0 && (pfd.revents & libc::POLLIN) != 0
}

pub(crate) const SYNC_FILE_CPU_WAIT_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(2);

/// Last-resort correctness fallback when the renderer cannot wait on the native fence.
pub(crate) fn wait_sync_file_cpu(fd: std::os::fd::BorrowedFd<'_>) -> io::Result<()> {
    wait_sync_file_cpu_timeout(fd, SYNC_FILE_CPU_WAIT_TIMEOUT)
}

pub(crate) fn wait_sync_file_cpu_timeout(
    fd: std::os::fd::BorrowedFd<'_>,
    timeout: std::time::Duration,
) -> io::Result<()> {
    let now = std::time::Instant::now();
    let deadline = now.checked_add(timeout).unwrap_or(now);
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let timeout_ms: i32 = if remaining.is_zero() {
            0
        } else {
            let millis = remaining.as_millis().min(i32::MAX as u128) as i32;
            millis.max(1)
        };
        let mut pfd = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if ready == 0 {
            if std::time::Instant::now() >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "sync file wait timed out"));
            }
            continue;
        }
        if (pfd.revents & libc::POLLNVAL) != 0 {
            return Err(io::Error::from_raw_os_error(libc::EBADF));
        }
        // An errored fence reports POLLERR/POLLHUP: it is signaled and will never set POLLIN.
        if (pfd.revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP)) != 0 {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "sync file wait timed out"));
        }
    }
}

model_instance_id!(pub AcquireReadyWaiterId => AcquireReadyWaiter);

fn next_waiter_id() -> AcquireReadyWaiterId {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    AcquireReadyWaiterId::from(NEXT_ID.fetch_add(1, Ordering::Relaxed))
}

pub fn fresh_waiter_id() -> AcquireReadyWaiterId {
    next_waiter_id()
}

pub struct AcquireReadyWaiter {
    waiter_id: AcquireReadyWaiterId,
    surface: Resolved<WlSurfaceId>,
    wait_fd: AcquireWaitFd,
    /// The pending read (eventfd) or poll (sync file).
    op_id: Option<RingId>,
}

#[derive(Debug)]
pub enum AcquireReadyWaiterAction {
    Start,
    Ready,
    Failed,
    Stop,
}

impl ModelAction for AcquireReadyWaiterAction {}

impl Model for AcquireReadyWaiter {
    type State = State;
    type Action = AcquireReadyWaiterAction;

    const START: Option<Self::Action> = Some(Self::Action::Start);
    const STOP: Option<Self::Action> = Some(Self::Action::Stop);

    fn process(
        &mut self,
        _state: &mut State,
        action: Self::Action,
        dispatcher: &mut Dispatcher,
    ) -> std::result::Result<(), crate::runner::ModelFailure> {
        match action {
            AcquireReadyWaiterAction::Start => {
                let op_id = RingId::fresh();
                self.op_id = Some(op_id);
                match &self.wait_fd {
                    AcquireWaitFd::Eventfd(fd) => dispatcher.dispatch(IoUringAction::Read {
                        id: Some(op_id),
                        fd: fd.as_raw_fd(),
                        offset: 0,
                        length: std::mem::size_of::<u64>(),
                        dispatch_to: Redispatcher::to_instance(
                            self.waiter_id,
                            |result| match result {
                                Ok(_) => AcquireReadyWaiterAction::Ready,
                                Err(error) => {
                                    log::warn!("surface acquire waiter read failed: {:?}", error);
                                    AcquireReadyWaiterAction::Failed
                                }
                            },
                        ),
                    }),
                    AcquireWaitFd::SyncFile(fd) => dispatcher.dispatch(IoUringAction::Poll {
                        id: Some(op_id),
                        fd: fd.as_raw_fd(),
                        dispatch_to: Redispatcher::to_instance(
                            self.waiter_id,
                            |result: io::Result<crate::io_uring::ring::PollCompleted>| match result
                            {
                                Ok(_) => AcquireReadyWaiterAction::Ready,
                                Err(error) => {
                                    log::warn!("surface acquire waiter poll failed: {:?}", error);
                                    AcquireReadyWaiterAction::Failed
                                }
                            },
                        ),
                    }),
                }
            }
            AcquireReadyWaiterAction::Ready => {
                // A poll is multishot: remove it. A read has already completed.
                if let (Some(op_id), AcquireWaitFd::SyncFile(_)) =
                    (self.op_id.take(), &self.wait_fd)
                {
                    dispatcher.dispatch(IoUringAction::PollRemove { target: op_id });
                }
                dispatcher.dispatch_to(
                    self.surface.client_id(),
                    crate::clients::ClientAction::AcquireWaitDone {
                        surface: self.surface,
                        waiter_id: self.waiter_id,
                        failed: false,
                    },
                );
                dispatcher.stop_model(self.waiter_id);
            }
            AcquireReadyWaiterAction::Failed => {
                self.op_id = None;
                dispatcher.dispatch_to(
                    self.surface.client_id(),
                    crate::clients::ClientAction::AcquireWaitDone {
                        surface: self.surface,
                        waiter_id: self.waiter_id,
                        failed: true,
                    },
                );
                dispatcher.stop_model(self.waiter_id);
            }
            AcquireReadyWaiterAction::Stop => {
                if let Some(op_id) = self.op_id.take() {
                    match self.wait_fd {
                        AcquireWaitFd::Eventfd(_) => {
                            dispatcher.dispatch(IoUringAction::Cancel { target: op_id })
                        }
                        AcquireWaitFd::SyncFile(_) => {
                            dispatcher.dispatch(IoUringAction::PollRemove { target: op_id })
                        }
                    }
                }
            }
        }

        Ok(())
    }
}

impl AcquireReadyWaiter {
    pub fn new(
        waiter_id: AcquireReadyWaiterId,
        surface: Resolved<WlSurfaceId>,
        wait_fd: AcquireWaitFd,
    ) -> Self {
        Self { waiter_id, surface, wait_fd, op_id: None }
    }
}

pub fn resolve_unused_candidate_immediately(
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    candidate: RetiredBufferCandidate,
) {
    candidate.sync.release.signal();
    let callbacks = candidate.release_callbacks;
    let client_id = candidate.buffer.client_id();
    if let Some(buffer) = candidate.buffer.try_ref_mut(state) {
        buffer.send_release(dispatcher);
    }
    if !callbacks.is_empty() {
        dispatcher.dispatch_to(
            client_id,
            crate::clients::ClientAction::CompleteBufferReleaseCallbacks { callbacks },
        );
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::FromRawFd;

    use {
        super::*,
        crate::{
            clients::{ClientAction, ClientId},
            runner::Model,
            state::ObjectId,
            test_support::state_for_tests,
        },
    };

    fn pipe_read_end() -> (OwnedFd, OwnedFd) {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    fn surface() -> Resolved<WlSurfaceId> {
        Resolved::new(ClientId::from_raw(3), WlSurfaceId::from(7), ObjectId::from(7usize))
    }

    #[test]
    fn a_sync_file_waiter_polls_and_removes_its_poll() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let (read, _write) = pipe_read_end();
        let id = AcquireReadyWaiterId::from(5u64);
        let mut waiter = AcquireReadyWaiter::new(id, surface(), AcquireWaitFd::SyncFile(read));
        waiter
            .process(&mut state, AcquireReadyWaiterAction::Start, &mut d)
            .unwrap();
        assert!(
            d.test_has_queued_action::<IoUringAction>(|a| matches!(a, IoUringAction::Poll { .. }))
        );
        waiter
            .process(&mut state, AcquireReadyWaiterAction::Ready, &mut d)
            .unwrap();
        assert!(d.test_has_queued_action::<IoUringAction>(|a| {
            matches!(a, IoUringAction::PollRemove { .. })
        }));
        assert!(d.test_has_queued_action_for::<ClientAction, _>(ClientId::from_raw(3), |a| {
            matches!(a, ClientAction::AcquireWaitDone { failed: false, .. })
        }));
    }

    #[test]
    fn a_stopped_sync_file_waiter_removes_its_poll() {
        let mut state = state_for_tests();
        let mut d = Dispatcher::default();
        let (read, _write) = pipe_read_end();
        let id = AcquireReadyWaiterId::from(6u64);
        let mut waiter = AcquireReadyWaiter::new(id, surface(), AcquireWaitFd::SyncFile(read));
        waiter
            .process(&mut state, AcquireReadyWaiterAction::Start, &mut d)
            .unwrap();
        waiter
            .process(&mut state, AcquireReadyWaiterAction::Stop, &mut d)
            .unwrap();
        assert!(d.test_has_queued_action::<IoUringAction>(|a| {
            matches!(a, IoUringAction::PollRemove { .. })
        }));
    }

    #[test]
    fn wait_sync_file_cpu_timeout_returns_timed_out_on_unready_fd() {
        let (read, _write) = pipe_read_end();
        let err = wait_sync_file_cpu_timeout(read.as_fd(), std::time::Duration::from_millis(20))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn wait_sync_file_cpu_timeout_succeeds_immediately_when_ready() {
        let (read, write) = pipe_read_end();
        assert_eq!(nix::unistd::write(write.as_fd(), &[1u8]).unwrap(), 1);
        wait_sync_file_cpu_timeout(read.as_fd(), std::time::Duration::ZERO).unwrap();
    }

    #[test]
    fn wait_sync_file_cpu_timeout_succeeds_on_pollhup() {
        let (read, write) = pipe_read_end();
        drop(write);
        wait_sync_file_cpu_timeout(read.as_fd(), std::time::Duration::from_millis(20)).unwrap();
    }

    #[test]
    fn wait_sync_file_cpu_timeout_zero_on_unready_fd_times_out() {
        let (read, _write) = pipe_read_end();
        let err = wait_sync_file_cpu_timeout(read.as_fd(), std::time::Duration::ZERO).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn buffer_release_token_queues_release_only_when_last_clone_drops() {
        let client_id = ClientId::from_raw(3);
        let buffer = Resolved::new(client_id, WlBufferId::from(11), ObjectId::from(11usize));
        let callback = Resolved::new(
            client_id,
            crate::protocol_generated::WlCallbackId::from(12),
            ObjectId::from(12usize),
        );
        let queue = BufferReleaseQueue::default();

        let surface_token =
            BufferReleaseToken::new(buffer, ReleasePoint::None, vec![callback], queue.clone());
        let output_a_token = surface_token.clone();
        let output_b_token = surface_token.clone();
        assert_eq!(surface_token.strong_count(), 3);
        assert!(queue.is_empty());

        drop(surface_token);
        assert!(queue.is_empty());
        assert_eq!(output_a_token.strong_count(), 2);

        drop(output_a_token);
        assert!(queue.is_empty());
        assert_eq!(output_b_token.strong_count(), 1);

        drop(output_b_token);
        assert!(!queue.is_empty());

        let mut d = Dispatcher::default();
        queue.drain_into(&mut d);
        assert!(queue.is_empty());

        let actions = d.test_take_queued_actions::<ClientAction>();
        assert_eq!(actions.len(), 2);
        assert!(matches!(
            actions[0],
            ClientAction::ReleaseBuffer { buffer: b } if b == buffer
        ));
        assert!(matches!(
            &actions[1],
            ClientAction::CompleteBufferReleaseCallbacks { callbacks } if callbacks == &[callback]
        ));
    }
}
