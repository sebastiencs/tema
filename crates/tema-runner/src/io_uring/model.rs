use std::{
    collections::VecDeque,
    io::ErrorKind::UnexpectedEof,
    marker::PhantomData,
    ops::Range,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    rc::Rc,
};

use log::error;

use crate::{
    io_uring::ring::{Operation, PollCompleted, SendmsgData},
    runner::{Dispatcher, Model, ModelAction, Redispatcher, RunnerState},
};

use super::ring::{
    AcceptCompleted, Completed, IoUring, PendingOps, ReadOrWrite, ReadWriteCompleted,
    RecvmsgCompleted, RecvmsgData, RingId, SendmsgCompleted, Submit,
};
pub use super::types::empty_msghdr;

pub enum IoUringAction {
    Completion,
    WaitForCompletion,
    Read {
        id: Option<RingId>,
        fd: RawFd,
        offset: usize,
        length: usize,
        dispatch_to: Redispatcher<std::io::Result<ReadWriteCompleted>>,
    },
    ReadSome {
        id: Option<RingId>,
        fd: RawFd,
        offset: usize,
        length: usize,
        dispatch_to: Redispatcher<std::io::Result<ReadWriteCompleted>>,
    },
    Recvmsg {
        id: Option<RingId>,
        fd: RawFd,
        dispatch_to: Redispatcher<std::io::Result<RecvmsgCompleted>>,
    },
    Cancel {
        target: RingId,
    },
    Poll {
        id: Option<RingId>,
        fd: RawFd,
        dispatch_to: Redispatcher<std::io::Result<PollCompleted>>,
    },
    /// One-shot `POLLOUT` readiness notification (not multishot).
    PollOut {
        id: Option<RingId>,
        fd: RawFd,
        dispatch_to: Redispatcher<std::io::Result<PollCompleted>>,
    },
    PollRemove {
        target: RingId,
    },
    Write {
        id: Option<RingId>,
        fd: RawFd,
        offset: usize,
        buffer: Box<[u8]>,
        dispatch_to: Redispatcher<std::io::Result<ReadWriteCompleted>>,
    },
    Sendmsg {
        id: Option<RingId>,
        fd: RawFd,
        buffer: Box<[u8]>,
        fds: Vec<Rc<OwnedFd>>,
        dispatch_to: Redispatcher<std::io::Result<SendmsgCompleted>>,
    },
    Accept {
        id: Option<RingId>,
        fd: RawFd,
        dispatch_to: Redispatcher<std::io::Result<AcceptCompleted>>,
    },
    /// Cancel outstanding operations and consume their completions.
    /// Callbacks are not run, so a late completion cannot reach a removed model.
    Drain,
}

impl std::fmt::Debug for IoUringAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Completion => write!(f, "Completion"),
            Self::WaitForCompletion => write!(f, "WaitForCompletion"),
            Self::Read { id, fd, offset, length, dispatch_to } => f
                .debug_struct("Read")
                .field("id", id)
                .field("fd", fd)
                .field("offset", offset)
                .field("length", length)
                .field("dispatch_to", dispatch_to)
                .finish(),
            Self::ReadSome { id, fd, offset, length, dispatch_to } => f
                .debug_struct("ReadSome")
                .field("id", id)
                .field("fd", fd)
                .field("offset", offset)
                .field("length", length)
                .field("dispatch_to", dispatch_to)
                .finish(),
            Self::Recvmsg { id, fd, dispatch_to } => f
                .debug_struct("Recvmsg")
                .field("id", id)
                .field("fd", fd)
                .field("dispatch_to", dispatch_to)
                .finish(),
            Self::Cancel { target } => f.debug_struct("Cancel").field("target", target).finish(),
            Self::Poll { id, fd, dispatch_to } => f
                .debug_struct("Poll")
                .field("id", id)
                .field("fd", fd)
                .field("dispatch_to", dispatch_to)
                .finish(),
            Self::PollOut { id, fd, dispatch_to } => f
                .debug_struct("PollOut")
                .field("id", id)
                .field("fd", fd)
                .field("dispatch_to", dispatch_to)
                .finish(),
            Self::PollRemove { target } => f
                .debug_struct("PollRemove")
                .field("target", target)
                .finish(),
            Self::Write { id, fd, offset, buffer, dispatch_to } => f
                .debug_struct("Write")
                .field("id", id)
                .field("fd", fd)
                .field("offset", offset)
                .field("buffer_len", &buffer.len())
                .field("dispatch_to", dispatch_to)
                .finish(),
            Self::Sendmsg { id, fd, dispatch_to, buffer, fds } => f
                .debug_struct("Sendmsg")
                .field("id", id)
                .field("fd", fd)
                .field("buffer_len", &buffer.len())
                .field("fds", fds)
                .field("dispatch_to", dispatch_to)
                .finish(),
            Self::Accept { id, fd, dispatch_to } => f
                .debug_struct("Accept")
                .field("id", id)
                .field("fd", fd)
                .field("dispatch_to", dispatch_to)
                .finish(),
            Self::Drain => write!(f, "Drain"),
        }
    }
}

impl ModelAction for IoUringAction {}

/// Maximum number of idle `RecvmsgData` buffers retained for reuse.
const RECVMSG_POOL_CAP: usize = 16;
/// Control-message buffer length for `Recvmsg` (`SCM_MAX_FD` = 253 -> 1,032 B + credentials).
const RECVMSG_AUX_LEN: usize = 2 * 1024;
/// Buffer size pooled for hot-path `ReadSome` requests (DRM vblank & IPC connections).
const READ_SOME_POOL_LEN: usize = 4096;
/// Maximum number of idle 4 KiB `ReadSome` scratch buffers retained.
const READ_SOME_POOL_CAP: usize = 16;
/// Maximum number of idle `SendmsgData` headers retained.
const SENDMSG_POOL_CAP: usize = 16;

pub struct IoUringState<S: RunnerState> {
    ring: IoUring,
    /// Pushed to the sq
    pending: PendingOps,
    completed: VecDeque<Completed>,
    /// Operations that needs to be pushed to the sqe
    to_push: VecDeque<Operation>,
    /// Bounded freelist of reusable `RecvmsgData` allocations (34 KiB each).
    recvmsg_pool: Vec<Box<RecvmsgData>>,
    /// Bounded freelist of reusable 4 KiB `ReadSome` scratch buffers.
    read_some_pool: Vec<Box<[u8]>>,
    /// Bounded freelist of reusable `SendmsgData` headers (fds/buffers cleared on recycle).
    sendmsg_pool: Vec<Box<SendmsgData>>,
    /// New submissions are refused and completions are not redispatched.
    draining: bool,
    drained: bool,
    _state: PhantomData<fn() -> S>,
}

impl<S: RunnerState> IoUringState<S> {
    pub fn try_new() -> std::io::Result<Self> {
        Ok(IoUringState {
            ring: IoUring::new(256)?,
            pending: PendingOps::new(),
            completed: VecDeque::with_capacity(128),
            to_push: VecDeque::with_capacity(32),
            recvmsg_pool: Vec::new(),
            read_some_pool: Vec::new(),
            sendmsg_pool: Vec::new(),
            draining: false,
            drained: false,
            _state: PhantomData,
        })
    }
}

impl<S: RunnerState> Default for IoUringState<S> {
    fn default() -> Self {
        Self::try_new().expect("failed to create io_uring")
    }
}

impl<S: RunnerState> Model for IoUringState<S> {
    type State = S;
    type Action = IoUringAction;

    fn process(
        &mut self,
        _state: &mut S,
        action: IoUringAction,
        dispatcher: &mut Dispatcher<S>,
    ) -> std::result::Result<(), crate::runner::ModelFailure> {
        // log::trace!("action={:?}", action);
        if self.draining && !matches!(action, IoUringAction::Drain) {
            return Ok(());
        }
        match action {
            IoUringAction::Completion => {
                while let Some(completed) = self.completed.pop_front() {
                    self.process_completed(completed, dispatcher);
                }
            }
            IoUringAction::WaitForCompletion => {
                let mut completed = Some(self.ring.wait_pop().unwrap());
                while let Some(c) = completed {
                    self.completed.push_back(c);
                    completed = self.ring.pop();
                }
                if !self.completed.is_empty() {
                    dispatcher.dispatch(IoUringAction::Completion);
                }
            }
            IoUringAction::Read { id, fd, offset, length, dispatch_to } => {
                let id = id.unwrap_or_else(RingId::fresh);
                let buffer = Self::make_buffer(length);
                let kind = ReadOrWrite::Read;
                let nbytes_processed = 0;
                let neof = 0;
                self.push_op(Operation::ReadWrite {
                    id,
                    fd,
                    offset,
                    buffer,
                    dispatch_to,
                    kind,
                    nbytes_processed,
                    neof,
                });
            }
            IoUringAction::ReadSome { id, fd, offset, length, dispatch_to } => {
                let id = id.unwrap_or_else(RingId::fresh);
                let buffer = self.take_read_some_buffer(length);
                self.push_op(Operation::ReadSome { id, fd, offset, buffer, dispatch_to });
            }
            IoUringAction::Cancel { target } => {
                if self.pending.contains(target)
                    || self.to_push.iter().any(|op| op.id() == Some(target))
                {
                    self.pending.mark_ignored(target);
                }
                let id = self.next_id();
                self.push_op(Operation::Cancel { id, target });
            }
            IoUringAction::Write { id, fd, offset, buffer, dispatch_to } => {
                let id = id.unwrap_or_else(RingId::fresh);
                let kind = ReadOrWrite::Write;
                let nbytes_processed = 0;
                let neof = 0;
                self.push_op(Operation::ReadWrite {
                    fd,
                    offset,
                    buffer,
                    dispatch_to,
                    id,
                    kind,
                    nbytes_processed,
                    neof,
                });
            }
            IoUringAction::Recvmsg { id, fd, dispatch_to } => {
                let id = id.unwrap_or_else(RingId::fresh);
                let data = self.take_recvmsg_data();
                self.push_op(Operation::Recvmsg { id, fd, data, dispatch_to });
            }
            IoUringAction::Sendmsg { id, fd, buffer, fds, dispatch_to } => {
                let id = id.unwrap_or_else(RingId::fresh);
                // The kernel transfers a reference and leaves the sender's copy
                // open, so the references travel with the message: dropping them
                // once it is out closes a sole-owner fd — a clipboard pipe end
                // received with a `receive` request must not stay open or the
                // pasting client never sees EOF — and keeps a shared fd open,
                // like the keymap, whose owner holds another reference.
                let buffer_aux = write_fds(&fds);
                let data = self.take_sendmsg_data(buffer, buffer_aux, fds);
                self.push_op(Operation::Sendmsg { id, fd, data, dispatch_to });
            }
            IoUringAction::Accept { id, fd, dispatch_to } => {
                let id = id.unwrap_or_else(RingId::fresh);
                self.push_op(Operation::Accept { id, fd, dispatch_to });
            }
            IoUringAction::Poll { id, fd, dispatch_to } => {
                let id = id.unwrap_or_else(RingId::fresh);
                self.push_op(Operation::Poll { id, fd, dispatch_to });
            }
            IoUringAction::PollOut { id, fd, dispatch_to } => {
                let id = id.unwrap_or_else(RingId::fresh);
                self.push_op(Operation::PollOut { id, fd, dispatch_to });
            }
            IoUringAction::PollRemove { target } => {
                if self.pending.contains(target)
                    || self.to_push.iter().any(|op| op.id() == Some(target))
                {
                    self.pending.mark_ignored(target);
                }
                let id = self.next_id();
                self.push_op(Operation::PollRemove { id, target });
            }
            IoUringAction::Drain => self.drain(dispatcher),
        }

        Ok(())
    }
}

/// The most bytes one `Recvmsg` completion carries.
pub const RECVMSG_BUFFER_LEN: usize = 32 * 1024;

impl<S: RunnerState> IoUringState<S> {
    fn make_buffer(length: usize) -> Box<[u8]> {
        Box::<[u8]>::from(vec![0; length])
    }

    fn take_recvmsg_data(&mut self) -> Box<RecvmsgData> {
        let mut data = self.recvmsg_pool.pop().unwrap_or_else(|| {
            let buffer_read = vec![0; RECVMSG_BUFFER_LEN];
            let buffer_aux = vec![0; RECVMSG_AUX_LEN];
            Box::new(RecvmsgData {
                iovec: libc::iovec { iov_base: std::ptr::null_mut(), iov_len: 0 },
                msghdr: empty_msghdr(),
                buffer_aux,
                buffer_read,
            })
        });
        data.iovec = libc::iovec {
            iov_base: data.buffer_read.as_mut_ptr().cast(),
            iov_len: data.buffer_read.len(),
        };
        data.msghdr = empty_msghdr();
        data.msghdr.msg_iov = &raw mut data.iovec;
        data.msghdr.msg_iovlen = 1;
        data.msghdr.msg_control = data.buffer_aux.as_mut_ptr().cast();
        data.msghdr.msg_controllen = data.buffer_aux.len() as _;
        data
    }

    fn recycle_recvmsg_data(&mut self, data: Box<RecvmsgData>) {
        if self.recvmsg_pool.len() < RECVMSG_POOL_CAP {
            self.recvmsg_pool.push(data);
        }
    }

    fn take_read_some_buffer(&mut self, length: usize) -> Box<[u8]> {
        if length == READ_SOME_POOL_LEN {
            if let Some(buf) = self.read_some_pool.pop() {
                return buf;
            }
        }
        Self::make_buffer(length)
    }

    fn recycle_read_some_buffer(&mut self, buf: Box<[u8]>) {
        if buf.len() == READ_SOME_POOL_LEN && self.read_some_pool.len() < READ_SOME_POOL_CAP {
            self.read_some_pool.push(buf);
        }
    }

    fn take_sendmsg_data(
        &mut self,
        buffer: Box<[u8]>,
        buffer_aux: Box<[u8]>,
        fds: Vec<Rc<OwnedFd>>,
    ) -> Box<SendmsgData> {
        let mut data = self.sendmsg_pool.pop().unwrap_or_else(|| {
            Box::new(SendmsgData {
                iovec: libc::iovec { iov_base: std::ptr::null_mut(), iov_len: 0 },
                msghdr: empty_msghdr(),
                buffer_aux: Box::new([]),
                buffer: Box::new([]),
                fds: Vec::new(),
            })
        });
        data.buffer = buffer;
        data.buffer_aux = buffer_aux;
        data.fds = fds;
        data.iovec = libc::iovec {
            iov_base: data.buffer.as_ptr() as *mut _,
            iov_len: data.buffer.len(),
        };
        data.msghdr = empty_msghdr();
        data.msghdr.msg_iov = &raw mut data.iovec;
        data.msghdr.msg_iovlen = 1;
        if !data.buffer_aux.is_empty() {
            data.msghdr.msg_control = data.buffer_aux.as_ptr() as *mut _;
            data.msghdr.msg_controllen = data.buffer_aux.len() as _;
        }
        data
    }

    fn recycle_sendmsg_data(&mut self, mut data: Box<SendmsgData>) {
        // Release fds, Vec capacity, and payload/control buffers immediately so
        // pipe EOFs and large outgoing payloads are never retained in the pool.
        data.fds = Vec::new();
        data.buffer = Box::new([]);
        data.buffer_aux = Box::new([]);
        data.iovec = libc::iovec { iov_base: std::ptr::null_mut(), iov_len: 0 };
        data.msghdr = empty_msghdr();
        if self.sendmsg_pool.len() < SENDMSG_POOL_CAP {
            self.sendmsg_pool.push(data);
        }
    }

    fn next_id(&mut self) -> RingId {
        RingId::fresh()
    }

    fn push_op(&mut self, op: Operation) {
        self.to_push.push_back(op);
        self.ring
            .push_entries(|| self.to_push.pop_front(), &mut self.pending);
    }

    /// Stop accepting work, cancel what is already submitted, and consume every
    /// completion. Callbacks are not run.
    fn drain(&mut self, dispatcher: &mut Dispatcher<S>) {
        if self.drained {
            return;
        }
        self.draining = true;
        for op in self.to_push.drain(..) {
            if let Some(id) = op.id() {
                id.release();
            }
        }
        if let Err(error) = self.ring.submit(Submit::All) {
            log::warn!("io_uring submit before cancel failed: {error}");
        }
        self.harvest(dispatcher);

        for target in self.pending.cancellable_ids() {
            self.pending.mark_ignored(target);
            let id = RingId::fresh();
            self.push_op(Operation::Cancel { id, target });
        }
        // Also cancel any in-flight kernel SQEs that raced with completion or re-arm.
        self.push_op(Operation::CancelAll { id: RingId::fresh() });

        const DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);
        let deadline = std::time::Instant::now() + DRAIN_TIMEOUT;
        let mut spins = 0;
        loop {
            self.ring
                .push_entries(|| self.to_push.pop_front(), &mut self.pending);
            if let Err(error) = self.ring.submit(Submit::All) {
                log::warn!("io_uring drain submit failed: {error}");
                break;
            }
            self.harvest(dispatcher);
            if self.pending.is_empty()
                && self.to_push.is_empty()
                && self.ring.sq_pending() == 0
                && self.ring.cq_pending() == 0
                && !self.ring.sq_has_taskrun()
            {
                break;
            }
            spins += 1;
            if spins > 10_000 {
                log::warn!(
                    "io_uring drain stopped with {} operations still pending",
                    self.pending.len()
                );
                break;
            }
            if self.ring.sq_has_taskrun() {
                continue;
            }
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                log::warn!(
                    "io_uring drain timed out after {:?} with {} operations still pending",
                    DRAIN_TIMEOUT,
                    self.pending.len()
                );
                break;
            };
            match self.ring.wait_pop_timeout(remaining) {
                Ok(Some(completed)) => {
                    self.completed.push_back(completed);
                    while let Some(extra) = self.ring.pop() {
                        self.completed.push_back(extra);
                    }
                }
                Ok(None) => {
                    self.harvest(dispatcher);
                    if !self.pending.is_empty() {
                        log::warn!(
                            "io_uring drain timed out after {:?} with {} operations still pending",
                            DRAIN_TIMEOUT,
                            self.pending.len()
                        );
                    }
                    break;
                }
                Err(error) => {
                    log::warn!("io_uring drain wait failed: {error}");
                    break;
                }
            }
        }
        for op in self.to_push.drain(..) {
            if let Some(id) = op.id() {
                id.release();
            }
        }
        self.pending.clear_and_release();
        self.recvmsg_pool.clear();
        self.read_some_pool.clear();
        self.sendmsg_pool.clear();
        self.drained = true;
    }

    fn harvest(&mut self, dispatcher: &mut Dispatcher<S>) {
        while let Some(completed) = self.ring.pop() {
            self.completed.push_back(completed);
        }
        while let Some(completed) = self.completed.pop_front() {
            self.process_completed(completed, dispatcher);
        }
    }

    #[cfg(test)]
    fn raw_fd(&self) -> RawFd {
        self.ring.raw_fd()
    }

    fn is_eof(nbytes: usize, neof: &mut u8) -> bool {
        // Try twice
        // https://github.com/facebook/rocksdb/pull/6441#issuecomment-589843435
        // EOF reached when `neof` == 2
        if nbytes == 0 {
            *neof += 1;
            return *neof == 2;
        }
        false
    }

    fn process_completed(&mut self, completed: Completed, dispatcher: &mut Dispatcher<S>) {
        let Completed { id, result } = completed;
        let Some((op, was_ignored)) = self.pending.remove(id) else {
            self.pending.clear_ignored_if_absent(id);
            return;
        };

        // A cancelled or late completion must not call back into a model that
        // shutdown has already stopped.
        if self.draining || was_ignored {
            match op {
                Operation::Accept { .. } => {
                    if result >= 0 {
                        // Nobody will adopt this connection; close it instead of leaking it.
                        drop(unsafe { OwnedFd::from_raw_fd(result) });
                    }
                }
                Operation::Recvmsg { data, .. } => {
                    if result >= 0 {
                        // Close any received SCM_RIGHTS fds instead of leaking them.
                        drop(read_fds(&data.buffer_aux[..data.msghdr.msg_controllen as usize]));
                    }
                    if !self.draining {
                        self.recycle_recvmsg_data(data);
                    }
                }
                Operation::ReadSome { buffer, .. } => {
                    if !self.draining {
                        self.recycle_read_some_buffer(buffer);
                    }
                }
                Operation::Sendmsg { data, .. } => {
                    if !self.draining {
                        self.recycle_sendmsg_data(data);
                    }
                }
                _ => {}
            }
            id.release();
            return;
        }

        if result < 0 {
            let io_err = || std::io::Error::from_raw_os_error(-result);
            match op {
                Operation::Cancel { target, .. } => {
                    self.pending.clear_ignored_if_absent(target);
                    if result != -libc::ENOENT && result != -libc::EALREADY {
                        error!(
                            "io_uring async cancel failed target={:?} error_code={:?}",
                            target, result
                        );
                    }
                }
                Operation::CancelAll { .. } => {}
                Operation::PollRemove { target, .. } => {
                    self.pending.clear_ignored_if_absent(target);
                    if result != -libc::ENOENT && result != -libc::EALREADY {
                        error!(
                            "io_uring poll remove failed target={:?} error_code={:?}",
                            target, result
                        );
                    }
                }
                Operation::ReadSome { buffer, dispatch_to, .. } => {
                    self.recycle_read_some_buffer(buffer);
                    dispatcher.redispatch_to(dispatch_to, Err(io_err()));
                }
                Operation::ReadWrite { dispatch_to, .. } => {
                    dispatcher.redispatch_to(dispatch_to, Err(io_err()));
                }
                Operation::Recvmsg { data, dispatch_to, .. } => {
                    self.recycle_recvmsg_data(data);
                    dispatcher.redispatch_to(dispatch_to, Err(io_err()));
                }
                Operation::Sendmsg { fd, data, dispatch_to, .. } => {
                    self.recycle_sendmsg_data(data);
                    error!("io_uring sendmsg failed fd={fd} error_code={result:?}");
                    dispatcher.redispatch_to(dispatch_to, Err(io_err()));
                }
                Operation::Accept { dispatch_to, .. } => {
                    dispatcher.redispatch_to(dispatch_to, Err(io_err()));
                }
                Operation::Poll { dispatch_to, .. } => {
                    dispatcher.redispatch_to(dispatch_to, Err(io_err()));
                }
                Operation::PollOut { dispatch_to, .. } => {
                    dispatcher.redispatch_to(dispatch_to, Err(io_err()));
                }
                Operation::NoOp => {
                    error!("io_uring NoOp failed error_code={result:?}");
                }
            }
            id.release();
            return;
        }
        // log::trace!("result={} completed={:?}", result, op);
        match op {
            Operation::NoOp => {}
            Operation::Cancel { target, .. } => {
                self.pending.clear_ignored_if_absent(target);
            }
            Operation::CancelAll { .. } => {}
            Operation::PollRemove { target, .. } => {
                self.pending.clear_ignored_if_absent(target);
            }
            Operation::Poll { id, fd, dispatch_to: to } => {
                let dispatch_to = to.clone();
                self.pending
                    .insert(id, Operation::Poll { id, fd, dispatch_to });
                dispatcher.redispatch_to(to, Ok(PollCompleted {}));
                return;
            }
            Operation::PollOut { dispatch_to: to, .. } => {
                dispatcher.redispatch_to(to, Ok(PollCompleted {}));
            }
            Operation::Recvmsg { id: _, fd, data, dispatch_to: to } => {
                let nbytes = result as usize;
                let buffer = Box::from(&data.buffer_read[..nbytes]);
                let fds = read_fds(&data.buffer_aux[..data.msghdr.msg_controllen as usize])
                    .unwrap_or_default();
                self.recycle_recvmsg_data(data);
                dispatcher.redispatch_to(to, Ok(RecvmsgCompleted { fd, buffer, fds }));
            }
            Operation::ReadSome { id: _, fd, offset, buffer, dispatch_to: to } => {
                let nbytes = result as usize;
                if nbytes == 0 {
                    self.recycle_read_some_buffer(buffer);
                    id.release();
                    dispatcher.redispatch_to(to, Err(UnexpectedEof.into()));
                    return;
                }
                let out = Box::from(&buffer[..nbytes]);
                self.recycle_read_some_buffer(buffer);
                dispatcher.redispatch_to(to, Ok(ReadWriteCompleted { fd, offset, buffer: out }));
            }
            Operation::Sendmsg { id, fd, mut data, dispatch_to: to } => {
                let nbytes = result as usize;
                let expected = data.iovec.iov_len;
                if nbytes >= expected {
                    self.recycle_sendmsg_data(data);
                    dispatcher.redispatch_to(to, Ok(SendmsgCompleted { fd }));
                } else if nbytes == 0 {
                    self.recycle_sendmsg_data(data);
                    id.release();
                    dispatcher.redispatch_to(
                        to,
                        Err(std::io::Error::from(std::io::ErrorKind::WriteZero)),
                    );
                    return;
                } else {
                    data.iovec.iov_base = unsafe { data.iovec.iov_base.byte_add(nbytes) };
                    data.iovec.iov_len -= nbytes;
                    data.msghdr.msg_iov = &raw mut data.iovec;
                    data.msghdr.msg_control = std::ptr::null_mut();
                    data.msghdr.msg_controllen = 0;
                    data.fds.clear();
                    self.push_op(Operation::Sendmsg { id, fd, data, dispatch_to: to });
                    return;
                }
            }
            Operation::Accept { id: _, fd, dispatch_to: to } => {
                let new_client: RawFd = result;
                dispatcher.redispatch_to(to, Ok(AcceptCompleted { new_client, fd }));
            }
            Operation::ReadWrite {
                id,
                buffer,
                fd,
                mut nbytes_processed,
                offset,
                mut neof,
                kind,
                dispatch_to: to,
            } => {
                // Number of bytes read/writen in this call
                let nbytes = result as usize;
                nbytes_processed += nbytes;
                if nbytes_processed == buffer.len() {
                    id.release();
                    dispatcher.redispatch_to(to, Ok(ReadWriteCompleted { fd, offset, buffer }));
                    return;
                }
                // Handle partial read/write
                assert!(nbytes_processed < buffer.len());
                if Self::is_eof(nbytes, &mut neof) {
                    id.release();
                    dispatcher.redispatch_to(to, Err(UnexpectedEof.into()));
                    return;
                }
                self.push_op(Operation::ReadWrite {
                    id,
                    fd,
                    offset,
                    kind,
                    nbytes_processed,
                    neof,
                    buffer,
                    dispatch_to: to,
                });
                return;
            }
        }
        id.release();
    }
}

impl<S: RunnerState> Drop for IoUringState<S> {
    fn drop(&mut self) {
        if !self.drained {
            let mut dispatcher = Dispatcher::<S>::default();
            self.drain(&mut dispatcher);
        }
    }
}

const CMSG_HEADER_LENGTH: usize = 16;

fn align(size: usize) -> usize {
    size.next_multiple_of(std::mem::size_of::<usize>())
}

#[derive(Debug, Clone, Copy)]
struct KernelCmsgHdr {
    cmsg_len: usize,
    cmsg_level: i32,
    cmsg_type: i32,
}

pub fn write_fds(fds: &[impl AsRawFd]) -> Box<[u8]> {
    if fds.is_empty() {
        return Box::new([]);
    }

    // `cmsg_len` counts the header plus the fd array exactly, because the kernel
    // derives the number of file descriptors from it: one 4-byte int per fd.
    // Padding it up to the alignment would transfer the padding as a bogus fd 0,
    // shifting every later fd argument on the client: the keymap would take the
    // right fd, and the next fd event (a clipboard send) would take the stale
    // leftover.
    let data_len = fds.len() * std::mem::size_of::<RawFd>();
    let header = KernelCmsgHdr {
        cmsg_len: CMSG_HEADER_LENGTH + data_len,
        cmsg_level: libc::SOL_SOCKET,
        cmsg_type: libc::SCM_RIGHTS,
    };
    let mut bytes = Vec::with_capacity(align(header.cmsg_len));

    // Write kernel cmsghdr (on 64-bit Linux, cmsg_len is always 8-byte size_t regardless of glibc vs musl).
    bytes.extend(header.cmsg_len.to_ne_bytes());
    bytes.extend(header.cmsg_level.to_ne_bytes());
    bytes.extend(header.cmsg_type.to_ne_bytes());
    // write fds
    bytes.extend(
        fds.iter()
            .map(|fd| fd.as_raw_fd())
            .flat_map(i32::to_ne_bytes),
    );
    // Pad the control buffer to the alignment. The kernel stops at cmsg_len.
    bytes.extend(std::iter::repeat(0).take(align(header.cmsg_len) - bytes.len()));

    bytes.into_boxed_slice()
}

fn read_fds(mut data: &[u8]) -> std::io::Result<Vec<OwnedFd>> {
    let mut fds = Vec::default();

    while !data.is_empty() {
        let (header, msg_data) = read_cmsg(data)?;
        data = &data[align(header.cmsg_len)..];

        if header.cmsg_type != libc::SCM_RIGHTS {
            continue;
        }

        for raw in msg_data
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(i32::from_ne_bytes)
        {
            if fds.capacity() == 0 {
                fds.reserve(8); // avoid reallocations
            }
            fds.push(unsafe { OwnedFd::from_raw_fd(raw) });
        }
    }

    Ok(fds)
}

fn read_cmsg(data: &[u8]) -> std::io::Result<(KernelCmsgHdr, &[u8])> {
    use std::io::ErrorKind::InvalidData;

    static_assertions::assert_eq_size!(usize, libc::size_t);
    static_assertions::assert_eq_size!(i32, libc::c_int);

    let read_n = |range: Range<usize>| -> std::io::Result<&[u8]> {
        data.get(range).ok_or_else(|| InvalidData.into())
    };
    if data.len() < CMSG_HEADER_LENGTH {
        return Err(InvalidData.into());
    }
    let header = KernelCmsgHdr {
        cmsg_len: usize::from_ne_bytes(read_n(0..8)?.try_into().unwrap()),
        cmsg_level: i32::from_ne_bytes(read_n(8..12)?.try_into().unwrap()),
        cmsg_type: i32::from_ne_bytes(read_n(12..16)?.try_into().unwrap()),
    };
    if header.cmsg_len < CMSG_HEADER_LENGTH {
        return Err(InvalidData.into());
    }
    let msg = read_n(CMSG_HEADER_LENGTH..header.cmsg_len)?;

    Ok((header, msg))
}

#[cfg(test)]
struct DummyState;

#[cfg(test)]
impl RunnerState for DummyState {
    type Shutdown = crate::runner::DefaultShutdown;
}

#[cfg(test)]
mod drain_tests {
    use std::{
        cell::Cell,
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
        rc::Rc,
    };

    use crate::runner::{AnyAction, Model, Redispatcher};

    use super::*;

    fn pipe() -> (OwnedFd, OwnedFd) {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        (read, write)
    }

    fn poll_action(fd: RawFd, hit: Rc<Cell<bool>>) -> IoUringAction {
        IoUringAction::Poll {
            id: None,
            fd,
            dispatch_to: Redispatcher::to_any(move |_| {
                hit.set(true);
                AnyAction::from(IoUringAction::Completion)
            }),
        }
    }

    fn fill_pipe(write: &OwnedFd) {
        let flags = unsafe { libc::fcntl(write.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe { libc::fcntl(write.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        let chunk = [0u8; 4096];
        loop {
            let written =
                unsafe { libc::write(write.as_raw_fd(), chunk.as_ptr().cast(), chunk.len()) };
            if written < 0 {
                let error = std::io::Error::last_os_error();
                assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
                break;
            }
        }
        assert_eq!(unsafe { libc::fcntl(write.as_raw_fd(), libc::F_SETFL, flags) }, 0);
    }

    #[test]
    fn cancel_drops_a_blocked_write_completion() {
        let Ok(mut ring) = IoUringState::<DummyState>::try_new() else {
            return;
        };
        let (read, write) = pipe();
        fill_pipe(&write);
        let hit = Rc::new(Cell::new(false));
        let id = RingId::fresh();
        let mut state = DummyState;
        let mut dispatcher = Dispatcher::<DummyState>::default();
        let callback = hit.clone();
        ring.process(
            &mut state,
            IoUringAction::Write {
                id: Some(id),
                fd: write.as_raw_fd(),
                offset: 0,
                buffer: vec![1u8; 4096].into_boxed_slice(),
                dispatch_to: Redispatcher::to_any(move |_| {
                    callback.set(true);
                    AnyAction::from(IoUringAction::Completion)
                }),
            },
            &mut dispatcher,
        )
        .unwrap();
        ring.ring.submit(Submit::All).unwrap();
        ring.process(&mut state, IoUringAction::Cancel { target: id }, &mut dispatcher)
            .unwrap();
        ring.ring.submit(Submit::All).unwrap();

        for _ in 0..50 {
            while let Some(completed) = ring.ring.pop() {
                ring.completed.push_back(completed);
            }
            if !ring.completed.is_empty() {
                ring.process(&mut state, IoUringAction::Completion, &mut dispatcher)
                    .unwrap();
            }
            for action in dispatcher.test_take_queued_actions::<IoUringAction>() {
                ring.process(&mut state, action, &mut dispatcher).unwrap();
            }
            if ring.pending.is_empty() {
                break;
            }
            std::thread::yield_now();
        }
        if !ring.pending.is_empty() {
            let mut byte = [0u8; 1];
            let _ = unsafe { libc::read(read.as_raw_fd(), byte.as_mut_ptr().cast(), byte.len()) };
            ring.process(&mut state, IoUringAction::WaitForCompletion, &mut dispatcher)
                .unwrap();
            for action in dispatcher.test_take_queued_actions::<IoUringAction>() {
                ring.process(&mut state, action, &mut dispatcher).unwrap();
            }
        }

        assert!(!hit.get());
        assert!(ring.pending.is_empty());
        drop(read);
    }

    #[test]
    fn drain_cancels_a_blocked_poll_without_running_its_callback() {
        let Ok(mut ring) = IoUringState::<DummyState>::try_new() else {
            return;
        };
        let (read, _write) = pipe();
        let hit = Rc::new(Cell::new(false));
        let mut state = DummyState;
        let mut dispatcher = Dispatcher::<DummyState>::default();
        ring.process(&mut state, poll_action(read.as_raw_fd(), hit.clone()), &mut dispatcher)
            .unwrap();
        ring.process(&mut state, IoUringAction::Drain, &mut dispatcher)
            .unwrap();
        assert!(!hit.get());
        assert!(ring.pending.is_empty());
    }

    #[test]
    fn a_ready_poll_completion_is_not_redispatched_during_drain() {
        let Ok(mut ring) = IoUringState::<DummyState>::try_new() else {
            return;
        };
        let (read, write) = pipe();
        let hit = Rc::new(Cell::new(false));
        let mut state = DummyState;
        let mut dispatcher = Dispatcher::<DummyState>::default();
        ring.process(&mut state, poll_action(read.as_raw_fd(), hit.clone()), &mut dispatcher)
            .unwrap();
        let byte = [1u8];
        assert_eq!(unsafe { libc::write(write.as_raw_fd(), byte.as_ptr().cast(), 1) }, 1);
        ring.process(&mut state, IoUringAction::Drain, &mut dispatcher)
            .unwrap();
        assert!(!hit.get());
        assert!(ring.pending.is_empty());
    }

    #[test]
    fn drop_closes_the_ring_fd_after_unmap() {
        let Ok(ring) = IoUringState::<DummyState>::try_new() else {
            return;
        };
        let fd = ring.raw_fd();
        // Hold a second reference so a reused descriptor number can be told
        // apart from this ring. `cargo test` runs tests on other threads, and
        // those threads open files in this same process.
        let kept = unsafe { libc::dup(fd) };
        assert!(kept >= 0, "{}", std::io::Error::last_os_error());
        drop(ring);
        let pid = unsafe { libc::getpid() };
        let same = unsafe {
            libc::syscall(
                libc::SYS_kcmp,
                pid,
                pid,
                libc::c_long::from(0), // KCMP_FILE
                fd as libc::c_ulong,
                kept as libc::c_ulong,
            )
        };
        unsafe { libc::close(kept) };
        assert_ne!(same, 0, "drop left the io_uring fd open");
    }

    #[test]
    fn a_failed_cancel_submit_still_finishes_the_drain() {
        let Ok(mut ring) = IoUringState::<DummyState>::try_new() else {
            return;
        };
        let (read, _write) = pipe();
        let hit = Rc::new(Cell::new(false));
        let mut state = DummyState;
        let mut dispatcher = Dispatcher::<DummyState>::default();
        ring.process(&mut state, poll_action(read.as_raw_fd(), hit.clone()), &mut dispatcher)
            .unwrap();

        let null = std::fs::File::open("/dev/null").unwrap();
        let fd = ring.raw_fd();
        assert_eq!(unsafe { libc::dup2(null.as_raw_fd(), fd) }, fd);
        ring.process(&mut state, IoUringAction::Drain, &mut dispatcher)
            .unwrap();
        assert!(ring.drained);
        assert!(!hit.get());
    }
}

#[cfg(test)]
mod write_fds_tests {
    use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};

    use super::*;

    fn pipe() -> (OwnedFd, OwnedFd) {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        (read, write)
    }

    /// Parse the control buffer back without taking ownership of the fds:
    /// the real owners stay alive with the caller.
    fn parse_raw(control: &[u8]) -> Vec<i32> {
        read_fds(control)
            .unwrap()
            .into_iter()
            .map(|fd| fd.into_raw_fd())
            .collect()
    }

    #[test]
    fn the_kernel_fd_count_round_trips_exactly() {
        // The kernel derives the number of fds from cmsg_len, so the control
        // data must parse back to exactly the fds we wrote. A padded cmsg_len
        // transfers the padding as a bogus extra fd and shifts every later fd
        // argument on the client: the keymap gets the right fd, and the next fd
        // event (a clipboard send) gets a stale leftover instead.
        let (a, b) = pipe();
        let control = write_fds(&[a.as_raw_fd(), b.as_raw_fd()]);
        let mut fds = parse_raw(&control);
        let mut expected = vec![a.as_raw_fd(), b.as_raw_fd()];
        fds.sort();
        expected.sort();
        assert_eq!(fds, expected);

        let control = write_fds(&[a.as_raw_fd()]);
        assert_eq!(parse_raw(&control), vec![a.as_raw_fd()]);

        // One fd: the length field is the exact header plus the array, with no
        // alignment padding inside it.
        let control = write_fds(&[a.as_raw_fd()]);
        let len = usize::from_ne_bytes(control[0..8].try_into().unwrap());
        assert_eq!(len, CMSG_HEADER_LENGTH + 4);
    }

    #[test]
    fn a_sendmsg_delivers_exactly_one_ancillary_fd() {
        // Cross-client clipboard transfers pass a pipe end from one client to
        // another through this exact path: Sendmsg on the owner's socket with
        // the fd in the ancillary data. Verify the kernel really attaches it,
        // and only it.
        let Ok(mut ring) = IoUringState::<DummyState>::try_new() else {
            return;
        };
        let mut state = DummyState;
        let mut dispatcher = Dispatcher::<DummyState>::default();

        let mut sockets = [0; 2];
        assert_eq!(
            unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                    0,
                    sockets.as_mut_ptr(),
                )
            },
            0
        );
        let receiver = unsafe { OwnedFd::from_raw_fd(sockets[0]) };
        let sender = unsafe { OwnedFd::from_raw_fd(sockets[1]) };

        let (pipe_read, pipe_write) = pipe();
        // The clipboard path hands over the sole reference: once the message is
        // out, dropping that reference closes the fd, so the pasting client's
        // read end reaches EOF.
        ring.process(
            &mut state,
            IoUringAction::Sendmsg {
                id: None,
                fd: sender.as_raw_fd(),
                buffer: Box::from(&b"hello"[..]),
                fds: vec![Rc::new(pipe_write)],
                dispatch_to: Redispatcher::None,
            },
            &mut dispatcher,
        )
        .unwrap();
        ring.process(&mut state, IoUringAction::Drain, &mut dispatcher)
            .unwrap();

        let mut data = [0u8; 64];
        let mut control = [0u8; 256];
        let mut iovec = libc::iovec { iov_base: data.as_mut_ptr() as *mut _, iov_len: data.len() };
        let mut msghdr: libc::msghdr = unsafe { std::mem::zeroed() };
        msghdr.msg_iov = &mut iovec;
        msghdr.msg_iovlen = 1;
        msghdr.msg_control = control.as_mut_ptr() as *mut _;
        msghdr.msg_controllen = control.len() as _;
        let size = unsafe { libc::recvmsg(receiver.as_raw_fd(), &mut msghdr, 0) };
        assert_eq!(size, 5, "the sent message did not arrive");
        assert_eq!(&data[..size as usize], b"hello");

        let fds = read_fds(&control[..msghdr.msg_controllen as usize]).unwrap();
        assert_eq!(fds.len(), 1, "exactly one ancillary fd must arrive");

        // The received fd must be the other end of the pipe: write to it and
        // read the bytes back through the pipe's read end.
        let received = fds.into_iter().next().unwrap();
        let probe = b"clipboard";
        assert_eq!(
            unsafe { libc::write(received.as_raw_fd(), probe.as_ptr() as *const _, probe.len()) },
            probe.len() as isize
        );
        let mut buffer = [0u8; 16];
        assert_eq!(
            unsafe {
                libc::read(pipe_read.as_raw_fd(), buffer.as_mut_ptr() as *mut _, buffer.len())
            },
            probe.len() as isize
        );
        assert_eq!(&buffer[..probe.len()], probe);

        // The sender must not hold the pipe open: with the client copy closed
        // and the message's sole reference gone, the read end reaches EOF. A
        // retained reference would keep a clipboard transfer waiting forever.
        let flags = unsafe { libc::fcntl(pipe_read.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0);
        unsafe { libc::fcntl(pipe_read.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) };
        drop(received);
        let size = unsafe {
            libc::read(pipe_read.as_raw_fd(), buffer.as_mut_ptr() as *mut _, buffer.len())
        };
        assert_eq!(size, 0, "the compositor must close its fd copy after the send");
    }

    fn socket_pair() -> (OwnedFd, OwnedFd) {
        let mut sockets = [0; 2];
        assert_eq!(
            unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                    0,
                    sockets.as_mut_ptr(),
                )
            },
            0
        );
        unsafe { (OwnedFd::from_raw_fd(sockets[0]), OwnedFd::from_raw_fd(sockets[1])) }
    }

    /// Submit what is queued and process completions until `done` or a deadline.
    fn pump(
        ring: &mut IoUringState<DummyState>,
        dispatcher: &mut Dispatcher<DummyState>,
        done: impl Fn(&IoUringState<DummyState>) -> bool,
    ) {
        for _ in 0..200 {
            ring.push_op(Operation::NoOp);
            ring.ring.submit(Submit::All).unwrap();
            ring.harvest(dispatcher);
            if done(ring) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("the ring did not settle");
    }

    #[test]
    fn poll_out_fires_once_when_socket_becomes_writable() {
        use std::cell::Cell;

        use crate::runner::{AnyAction, Redispatcher};

        let Ok(mut ring) = IoUringState::<DummyState>::try_new() else {
            return;
        };
        let mut state = DummyState;
        let mut dispatcher = Dispatcher::<DummyState>::default();
        let (receiver, sender) = socket_pair();

        // Fill the send buffer until non-blocking send hits EAGAIN so POLLOUT is initially off.
        let chunk = [0x55u8; 4096];
        loop {
            let sent = unsafe {
                libc::send(
                    sender.as_raw_fd(),
                    chunk.as_ptr().cast(),
                    chunk.len(),
                    libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                )
            };
            if sent < 0 {
                assert_eq!(std::io::Error::last_os_error().kind(), std::io::ErrorKind::WouldBlock);
                break;
            }
        }

        let hits = Rc::new(Cell::new(0usize));
        let hits_cb = hits.clone();
        ring.process(
            &mut state,
            IoUringAction::PollOut {
                id: None,
                fd: sender.as_raw_fd(),
                dispatch_to: Redispatcher::to_any(move |result: std::io::Result<PollCompleted>| {
                    assert!(result.is_ok());
                    hits_cb.set(hits_cb.get() + 1);
                    AnyAction::from(IoUringAction::Completion)
                }),
            },
            &mut dispatcher,
        )
        .unwrap();
        ring.ring.submit(Submit::All).unwrap();
        ring.harvest(&mut dispatcher);
        assert_eq!(hits.get(), 0);
        assert_eq!(ring.pending.len(), 1);

        // Drain the peer so the socket becomes writable.
        let mut buf = [0u8; 4096];
        loop {
            let read = unsafe {
                libc::recv(
                    receiver.as_raw_fd(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            if read <= 0 {
                break;
            }
        }

        pump(&mut ring, &mut dispatcher, |ring| ring.pending.is_empty());
        assert_eq!(hits.get(), 1);
        assert!(ring.pending.is_empty());

        // One-shot: a subsequent cycle must not fire again.
        ring.push_op(Operation::NoOp);
        ring.ring.submit(Submit::All).unwrap();
        ring.harvest(&mut dispatcher);
        assert_eq!(hits.get(), 1);
    }

    #[test]
    fn a_sendmsg_keeps_shared_fds_open() {
        // The keymap is one fd shared with every client and owned by the
        // compositor state: the send must leave it open and usable.
        let Ok(mut ring) = IoUringState::<DummyState>::try_new() else {
            return;
        };
        let mut state = DummyState;
        let mut dispatcher = Dispatcher::<DummyState>::default();

        let mut sockets = [0; 2];
        assert_eq!(
            unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                    0,
                    sockets.as_mut_ptr(),
                )
            },
            0
        );
        let receiver = unsafe { OwnedFd::from_raw_fd(sockets[0]) };
        let sender = unsafe { OwnedFd::from_raw_fd(sockets[1]) };

        let (pipe_read, pipe_write) = pipe();
        // The keymap path sends one of several references: the owner keeps the
        // fd open after the message is out.
        let owner = Rc::new(pipe_write);
        ring.process(
            &mut state,
            IoUringAction::Sendmsg {
                id: None,
                fd: sender.as_raw_fd(),
                buffer: Box::from(&b"keymap"[..]),
                fds: vec![Rc::clone(&owner)],
                dispatch_to: Redispatcher::None,
            },
            &mut dispatcher,
        )
        .unwrap();
        ring.process(&mut state, IoUringAction::Drain, &mut dispatcher)
            .unwrap();

        // The message and the ancillary fd arrived.
        let mut data = [0u8; 64];
        let mut control = [0u8; 256];
        let mut iovec = libc::iovec { iov_base: data.as_mut_ptr() as *mut _, iov_len: data.len() };
        let mut msghdr: libc::msghdr = unsafe { std::mem::zeroed() };
        msghdr.msg_iov = &mut iovec;
        msghdr.msg_iovlen = 1;
        msghdr.msg_control = control.as_mut_ptr() as *mut _;
        msghdr.msg_controllen = control.len() as _;
        let size = unsafe { libc::recvmsg(receiver.as_raw_fd(), &mut msghdr, 0) };
        assert_eq!(size, 6);
        let fds = read_fds(&control[..msghdr.msg_controllen as usize]).unwrap();
        assert_eq!(fds.len(), 1);
        std::mem::forget(fds);

        // The original survived the send and stays usable for the next client.
        let probe = b"next";
        assert_eq!(
            unsafe { libc::write(owner.as_raw_fd(), probe.as_ptr() as *const _, probe.len()) },
            probe.len() as isize
        );
        let mut buffer = [0u8; 16];
        assert_eq!(
            unsafe {
                libc::read(pipe_read.as_raw_fd(), buffer.as_mut_ptr() as *mut _, buffer.len())
            },
            probe.len() as isize
        );
    }

    #[test]
    fn an_ignored_accept_completion_closes_the_accepted_fd() {
        use std::os::{fd::IntoRawFd, unix::net::UnixStream};

        let Ok(mut ring) = IoUringState::<DummyState>::try_new() else {
            return;
        };
        let (accepted, peer) = UnixStream::pair().unwrap();
        let raw = accepted.into_raw_fd();
        let id = RingId::fresh();
        ring.pending
            .insert(id, Operation::Accept { id, fd: -1, dispatch_to: Redispatcher::None });
        ring.pending.mark_ignored(id);
        let mut dispatcher = Dispatcher::<DummyState>::default();

        ring.process_completed(Completed { id, result: raw }, &mut dispatcher);

        let mut poll_fd = libc::pollfd { fd: peer.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        assert_eq!(unsafe { libc::poll(&mut poll_fd, 1, 0) }, 1);
        assert_ne!(poll_fd.revents & libc::POLLHUP, 0);
    }

    #[test]
    fn drain_times_out_instead_of_hanging_on_uncompletable_pending_op() {
        let Ok(mut ring) = IoUringState::<DummyState>::try_new() else {
            return;
        };
        // Simulate a tracked pending op whose kernel CQE will never arrive.
        let orphan_id = RingId::fresh();
        ring.pending.insert(
            orphan_id,
            Operation::Accept { id: orphan_id, fd: -1, dispatch_to: Redispatcher::None },
        );

        let mut state = DummyState;
        let mut dispatcher = Dispatcher::<DummyState>::default();
        let start = std::time::Instant::now();
        ring.process(&mut state, IoUringAction::Drain, &mut dispatcher)
            .unwrap();
        let elapsed = start.elapsed();

        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "drain should return promptly on timeout, took {elapsed:?}"
        );
        assert!(ring.pending.is_empty());
        assert!(ring.drained);
    }

    #[test]
    fn sendmsg_completes_partial_write_without_resending_fds() {
        use std::cell::RefCell;

        use crate::runner::{AnyAction, Redispatcher};

        let Ok(mut ring) = IoUringState::<DummyState>::try_new() else {
            return;
        };
        let mut state = DummyState;
        let mut dispatcher = Dispatcher::<DummyState>::default();
        let (receiver, sender) = socket_pair();

        let sndbuf: libc::c_int = 4096;
        assert_eq!(
            unsafe {
                libc::setsockopt(
                    sender.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&raw const sndbuf).cast(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                )
            },
            0
        );

        let payload: Vec<u8> = (0..(256 * 1024)).map(|i| (i % 251) as u8).collect();
        let expected_payload = payload.clone();
        let (_pipe_read, pipe_write) = pipe();

        let reader_handle = std::thread::spawn(move || {
            let mut received_bytes = Vec::with_capacity(256 * 1024);
            let mut received_fds = Vec::new();
            let mut chunk = [0u8; 8192];
            let mut control = [0u8; 256];

            while received_bytes.len() < 256 * 1024 {
                let mut iovec =
                    libc::iovec { iov_base: chunk.as_mut_ptr().cast(), iov_len: chunk.len() };
                let mut msghdr: libc::msghdr = unsafe { std::mem::zeroed() };
                msghdr.msg_iov = &mut iovec;
                msghdr.msg_iovlen = 1;
                msghdr.msg_control = control.as_mut_ptr().cast();
                msghdr.msg_controllen = control.len() as _;

                let n = unsafe { libc::recvmsg(receiver.as_raw_fd(), &mut msghdr, 0) };
                if n < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    panic!("recvmsg failed: {err}");
                }
                if n == 0 {
                    break;
                }
                received_bytes.extend_from_slice(&chunk[..n as usize]);
                if msghdr.msg_controllen > 0 {
                    let fds = read_fds(&control[..msghdr.msg_controllen as usize]).unwrap();
                    received_fds.extend(fds);
                }
            }

            (received_bytes, received_fds)
        });

        let completion: Rc<RefCell<Option<std::io::Result<SendmsgCompleted>>>> =
            Rc::new(RefCell::new(None));
        let completion_cb = completion.clone();
        ring.process(
            &mut state,
            IoUringAction::Sendmsg {
                id: None,
                fd: sender.as_raw_fd(),
                buffer: payload.into_boxed_slice(),
                fds: vec![Rc::new(pipe_write)],
                dispatch_to: Redispatcher::to_any(
                    move |result: std::io::Result<SendmsgCompleted>| {
                        *completion_cb.borrow_mut() = Some(result);
                        AnyAction::empty()
                    },
                ),
            },
            &mut dispatcher,
        )
        .unwrap();

        pump(&mut ring, &mut dispatcher, |ring| {
            ring.pending.is_empty() && completion.borrow().is_some()
        });

        let result = completion.borrow_mut().take().expect("sendmsg completion");
        assert!(result.is_ok(), "sendmsg failed: {result:?}");

        let (received_bytes, received_fds) = reader_handle.join().expect("reader thread");
        assert_eq!(received_bytes.len(), expected_payload.len());
        assert_eq!(received_bytes, expected_payload);
        assert_eq!(received_fds.len(), 1, "expected exactly 1 FD without resending");
    }
}

#[cfg(test)]
mod recvmsg_pool_tests {
    use std::{
        cell::RefCell,
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::net::UnixStream,
        },
        rc::Rc,
    };

    use crate::runner::{AnyAction, Redispatcher};

    use super::*;

    fn pipe() -> (OwnedFd, OwnedFd) {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        (read, write)
    }

    fn pump(
        ring: &mut IoUringState<DummyState>,
        dispatcher: &mut Dispatcher<DummyState>,
        done: impl Fn(&IoUringState<DummyState>) -> bool,
    ) {
        for _ in 0..200 {
            ring.push_op(Operation::NoOp);
            ring.ring.submit(Submit::All).unwrap();
            ring.harvest(dispatcher);
            if done(ring) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("the ring did not settle");
    }

    #[test]
    fn recvmsg_pool_reuses_allocation_across_completions() {
        let Ok(mut ring) = IoUringState::<DummyState>::try_new() else {
            return;
        };
        let mut state = DummyState;
        let mut dispatcher = Dispatcher::<DummyState>::default();
        let (receiver, sender) = UnixStream::pair().unwrap();

        let completion: Rc<RefCell<Option<std::io::Result<RecvmsgCompleted>>>> =
            Rc::new(RefCell::new(None));

        let cb1 = completion.clone();
        ring.process(
            &mut state,
            IoUringAction::Recvmsg {
                id: None,
                fd: receiver.as_raw_fd(),
                dispatch_to: Redispatcher::to_any(
                    move |result: std::io::Result<RecvmsgCompleted>| {
                        *cb1.borrow_mut() = Some(result);
                        AnyAction::empty()
                    },
                ),
            },
            &mut dispatcher,
        )
        .unwrap();

        let (_pipe_read, pipe_write) = pipe();
        let first_payload = b"first-longer-message";
        let control = write_fds(&[pipe_write.as_raw_fd()]);
        let mut iovec = libc::iovec {
            iov_base: first_payload.as_ptr() as *mut _,
            iov_len: first_payload.len(),
        };
        let mut msghdr = empty_msghdr();
        msghdr.msg_iov = &mut iovec;
        msghdr.msg_iovlen = 1;
        msghdr.msg_control = control.as_ptr() as *mut _;
        msghdr.msg_controllen = control.len() as _;
        assert_eq!(
            unsafe { libc::sendmsg(sender.as_raw_fd(), &msghdr, 0) },
            first_payload.len() as isize
        );

        pump(&mut ring, &mut dispatcher, |ring| {
            ring.pending.is_empty() && completion.borrow().is_some()
        });
        let first = completion
            .borrow_mut()
            .take()
            .expect("first recvmsg completion")
            .expect("first recvmsg ok");
        assert_eq!(&*first.buffer, first_payload);
        assert_eq!(first.fds.len(), 1);
        drop(first);

        assert_eq!(ring.recvmsg_pool.len(), 1);
        let first_box_ptr = (&*ring.recvmsg_pool[0]) as *const RecvmsgData;
        let first_buf_ptr = ring.recvmsg_pool[0].buffer_read.as_ptr();

        let cb2 = completion.clone();
        ring.process(
            &mut state,
            IoUringAction::Recvmsg {
                id: None,
                fd: receiver.as_raw_fd(),
                dispatch_to: Redispatcher::to_any(
                    move |result: std::io::Result<RecvmsgCompleted>| {
                        *cb2.borrow_mut() = Some(result);
                        AnyAction::empty()
                    },
                ),
            },
            &mut dispatcher,
        )
        .unwrap();
        assert!(ring.recvmsg_pool.is_empty());

        let second_payload = b"hi";
        let mut iovec2 = libc::iovec {
            iov_base: second_payload.as_ptr() as *mut _,
            iov_len: second_payload.len(),
        };
        let mut msghdr2 = empty_msghdr();
        msghdr2.msg_iov = &mut iovec2;
        msghdr2.msg_iovlen = 1;
        assert_eq!(
            unsafe { libc::sendmsg(sender.as_raw_fd(), &msghdr2, 0) },
            second_payload.len() as isize
        );

        pump(&mut ring, &mut dispatcher, |ring| {
            ring.pending.is_empty() && completion.borrow().is_some()
        });
        let second = completion
            .borrow_mut()
            .take()
            .expect("second recvmsg completion")
            .expect("second recvmsg ok");
        assert_eq!(&*second.buffer, second_payload);
        assert!(second.fds.is_empty());

        assert_eq!(ring.recvmsg_pool.len(), 1);
        assert_eq!((&*ring.recvmsg_pool[0]) as *const RecvmsgData, first_box_ptr);
        assert_eq!(ring.recvmsg_pool[0].buffer_read.as_ptr(), first_buf_ptr);
    }

    #[test]
    fn recvmsg_pool_respects_cap() {
        let Ok(mut ring) = IoUringState::<DummyState>::try_new() else {
            return;
        };
        let items: Vec<_> = (0..(RECVMSG_POOL_CAP + 5))
            .map(|_| ring.take_recvmsg_data())
            .collect();
        for data in items {
            ring.recycle_recvmsg_data(data);
        }
        assert_eq!(ring.recvmsg_pool.len(), RECVMSG_POOL_CAP);
    }

    #[test]
    fn recvmsg_pool_recycles_on_error_and_clears_on_drain() {
        let Ok(mut ring) = IoUringState::<DummyState>::try_new() else {
            return;
        };
        let mut state = DummyState;
        let mut dispatcher = Dispatcher::<DummyState>::default();
        let completion: Rc<RefCell<Option<std::io::Result<RecvmsgCompleted>>>> =
            Rc::new(RefCell::new(None));
        let cb = completion.clone();

        ring.process(
            &mut state,
            IoUringAction::Recvmsg {
                id: None,
                fd: -1,
                dispatch_to: Redispatcher::to_any(
                    move |result: std::io::Result<RecvmsgCompleted>| {
                        *cb.borrow_mut() = Some(result);
                        AnyAction::empty()
                    },
                ),
            },
            &mut dispatcher,
        )
        .unwrap();

        pump(&mut ring, &mut dispatcher, |ring| {
            ring.pending.is_empty() && completion.borrow().is_some()
        });
        let result = completion.borrow_mut().take().expect("recvmsg completion");
        assert!(result.is_err());
        assert_eq!(ring.recvmsg_pool.len(), 1);

        ring.process(&mut state, IoUringAction::Drain, &mut dispatcher)
            .unwrap();
        assert!(ring.recvmsg_pool.is_empty());
    }

    #[test]
    fn recvmsg_aux_buffer_is_2kib_and_pool_cap_is_16() {
        let Ok(mut ring) = IoUringState::<DummyState>::try_new() else {
            return;
        };
        assert_eq!(RECVMSG_POOL_CAP, 16);
        let data = ring.take_recvmsg_data();
        assert_eq!(data.buffer_aux.len(), 2048);
    }

    #[test]
    fn read_some_pool_reuses_4kib_buffer_respects_cap_recycles_on_error_and_clears_on_drain() {
        use std::cell::Cell;

        let Ok(mut ring) = IoUringState::<DummyState>::try_new() else {
            return;
        };
        let mut state = DummyState;
        let mut dispatcher = Dispatcher::<DummyState>::default();
        let completion: Rc<RefCell<Option<std::io::Result<ReadWriteCompleted>>>> =
            Rc::new(RefCell::new(None));

        // 1. Two 4096-byte ReadSome completions reuse the same pooled buffer pointer.
        let (pipe_read, pipe_write) = pipe();
        assert_eq!(unsafe { libc::write(pipe_write.as_raw_fd(), b"hello".as_ptr().cast(), 5) }, 5);
        let cb1 = completion.clone();
        ring.process(
            &mut state,
            IoUringAction::ReadSome {
                id: None,
                fd: pipe_read.as_raw_fd(),
                offset: 0,
                length: READ_SOME_POOL_LEN,
                dispatch_to: Redispatcher::to_any(
                    move |result: std::io::Result<ReadWriteCompleted>| {
                        *cb1.borrow_mut() = Some(result);
                        AnyAction::empty()
                    },
                ),
            },
            &mut dispatcher,
        )
        .unwrap();
        pump(&mut ring, &mut dispatcher, |ring| {
            ring.pending.is_empty() && completion.borrow().is_some()
        });
        let first = completion.borrow_mut().take().unwrap().unwrap();
        assert_eq!(&*first.buffer, b"hello");
        assert_eq!(ring.read_some_pool.len(), 1);
        let first_ptr = ring.read_some_pool[0].as_ptr();

        assert_eq!(unsafe { libc::write(pipe_write.as_raw_fd(), b"world".as_ptr().cast(), 5) }, 5);
        let cb2 = completion.clone();
        ring.process(
            &mut state,
            IoUringAction::ReadSome {
                id: None,
                fd: pipe_read.as_raw_fd(),
                offset: 0,
                length: READ_SOME_POOL_LEN,
                dispatch_to: Redispatcher::to_any(
                    move |result: std::io::Result<ReadWriteCompleted>| {
                        *cb2.borrow_mut() = Some(result);
                        AnyAction::empty()
                    },
                ),
            },
            &mut dispatcher,
        )
        .unwrap();
        assert!(ring.read_some_pool.is_empty());
        pump(&mut ring, &mut dispatcher, |ring| {
            ring.pending.is_empty() && completion.borrow().is_some()
        });
        let second = completion.borrow_mut().take().unwrap().unwrap();
        assert_eq!(&*second.buffer, b"world");
        assert_eq!(ring.read_some_pool.len(), 1);
        assert_eq!(ring.read_some_pool[0].as_ptr(), first_ptr);

        // 2. Non-4KiB ReadSome (64 bytes) is not pooled.
        ring.read_some_pool.clear();
        assert_eq!(unsafe { libc::write(pipe_write.as_raw_fd(), b"xy".as_ptr().cast(), 2) }, 2);
        let cb_small = completion.clone();
        ring.process(
            &mut state,
            IoUringAction::ReadSome {
                id: None,
                fd: pipe_read.as_raw_fd(),
                offset: 0,
                length: 64,
                dispatch_to: Redispatcher::to_any(
                    move |result: std::io::Result<ReadWriteCompleted>| {
                        *cb_small.borrow_mut() = Some(result);
                        AnyAction::empty()
                    },
                ),
            },
            &mut dispatcher,
        )
        .unwrap();
        pump(&mut ring, &mut dispatcher, |ring| {
            ring.pending.is_empty() && completion.borrow().is_some()
        });
        let small = completion.borrow_mut().take().unwrap().unwrap();
        assert_eq!(&*small.buffer, b"xy");
        assert!(ring.read_some_pool.is_empty());

        // 3. Error, EOF, and ignored completions recycle before filling to READ_SOME_POOL_CAP.
        ring.read_some_pool.clear();
        let cb_err = completion.clone();
        ring.process(
            &mut state,
            IoUringAction::ReadSome {
                id: None,
                fd: -1,
                offset: 0,
                length: READ_SOME_POOL_LEN,
                dispatch_to: Redispatcher::to_any(
                    move |result: std::io::Result<ReadWriteCompleted>| {
                        *cb_err.borrow_mut() = Some(result);
                        AnyAction::empty()
                    },
                ),
            },
            &mut dispatcher,
        )
        .unwrap();
        pump(&mut ring, &mut dispatcher, |ring| {
            ring.pending.is_empty() && completion.borrow().is_some()
        });
        assert!(completion.borrow_mut().take().unwrap().is_err());
        assert_eq!(ring.read_some_pool.len(), 1);

        ring.read_some_pool.clear();
        let (eof_read, eof_write) = pipe();
        drop(eof_write);
        let cb_eof = completion.clone();
        ring.process(
            &mut state,
            IoUringAction::ReadSome {
                id: None,
                fd: eof_read.as_raw_fd(),
                offset: 0,
                length: READ_SOME_POOL_LEN,
                dispatch_to: Redispatcher::to_any(
                    move |result: std::io::Result<ReadWriteCompleted>| {
                        *cb_eof.borrow_mut() = Some(result);
                        AnyAction::empty()
                    },
                ),
            },
            &mut dispatcher,
        )
        .unwrap();
        pump(&mut ring, &mut dispatcher, |ring| {
            ring.pending.is_empty() && completion.borrow().is_some()
        });
        let eof_err = completion.borrow_mut().take().unwrap().unwrap_err();
        assert_eq!(eof_err.kind(), std::io::ErrorKind::UnexpectedEof);
        assert_eq!(ring.read_some_pool.len(), 1);

        ring.read_some_pool.clear();
        let (ign_read, _ign_write) = pipe();
        let ign_id = RingId::fresh();
        let cb_ign = completion.clone();
        ring.process(
            &mut state,
            IoUringAction::ReadSome {
                id: Some(ign_id),
                fd: ign_read.as_raw_fd(),
                offset: 0,
                length: READ_SOME_POOL_LEN,
                dispatch_to: Redispatcher::to_any(
                    move |result: std::io::Result<ReadWriteCompleted>| {
                        *cb_ign.borrow_mut() = Some(result);
                        AnyAction::empty()
                    },
                ),
            },
            &mut dispatcher,
        )
        .unwrap();
        ring.ring.submit(Submit::All).unwrap();
        ring.process(&mut state, IoUringAction::Cancel { target: ign_id }, &mut dispatcher)
            .unwrap();
        pump(&mut ring, &mut dispatcher, |ring| ring.pending.is_empty());
        assert!(completion.borrow().is_none());
        assert_eq!(ring.read_some_pool.len(), 1);

        // 4. > READ_SOME_POOL_CAP concurrent 4 KiB reads cap the pool at READ_SOME_POOL_CAP.
        ring.read_some_pool.clear();
        let total = READ_SOME_POOL_CAP + 4;
        let pipes: Vec<_> = (0..total).map(|_| pipe()).collect();
        let done_count = Rc::new(Cell::new(0usize));
        for (r, w) in &pipes {
            assert_eq!(unsafe { libc::write(w.as_raw_fd(), b"a".as_ptr().cast(), 1) }, 1);
            let done = done_count.clone();
            ring.process(
                &mut state,
                IoUringAction::ReadSome {
                    id: None,
                    fd: r.as_raw_fd(),
                    offset: 0,
                    length: READ_SOME_POOL_LEN,
                    dispatch_to: Redispatcher::to_any(
                        move |result: std::io::Result<ReadWriteCompleted>| {
                            assert!(result.is_ok());
                            done.set(done.get() + 1);
                            AnyAction::empty()
                        },
                    ),
                },
                &mut dispatcher,
            )
            .unwrap();
        }
        pump(&mut ring, &mut dispatcher, |ring| {
            ring.pending.is_empty() && done_count.get() == total
        });
        assert_eq!(ring.read_some_pool.len(), READ_SOME_POOL_CAP);

        // 5. Drain clears read_some_pool.
        ring.process(&mut state, IoUringAction::Drain, &mut dispatcher)
            .unwrap();
        assert!(ring.read_some_pool.is_empty());
    }

    #[test]
    fn sendmsg_pool_reuses_header_releases_fds_immediately_and_respects_cap() {
        let Ok(mut ring) = IoUringState::<DummyState>::try_new() else {
            return;
        };
        let mut state = DummyState;
        let mut dispatcher = Dispatcher::<DummyState>::default();
        let (receiver, sender) = UnixStream::pair().unwrap();
        let completion: Rc<RefCell<Option<std::io::Result<SendmsgCompleted>>>> =
            Rc::new(RefCell::new(None));

        // 1. Reuse Box<SendmsgData> pointer across completions.
        let cb1 = completion.clone();
        ring.process(
            &mut state,
            IoUringAction::Sendmsg {
                id: None,
                fd: sender.as_raw_fd(),
                buffer: b"first".to_vec().into_boxed_slice(),
                fds: Vec::new(),
                dispatch_to: Redispatcher::to_any(
                    move |result: std::io::Result<SendmsgCompleted>| {
                        *cb1.borrow_mut() = Some(result);
                        AnyAction::empty()
                    },
                ),
            },
            &mut dispatcher,
        )
        .unwrap();
        pump(&mut ring, &mut dispatcher, |ring| {
            ring.pending.is_empty() && completion.borrow().is_some()
        });
        assert!(completion.borrow_mut().take().unwrap().is_ok());
        assert_eq!(ring.sendmsg_pool.len(), 1);
        let first_hdr_ptr = (&*ring.sendmsg_pool[0]) as *const SendmsgData;

        let cb2 = completion.clone();
        ring.process(
            &mut state,
            IoUringAction::Sendmsg {
                id: None,
                fd: sender.as_raw_fd(),
                buffer: b"second".to_vec().into_boxed_slice(),
                fds: Vec::new(),
                dispatch_to: Redispatcher::to_any(
                    move |result: std::io::Result<SendmsgCompleted>| {
                        *cb2.borrow_mut() = Some(result);
                        AnyAction::empty()
                    },
                ),
            },
            &mut dispatcher,
        )
        .unwrap();
        assert!(ring.sendmsg_pool.is_empty());
        pump(&mut ring, &mut dispatcher, |ring| {
            ring.pending.is_empty() && completion.borrow().is_some()
        });
        assert!(completion.borrow_mut().take().unwrap().is_ok());
        assert_eq!(ring.sendmsg_pool.len(), 1);
        assert_eq!((&*ring.sendmsg_pool[0]) as *const SendmsgData, first_hdr_ptr);

        let mut drain_buf = [0u8; 64];
        assert!(
            unsafe { libc::recv(receiver.as_raw_fd(), drain_buf.as_mut_ptr().cast(), 64, 0) } > 0
        );

        // 2. Fds and payload buffers are released immediately on recycle while header sits in pool.
        ring.sendmsg_pool.clear();
        let (pipe_read, pipe_write) = pipe();
        let cb_fd = completion.clone();
        ring.process(
            &mut state,
            IoUringAction::Sendmsg {
                id: None,
                fd: sender.as_raw_fd(),
                buffer: b"fd-msg".to_vec().into_boxed_slice(),
                fds: vec![Rc::new(pipe_write)],
                dispatch_to: Redispatcher::to_any(
                    move |result: std::io::Result<SendmsgCompleted>| {
                        *cb_fd.borrow_mut() = Some(result);
                        AnyAction::empty()
                    },
                ),
            },
            &mut dispatcher,
        )
        .unwrap();
        pump(&mut ring, &mut dispatcher, |ring| {
            ring.pending.is_empty() && completion.borrow().is_some()
        });
        assert!(completion.borrow_mut().take().unwrap().is_ok());
        assert_eq!(ring.sendmsg_pool.len(), 1);

        let mut chunk = [0u8; 64];
        let mut control = [0u8; 256];
        let mut iovec = libc::iovec { iov_base: chunk.as_mut_ptr().cast(), iov_len: chunk.len() };
        let mut msghdr = empty_msghdr();
        msghdr.msg_iov = &mut iovec;
        msghdr.msg_iovlen = 1;
        msghdr.msg_control = control.as_mut_ptr().cast();
        msghdr.msg_controllen = control.len() as _;
        let n = unsafe { libc::recvmsg(receiver.as_raw_fd(), &mut msghdr, 0) };
        assert!(n > 0);
        let received_fds = read_fds(&control[..msghdr.msg_controllen as usize]).unwrap();
        assert_eq!(received_fds.len(), 1);
        drop(received_fds);

        let mut eof_buf = [0u8; 1];
        let pipe_n = unsafe { libc::read(pipe_read.as_raw_fd(), eof_buf.as_mut_ptr().cast(), 1) };
        assert_eq!(pipe_n, 0);
        assert_eq!(ring.sendmsg_pool.len(), 1);
        assert!(ring.sendmsg_pool[0].fds.is_empty());
        assert!(ring.sendmsg_pool[0].buffer.is_empty());
        assert!(ring.sendmsg_pool[0].buffer_aux.is_empty());

        // 3. Error and ignored completions recycle.
        ring.sendmsg_pool.clear();
        let cb_err = completion.clone();
        ring.process(
            &mut state,
            IoUringAction::Sendmsg {
                id: None,
                fd: -1,
                buffer: b"err".to_vec().into_boxed_slice(),
                fds: Vec::new(),
                dispatch_to: Redispatcher::to_any(
                    move |result: std::io::Result<SendmsgCompleted>| {
                        *cb_err.borrow_mut() = Some(result);
                        AnyAction::empty()
                    },
                ),
            },
            &mut dispatcher,
        )
        .unwrap();
        pump(&mut ring, &mut dispatcher, |ring| {
            ring.pending.is_empty() && completion.borrow().is_some()
        });
        assert!(completion.borrow_mut().take().unwrap().is_err());
        assert_eq!(ring.sendmsg_pool.len(), 1);

        ring.sendmsg_pool.clear();
        let ign_id = RingId::fresh();
        let cb_ign = completion.clone();
        ring.process(
            &mut state,
            IoUringAction::Sendmsg {
                id: Some(ign_id),
                fd: sender.as_raw_fd(),
                buffer: b"ign".to_vec().into_boxed_slice(),
                fds: Vec::new(),
                dispatch_to: Redispatcher::to_any(
                    move |result: std::io::Result<SendmsgCompleted>| {
                        *cb_ign.borrow_mut() = Some(result);
                        AnyAction::empty()
                    },
                ),
            },
            &mut dispatcher,
        )
        .unwrap();
        ring.process(&mut state, IoUringAction::Cancel { target: ign_id }, &mut dispatcher)
            .unwrap();
        pump(&mut ring, &mut dispatcher, |ring| ring.pending.is_empty());
        assert!(completion.borrow().is_none());
        assert_eq!(ring.sendmsg_pool.len(), 1);

        // 4. WriteZero (nbytes == 0) recycles; partial-write requeue does NOT recycle while requeued.
        ring.sendmsg_pool.clear();
        let wz_id = RingId::fresh();
        let wz_data =
            ring.take_sendmsg_data(vec![1u8; 8].into_boxed_slice(), Box::new([]), Vec::new());
        ring.pending.insert(
            wz_id,
            Operation::Sendmsg {
                id: wz_id,
                fd: -1,
                data: wz_data,
                dispatch_to: Redispatcher::None,
            },
        );
        ring.process_completed(Completed { id: wz_id, result: 0 }, &mut dispatcher);
        assert_eq!(ring.sendmsg_pool.len(), 1);

        ring.sendmsg_pool.clear();
        let partial_id = RingId::fresh();
        let partial_data =
            ring.take_sendmsg_data(vec![1u8; 16].into_boxed_slice(), Box::new([]), Vec::new());
        ring.pending.insert(
            partial_id,
            Operation::Sendmsg {
                id: partial_id,
                fd: -1,
                data: partial_data,
                dispatch_to: Redispatcher::None,
            },
        );
        ring.process_completed(Completed { id: partial_id, result: 4 }, &mut dispatcher);
        assert!(ring.sendmsg_pool.is_empty());
        assert!(ring.pending.contains(partial_id));
        pump(&mut ring, &mut dispatcher, |ring| ring.pending.is_empty());
        assert_eq!(ring.sendmsg_pool.len(), 1);

        // 5. Pool respects SENDMSG_POOL_CAP and clears on Drain.
        ring.sendmsg_pool.clear();
        let items: Vec<_> = (0..(SENDMSG_POOL_CAP + 5))
            .map(|_| ring.take_sendmsg_data(Box::new([]), Box::new([]), Vec::new()))
            .collect();
        for item in items {
            ring.recycle_sendmsg_data(item);
        }
        assert!(ring.sendmsg_pool.len() <= SENDMSG_POOL_CAP);
        assert_eq!(ring.sendmsg_pool.len(), SENDMSG_POOL_CAP);

        ring.process(&mut state, IoUringAction::Drain, &mut dispatcher)
            .unwrap();
        assert!(ring.sendmsg_pool.is_empty());
    }
}
