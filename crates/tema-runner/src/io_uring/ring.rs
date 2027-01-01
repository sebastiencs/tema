use std::{
    fmt::Debug,
    os::{fd::OwnedFd, unix::io::RawFd},
    ptr::NonNull,
    sync::atomic::{
        AtomicU32,
        Ordering::{Acquire, Relaxed, Release},
    },
};

use {
    libc::c_uint,
    log::{info, warn},
};

use libc::msghdr;

use crate::{io_uring::types::IORING_OP_RECVMSG, runner::Redispatcher};

use super::{
    syscalls::{
        io_uring_enter, io_uring_enter_timeout, io_uring_register, io_uring_setup, mmap, munmap,
    },
    types::{
        io_uring_files_update, io_uring_params, io_uring_probe, CompletionQueueEntry, EnterFlags,
        FeaturesFlags, IoUringFd, SqFlags, SubmissionQueueEntry, IORING_ASYNC_CANCEL_ALL,
        IORING_ASYNC_CANCEL_ANY, IORING_OFF_CQ_RING, IORING_OFF_SQES, IORING_OFF_SQ_RING,
        IORING_OP_ACCEPT, IORING_OP_ASYNC_CANCEL, IORING_OP_NOP, IORING_OP_POLL_ADD,
        IORING_OP_POLL_REMOVE, IORING_OP_READ, IORING_OP_SENDMSG, IORING_OP_WRITE,
        IORING_POLL_ADD_MULTI, IORING_REGISTER_FILES, IORING_REGISTER_FILES_UPDATE,
        IORING_REGISTER_PROBE, IORING_SETUP_COOP_TASKRUN, IORING_SETUP_DEFER_TASKRUN,
        IORING_SETUP_SINGLE_ISSUER, IORING_SETUP_TASKRUN_FLAG, IORING_UNREGISTER_FILES,
    },
};

fn display_io_uring_features(features: u32) {
    let flags = FeaturesFlags::from_bits_truncate(features);

    info!("[io_uring] Available features: {:?}", flags);
}

#[derive(Debug, Copy, Clone, Hash, Eq, PartialEq, PartialOrd, Ord)]
pub struct RingId {
    slot: u32,
    generation: u32,
}

impl RingId {
    /// Sentinel id that `fresh()` never returns (`slot == 0`).
    #[cfg_attr(not(test), allow(dead_code))]
    pub const INVALID: Self = Self { slot: 0, generation: 0 };

    /// Allocate a slot that is guaranteed not to be in use by any live operation on this thread.
    pub fn fresh() -> Self {
        RING_SLOT_POOL.with(|pool| pool.borrow_mut().alloc())
    }

    /// Return a retired operation's slot to the free list and advance its generation.
    /// Idempotent and safe to call on `INVALID` or already-released ids.
    pub(super) fn release(self) {
        RING_SLOT_POOL.with(|pool| pool.borrow_mut().release(self))
    }

    pub fn to_user_data(self) -> u64 {
        ((self.generation as u64) << 32) | (self.slot as u64)
    }

    pub fn from_user_data(user_data: u64) -> Self {
        Self {
            slot: (user_data & 0xFFFF_FFFF) as u32,
            generation: (user_data >> 32) as u32,
        }
    }

    pub(super) fn slot_index(self) -> usize {
        self.slot as usize
    }

    pub(super) fn generation(self) -> u32 {
        self.generation
    }
}

struct RingSlotPool {
    /// Generation of each slot. Index 0 is permanently reserved for `RingId::INVALID`.
    generations: Vec<u32>,
    /// Free slots available for O(1) reuse.
    free: Vec<u32>,
}

impl RingSlotPool {
    fn new() -> Self {
        Self { generations: vec![0], free: Vec::new() }
    }

    fn alloc(&mut self) -> RingId {
        if let Some(slot) = self.free.pop() {
            let generation = self.generations[slot as usize];
            return RingId { slot, generation };
        }
        let slot = u32::try_from(self.generations.len()).expect("io_uring slot table exhausted");
        self.generations.push(1);
        RingId { slot, generation: 1 }
    }

    fn release(&mut self, id: RingId) {
        let index = id.slot as usize;
        if index == 0 || index >= self.generations.len() {
            return;
        }
        if self.generations[index] != id.generation {
            return;
        }
        let next = self.generations[index].wrapping_add(1);
        self.generations[index] = if next == 0 { 1 } else { next };
        self.free.push(id.slot);
    }
}

thread_local! {
    static RING_SLOT_POOL: std::cell::RefCell<RingSlotPool> =
        std::cell::RefCell::new(RingSlotPool::new());
}

#[derive(Debug, Clone, Copy)]
pub(super) enum ReadOrWrite {
    Read,
    Write,
}

#[derive(Debug)]
pub struct ReadWriteCompleted {
    pub fd: RawFd,
    pub offset: usize,
    pub buffer: Box<[u8]>,
}

impl ReadWriteCompleted {
    // Constraint to `Copy` types, for relative safety
    pub fn read_as<T: Copy>(&self) -> T {
        assert_eq!(self.buffer.len(), std::mem::size_of::<T>());
        unsafe { std::ptr::read_unaligned(self.buffer.as_ptr() as _) }
    }
}

#[derive(Debug)]
pub struct RecvmsgCompleted {
    pub fd: RawFd,
    pub buffer: Box<[u8]>,
    pub fds: Vec<OwnedFd>,
}

#[derive(Debug)]
pub struct SendmsgCompleted {
    pub fd: RawFd,
}

#[derive(Debug)]
pub struct AcceptCompleted {
    pub fd: RawFd,
    pub new_client: RawFd,
}

#[derive(Debug)]
pub struct PollCompleted {}

pub struct RecvmsgData {
    pub buffer_read: Vec<u8>,
    pub buffer_aux: Vec<u8>,
    pub iovec: libc::iovec,
    pub msghdr: msghdr,
}

pub struct SendmsgData {
    pub iovec: libc::iovec,
    pub buffer_aux: Box<[u8]>,
    pub buffer: Box<[u8]>,
    pub msghdr: msghdr,
    /// The fds transferred with the message, held while the message is in
    /// flight. Dropping them once it is out releases the last reference for a
    /// sole-owner fd (a clipboard pipe end, closing it) or just one reference
    /// of a shared one (the keymap).
    pub fds: Vec<std::rc::Rc<std::os::fd::OwnedFd>>,
}

impl Debug for RecvmsgData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecvmsgData")
            .field("ncontrol", &self.msghdr.msg_controllen)
            .field("flags", &self.msghdr.msg_flags)
            // .field("buffer_read_len", &self.buffer_read.len())
            // .field("buffer_aux_len", &self.buffer_aux.len())
            // .field("iovec", &self.iovec)
            // .field("msghdr", &self.msghdr)
            .finish()
    }
}

impl Debug for SendmsgData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SendmsgData")
            .field("ncontrol", &self.msghdr.msg_controllen)
            .field("flags", &self.msghdr.msg_flags)
            .finish()
    }
}

pub(super) enum Operation {
    // ReadFixed {
    //     fd: RawFd,
    //     offset: usize,
    //     length: usize,
    //     buf_index: u16,
    // },
    // RegisterFiles {
    //     id: RingId,
    //     files: &'a [i32],
    //     link_next: bool,
    // },
    ReadWrite {
        id: RingId,
        fd: RawFd,
        offset: usize,
        buffer: Box<[u8]>,
        kind: ReadOrWrite,
        /// number of bytes read/written
        nbytes_processed: usize,
        /// Number of EOF (res == 0) received
        /// Consider EOF reached after 2
        /// https://github.com/facebook/rocksdb/pull/6441#issuecomment-589843435
        neof: u8,
        dispatch_to: Redispatcher<std::io::Result<ReadWriteCompleted>>,
        // fd: FileDescriptor,
        // buffer_ptr: *const u8,
        // length: usize,
        // data: &'a mut [u8],
    },
    ReadSome {
        id: RingId,
        fd: RawFd,
        offset: usize,
        buffer: Box<[u8]>,
        dispatch_to: Redispatcher<std::io::Result<ReadWriteCompleted>>,
    },
    Recvmsg {
        id: RingId,
        fd: RawFd,
        data: Box<RecvmsgData>,
        dispatch_to: Redispatcher<std::io::Result<RecvmsgCompleted>>,
    },
    Sendmsg {
        id: RingId,
        fd: RawFd,
        data: Box<SendmsgData>,
        dispatch_to: Redispatcher<std::io::Result<SendmsgCompleted>>,
    },
    Accept {
        id: RingId,
        fd: RawFd,
        dispatch_to: Redispatcher<std::io::Result<AcceptCompleted>>,
    },
    Poll {
        id: RingId,
        fd: RawFd,
        dispatch_to: Redispatcher<std::io::Result<PollCompleted>>,
    },
    PollOut {
        id: RingId,
        fd: RawFd,
        dispatch_to: Redispatcher<std::io::Result<PollCompleted>>,
    },
    Cancel {
        id: RingId,
        target: RingId,
    },
    CancelAll {
        id: RingId,
    },
    PollRemove {
        id: RingId,
        target: RingId,
    },

    // fd: RawFd,
    // data: Box<[u8]>,
    // // data: NonNull<u8>,
    // data_length: usize,
    // /// number of bytes read/written
    // nbytes_processed: usize,
    // offset: usize,
    // /// Number of EOF (res == 0) received
    // /// Consider EOF reached after 2
    // /// https://github.com/facebook/rocksdb/pull/6441#issuecomment-589843435
    // neof: u8,
    // kind: ReadOrWrite,
    // dispatch_to: Redispatcher<std::io::Result<ReadWriteCompleted>>,

    // Write {
    //     id: RingId,
    //     fd: RawFd,
    //     offset: usize,
    //     buffer_ptr: *const u8,
    //     length: usize,
    // },
    // OpenAt {
    //     path: &'a Path,
    // },
    // TimeOut {
    //     spec: &'a mut timespec,
    // },
    #[cfg_attr(not(test), allow(dead_code))]
    NoOp,
}

impl Debug for Operation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReadWrite {
                id,
                fd,
                offset,
                buffer,
                kind,
                nbytes_processed,
                neof,
                dispatch_to,
            } => f
                .debug_struct("ReadWrite")
                .field("id", id)
                .field("fd", fd)
                .field("offset", offset)
                .field("buffer", &buffer.len())
                .field("kind", kind)
                .field("nbytes", nbytes_processed)
                .field("neof", neof)
                .field("dispatch_to", dispatch_to)
                .finish(),
            Self::ReadSome { id, fd, offset, buffer, dispatch_to } => f
                .debug_struct("ReadSome")
                .field("id", id)
                .field("fd", fd)
                .field("offset", offset)
                .field("buffer", &buffer.len())
                .field("dispatch_to", dispatch_to)
                .finish(),
            Self::Recvmsg { id, fd, data, dispatch_to } => f
                .debug_struct("Recvmsg")
                .field("id", id)
                .field("fd", fd)
                .field("data", data)
                .field("dispatch_to", dispatch_to)
                .finish(),
            Self::Sendmsg { id, fd, data, dispatch_to } => f
                .debug_struct("Recvmsg")
                .field("id", id)
                .field("fd", fd)
                .field("data", data)
                .field("dispatch_to", dispatch_to)
                .finish(),
            Self::Accept { id, fd, dispatch_to } => f
                .debug_struct("Accept")
                .field("id", id)
                .field("fd", fd)
                .field("dispatch_to", dispatch_to)
                .finish(),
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
            Self::Cancel { id, target } => f
                .debug_struct("Cancel")
                .field("id", id)
                .field("target", target)
                .finish(),
            Self::CancelAll { id } => f.debug_struct("CancelAll").field("id", id).finish(),
            Self::PollRemove { id, target } => f
                .debug_struct("PollRemove")
                .field("id", id)
                .field("target", target)
                .finish(),
            Self::NoOp => write!(f, "NoOp"),
        }
    }
}

impl Operation {
    pub(super) fn id(&self) -> Option<RingId> {
        match self {
            Operation::ReadWrite { id, .. } => Some(*id),
            Operation::ReadSome { id, .. } => Some(*id),
            Operation::NoOp => None,
            Operation::Recvmsg { id, .. } => Some(*id),
            Operation::Sendmsg { id, .. } => Some(*id),
            Operation::Accept { id, .. } => Some(*id),
            Operation::Poll { id, .. } => Some(*id),
            Operation::PollOut { id, .. } => Some(*id),
            Operation::Cancel { id, .. } => Some(*id),
            Operation::CancelAll { id } => Some(*id),
            Operation::PollRemove { id, .. } => Some(*id),
        }
    }

    pub(super) fn is_cancellation(&self) -> bool {
        matches!(
            self,
            Operation::Cancel { .. } | Operation::CancelAll { .. } | Operation::PollRemove { .. }
        )
    }
}

impl SubmissionQueueEntry {
    fn apply_operation(&mut self, op: &Operation) {
        // TODO: Remove this
        *self = Self::default(); // zero-ing entry

        match op {
            // Operation::RegisterFiles {
            //     id,
            //     files,
            //     link_next,
            // } => {
            //     self.opcode = IORING_OP_FILES_UPDATE;
            //     self.fd = -1;
            //     self.addr_splice_off_in = files.as_ptr() as u64;
            //     self.off_addr2 = 0;
            //     self.len = files.len() as u32;
            //     self.user_data = id.into();
            //     self.sqe_flags.set(SqeFlags::IOSQE_IO_LINK, link_next);
            //     //self.flags.rw_flags.set(RWFlags::IOSQE_IO_LINK, link_next);
            // }
            // Operation::ReadFixed {
            //     fd,
            //     offset,
            //     length,
            //     buf_index,
            // } => {
            //     self.fd = fd;
            //     self.opcode = IORING_OP_READ_FIXED;
            //     self.off_addr2 = offset as u64;
            //     // self.addr_splice_off_in = iovecs.as_ptr() as u64;
            //     self.buf_index = buf_index;
            //     self.len = length as u32;
            // }
            Operation::ReadWrite {
                id,
                fd,
                offset,
                // buffer: data,
                // buffer_ptr,
                // length,
                kind,
                buffer,
                nbytes_processed,
                neof: _,
                dispatch_to: _,
            } => {
                self.opcode = match kind {
                    ReadOrWrite::Read => IORING_OP_READ,
                    ReadOrWrite::Write => IORING_OP_WRITE,
                };
                self.fd = *fd;
                self.off_addr2 = (offset + nbytes_processed) as u64;
                self.addr_splice_off_in = unsafe { buffer.as_ptr().add(*nbytes_processed) } as u64;
                self.len = (buffer.len() - nbytes_processed) as u32;
                self.user_data = id.to_user_data();
            }
            Operation::ReadSome { id, fd, offset, buffer, dispatch_to: _ } => {
                self.opcode = IORING_OP_READ;
                self.fd = *fd;
                self.off_addr2 = *offset as u64;
                self.addr_splice_off_in = buffer.as_ptr() as u64;
                self.len = buffer.len() as u32;
                self.user_data = id.to_user_data();
            }
            // Operation::OpenAt { path } => {
            //     let path = path.to_str().unwrap().as_ptr();
            //     let flags = libc::O_CREAT | libc::O_RDWR;
            //     let mode = libc::S_IRUSR | libc::S_IWUSR | libc::S_IRGRP | libc::S_IROTH;

            //     self.opcode = IORING_OP_OPENAT;
            //     self.fd = libc::AT_FDCWD;
            //     self.addr_splice_off_in = path as u64;
            //     self.flags = flags as u32;
            //     //self.flags.open_flags = flags as u32;
            //     self.len = mode;
            // }
            // Operation::TimeOut { spec } => {
            //     self.opcode = IORING_OP_TIMEOUT;
            //     self.addr_splice_off_in = spec as *mut _ as u64;
            //     self.len = 1;
            // }
            Operation::NoOp => {
                self.opcode = IORING_OP_NOP;
            }
            Operation::Recvmsg { id, fd, data, dispatch_to: _ } => {
                self.opcode = IORING_OP_RECVMSG;
                self.fd = *fd;
                self.addr_splice_off_in = &data.msghdr as *const _ as u64;
                self.flags = libc::MSG_CMSG_CLOEXEC as u32;
                self.user_data = id.to_user_data();
            }
            Operation::Sendmsg { id, fd, data, dispatch_to: _ } => {
                self.opcode = IORING_OP_SENDMSG;
                self.fd = *fd;
                self.addr_splice_off_in = &data.msghdr as *const _ as u64;
                self.flags = libc::MSG_NOSIGNAL as u32;
                self.user_data = id.to_user_data();
            }
            Operation::Accept { id, fd, dispatch_to: _ } => {
                self.opcode = IORING_OP_ACCEPT;
                self.fd = *fd;
                // self.addr_splice_off_in = 0;
                // self.off_addr2 = 0;
                self.flags = libc::SOCK_CLOEXEC as u32;
                self.user_data = id.to_user_data();
            }
            Operation::Poll { id, fd, dispatch_to: _ } => {
                self.opcode = IORING_OP_POLL_ADD;
                self.fd = *fd;
                self.flags = libc::POLLIN as u32;
                self.len = IORING_POLL_ADD_MULTI;
                self.user_data = id.to_user_data();
            }
            Operation::PollOut { id, fd, dispatch_to: _ } => {
                self.opcode = IORING_OP_POLL_ADD;
                self.fd = *fd;
                self.flags = libc::POLLOUT as u32;
                self.len = 0; // one-shot
                self.user_data = id.to_user_data();
            }
            Operation::Cancel { id, target } => {
                self.opcode = IORING_OP_ASYNC_CANCEL;
                self.fd = -1;
                self.addr_splice_off_in = target.to_user_data();
                self.user_data = id.to_user_data();
            }
            Operation::CancelAll { id } => {
                self.opcode = IORING_OP_ASYNC_CANCEL;
                self.fd = -1;
                self.flags = IORING_ASYNC_CANCEL_ALL | IORING_ASYNC_CANCEL_ANY;
                self.user_data = id.to_user_data();
            }
            Operation::PollRemove { id, target } => {
                self.opcode = IORING_OP_POLL_REMOVE;
                self.fd = -1;
                self.addr_splice_off_in = target.to_user_data();
                self.user_data = id.to_user_data();
            }
        }
    }
}

#[derive(Debug)]
pub struct Completed {
    pub id: RingId,
    pub result: i32,
}

impl From<&CompletionQueueEntry> for Completed {
    fn from(e: &CompletionQueueEntry) -> Self {
        Self { id: RingId::from_user_data(e.user_data), result: e.res }
    }
}

struct PendingSlot {
    generation: u32,
    op: Option<Operation>,
    ignored: bool,
}

#[derive(Default)]
pub(super) struct PendingOps {
    slots: Vec<PendingSlot>,
    len: usize,
}

impl PendingOps {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn new() -> Self {
        Self::default()
    }

    fn ensure_slot(&mut self, index: usize) {
        if self.slots.len() <= index {
            self.slots.resize_with(index + 1, || PendingSlot {
                generation: 0,
                op: None,
                ignored: false,
            });
        }
    }

    pub(super) fn insert(&mut self, id: RingId, op: Operation) {
        let index = id.slot_index();
        self.ensure_slot(index);
        let slot = &mut self.slots[index];
        if slot.generation != id.generation() {
            slot.generation = id.generation();
            slot.ignored = false;
        }
        let prev = slot.op.replace(op);
        debug_assert!(prev.is_none(), "duplicate pending op for {id:?}");
        if prev.is_none() {
            self.len += 1;
        }
    }

    pub(super) fn remove(&mut self, id: RingId) -> Option<(Operation, bool)> {
        let slot = self.slots.get_mut(id.slot_index())?;
        if slot.generation != id.generation() {
            return None;
        }
        let op = slot.op.take()?;
        self.len -= 1;
        let ignored = std::mem::take(&mut slot.ignored);
        Some((op, ignored))
    }

    pub(super) fn contains(&self, id: RingId) -> bool {
        self.slots
            .get(id.slot_index())
            .is_some_and(|slot| slot.generation == id.generation() && slot.op.is_some())
    }

    pub(super) fn mark_ignored(&mut self, id: RingId) {
        let index = id.slot_index();
        if index == 0 {
            return;
        }
        self.ensure_slot(index);
        let slot = &mut self.slots[index];
        if slot.op.is_none() && slot.generation != id.generation() {
            slot.generation = id.generation();
        }
        if slot.generation == id.generation() {
            slot.ignored = true;
        }
    }

    pub(super) fn clear_ignored_if_absent(&mut self, id: RingId) {
        if let Some(slot) = self.slots.get_mut(id.slot_index()) {
            if slot.generation == id.generation() && slot.op.is_none() {
                slot.ignored = false;
            }
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(super) fn len(&self) -> usize {
        self.len
    }

    pub(super) fn cancellable_ids(&self) -> Vec<RingId> {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| {
                slot.op
                    .as_ref()
                    .filter(|op| !op.is_cancellation())
                    .map(|_| RingId { slot: index as u32, generation: slot.generation })
            })
            .collect()
    }

    pub(super) fn clear_and_release(&mut self) {
        for (index, slot) in self.slots.iter_mut().enumerate() {
            slot.ignored = false;
            if slot.op.take().is_some() {
                RingId { slot: index as u32, generation: slot.generation }.release();
            }
        }
        self.len = 0;
    }
}

#[allow(dead_code)]
pub enum Submit {
    All,
    None,
    N(u32),
}

impl From<u32> for Submit {
    fn from(n: u32) -> Self {
        Submit::N(n)
    }
}

const SETUP_FLAG_ATTEMPTS: [u32; 3] = [
    IORING_SETUP_SINGLE_ISSUER | IORING_SETUP_DEFER_TASKRUN | IORING_SETUP_TASKRUN_FLAG,
    IORING_SETUP_COOP_TASKRUN | IORING_SETUP_TASKRUN_FLAG,
    0,
];

fn setup_ring_with_fallback(len: u32) -> std::io::Result<(IoUringFd, io_uring_params)> {
    let mut last_err = None;
    for flags in SETUP_FLAG_ATTEMPTS {
        let mut params = io_uring_params { flags, ..io_uring_params::default() };
        match io_uring_setup(len, &mut params) {
            Ok(fd) => return Ok((fd, params)),
            Err(err) if err.raw_os_error() == Some(libc::EINVAL) && flags != 0 => {
                last_err = Some(err);
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.expect("fallback attempt with flags=0 always runs"))
}

#[derive(Debug)]
pub struct IoUring {
    fd: IoUringFd,
    #[allow(dead_code)]
    params: io_uring_params,

    sq_ptr: NonNull<u8>,
    cq_ptr: NonNull<u8>,
    sq_size: u32,
    cq_size: u32,
    sqes_size: u32,

    pub(super) sq_entries: u32,
    sq_mask: u32,
    sq_tail_local: u32,
    sq_head: NonNull<AtomicU32>,
    sq_tail: NonNull<AtomicU32>,
    sq_flags: NonNull<AtomicU32>,
    sqes_ptr: NonNull<SubmissionQueueEntry>,

    pub(super) cq_entries: u32,
    cq_mask: u32,
    cq_head: NonNull<AtomicU32>,
    cq_tail: NonNull<AtomicU32>,
    cqes_ptr: NonNull<CompletionQueueEntry>,
}

impl IoUring {
    pub fn new(len: u32) -> std::io::Result<Self> {
        let (io_ring_fd, params) = setup_ring_with_fallback(len)?;

        display_io_uring_features(params.features);

        if !Self::is_ops_supported(&io_ring_fd)? {
            warn!("Kernel doesn't support our io_uring operations");
            return Err(std::io::ErrorKind::Other.into());
        }

        let features = FeaturesFlags::from_bits_truncate(params.features);
        let has_single_mmap = features.contains(FeaturesFlags::IORING_FEAT_SINGLE_MMAP);

        assert!(features.contains(FeaturesFlags::IORING_FEAT_NODROP));

        let mut sq_ring_size =
            params.sq_off.array + params.sq_entries * std::mem::size_of::<c_uint>() as u32;
        let mut cq_ring_size = params.cq_off.cqes
            + params.cq_entries * std::mem::size_of::<CompletionQueueEntry>() as u32;

        if has_single_mmap {
            if cq_ring_size > sq_ring_size {
                sq_ring_size = cq_ring_size;
            }
            cq_ring_size = sq_ring_size;
        }

        let sq_ring_ptr = mmap(&io_ring_fd, sq_ring_size, IORING_OFF_SQ_RING)?;

        unsafe {
            // Let's write `array` values now.
            // Each value is an index in `sqes`.
            // Our implementation won't modify them and the kernel too.
            // https://github.com/torvalds/linux/blob/71c5f03154ac1cb27423b984743ccc2f5d11d14d/fs/io_uring.c#L274
            let array_ptr = (sq_ring_ptr.as_ptr() as *mut u8).add(params.sq_off.array as usize);
            let array_ptr = array_ptr as *mut u32;

            for index in 0..params.sq_entries {
                array_ptr.add(index as usize).write(index);
            }
        }

        let cq_ring_ptr = if has_single_mmap {
            sq_ring_ptr
        } else {
            match mmap(&io_ring_fd, cq_ring_size, IORING_OFF_CQ_RING) {
                Ok(ptr) => ptr,
                Err(e) => {
                    munmap(sq_ring_ptr, sq_ring_size).unwrap();
                    return Err(e);
                }
            }
        };

        let sqes_size = params.sq_entries * std::mem::size_of::<SubmissionQueueEntry>() as u32;
        let sqes = match mmap(&io_ring_fd, sqes_size, IORING_OFF_SQES) {
            Ok(ptr) => ptr,
            Err(e) => {
                munmap(sq_ring_ptr, sq_ring_size).unwrap();
                if sq_ring_ptr != cq_ring_ptr {
                    munmap(cq_ring_ptr, cq_ring_size).unwrap();
                }
                return Err(e);
            }
        };

        let (sq_head, sq_tail, sq_flags, sq_entries, sq_mask, sq_tail_local) = unsafe {
            let sq_ptr = sq_ring_ptr.as_ptr() as *const u8;
            let head = sq_ptr.add(params.sq_off.head as usize) as *mut AtomicU32;
            let tail = sq_ptr.add(params.sq_off.tail as usize) as *mut AtomicU32;
            let flags = sq_ptr.add(params.sq_off.flags as usize) as *mut AtomicU32;
            let entries = *(sq_ptr.add(params.sq_off.ring_entries as usize) as *const u32);
            let mask = *(sq_ptr.add(params.sq_off.ring_mask as usize) as *const u32);
            let tail_local = (*tail).load(Relaxed);

            (head, tail, flags, entries, mask, tail_local)
        };

        let (cq_head, cq_tail, cq_entries, cq_mask, cqes_ptr) = unsafe {
            let cq_ptr = cq_ring_ptr.as_ptr() as *const u8;
            let head = cq_ptr.add(params.cq_off.head as usize) as *mut AtomicU32;
            let tail = cq_ptr.add(params.cq_off.tail as usize) as *mut AtomicU32;
            let entries = *(cq_ptr.add(params.cq_off.ring_entries as usize) as *const u32);
            let mask = *(cq_ptr.add(params.cq_off.ring_mask as usize) as *const u32);
            let cqes_ptr = cq_ptr.add(params.cq_off.cqes as usize) as *mut CompletionQueueEntry;

            (head, tail, entries, mask, cqes_ptr)
        };

        Ok(IoUring {
            fd: io_ring_fd,
            sq_ptr: sq_ring_ptr,
            cq_ptr: cq_ring_ptr,
            sq_size: sq_ring_size,
            cq_size: cq_ring_size,
            sqes_ptr: sqes,
            sqes_size,
            params,
            sq_mask,
            sq_entries,
            sq_tail_local,
            sq_tail: NonNull::new(sq_tail).unwrap(),
            sq_head: NonNull::new(sq_head).unwrap(),
            sq_flags: NonNull::new(sq_flags).unwrap(),
            cq_entries,
            cq_mask,
            cq_tail: NonNull::new(cq_tail).unwrap(),
            cq_head: NonNull::new(cq_head).unwrap(),
            cqes_ptr: NonNull::new(cqes_ptr).unwrap(),
        })
    }

    fn is_ops_supported(fd: &IoUringFd) -> std::io::Result<bool> {
        let mut probe = io_uring_probe::default();
        io_uring_register(
            fd,
            IORING_REGISTER_PROBE,
            &mut probe as *mut io_uring_probe as *mut _,
            0,
        )?;

        Ok(probe.last_op >= IORING_OP_WRITE)
    }

    #[allow(dead_code)]
    pub(super) fn features(&self) -> FeaturesFlags {
        FeaturesFlags::from_bits_truncate(self.params.features)
    }

    #[allow(dead_code)]
    pub(super) fn register_files(&self, files: &[i32]) -> std::io::Result<()> {
        io_uring_register(
            &self.fd,
            IORING_REGISTER_FILES,
            files.as_ptr() as *mut _,
            files.len() as u32,
        )
    }

    /// Update a single entry
    #[allow(dead_code)]
    pub(super) fn register_file_update(&self, files: &[i32], offset: usize) -> std::io::Result<()> {
        let update =
            io_uring_files_update { offset: offset as u32, resv: 0, fds: files.as_ptr() as u64 };
        io_uring_register(
            &self.fd,
            IORING_REGISTER_FILES_UPDATE,
            &update as *const _ as *mut _,
            files.len() as u32,
        )
    }

    #[allow(dead_code)]
    pub(super) fn register_files_update(&self, files: &[i32]) -> std::io::Result<()> {
        let update = io_uring_files_update { offset: 0, resv: 0, fds: files.as_ptr() as u64 };
        io_uring_register(
            &self.fd,
            IORING_REGISTER_FILES_UPDATE,
            &update as *const _ as *mut _,
            files.len() as u32,
        )
    }

    #[allow(dead_code)]
    pub(super) fn unregister_files(&self) -> std::io::Result<()> {
        io_uring_register(&self.fd, IORING_UNREGISTER_FILES, std::ptr::null_mut(), 0)
    }

    fn sq_refs(&self) -> (&AtomicU32, &AtomicU32) {
        unsafe { (&*self.sq_head.as_ptr(), &*self.sq_tail.as_ptr()) }
    }

    fn cq_refs(&self) -> (&AtomicU32, &AtomicU32) {
        unsafe { (&*self.cq_head.as_ptr(), &*self.cq_tail.as_ptr()) }
    }

    pub(super) fn sq_has_taskrun(&self) -> bool {
        let flags = unsafe { self.sq_flags.as_ref().load(Relaxed) };
        (flags & SqFlags::IORING_SQ_TASKRUN.bits()) != 0
    }

    /// Number of entries pushed by us, waiting to be read by the kernel
    pub(super) fn sq_pending(&self) -> u32 {
        let (head_ref, _) = self.sq_refs();

        let head = head_ref.load(Acquire);
        let tail = self.sq_tail_local;

        tail.wrapping_sub(head)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn push_entry(&mut self, op: Operation) -> Result<(), Operation> {
        let (head_ref, _) = self.sq_refs();

        let head = head_ref.load(Acquire);
        let tail = self.sq_tail_local;

        if tail == head.wrapping_add(self.sq_entries) {
            return Err(op);
        }

        let index = tail & self.sq_mask;
        assert!(index < self.sq_entries);

        // Safety:
        // The index doesn't go past sq_entries
        let entry = unsafe {
            let sqes = self.sqes_ptr.as_ptr() as *mut SubmissionQueueEntry;
            &mut *sqes.add(index as usize)
        };
        entry.apply_operation(&op);

        self.sq_tail_local = tail.wrapping_add(1);

        Ok(())
    }

    pub(super) fn push_entries<F>(&mut self, mut fun: F, pending: &mut PendingOps) -> usize
    where
        F: FnMut() -> Option<Operation>,
    {
        let (head_ref, _) = self.sq_refs();

        let head = head_ref.load(Acquire);
        let mut tail = self.sq_tail_local;
        let mask = self.sq_mask;
        let end = head.wrapping_add(self.sq_entries);

        let mut npushed = 0;

        while tail != end {
            let Some(op) = fun() else { break };

            // Safety:
            // The index doesn't go past sq_entries
            assert!((tail & mask) < self.sq_entries);
            let entry = unsafe {
                let sqes = self.sqes_ptr.as_ptr() as *mut SubmissionQueueEntry;
                &mut *sqes.add((tail & mask) as usize)
            };
            entry.apply_operation(&op);

            if let Some(id) = op.id() {
                pending.insert(id, op);
            };

            npushed += 1;
            tail = tail.wrapping_add(1);
        }

        self.sq_tail_local = tail;

        npushed
    }

    pub(super) fn submit<S: Into<Submit>>(&self, n: S) -> std::io::Result<()> {
        let (head_ref, tail_ref) = self.sq_refs();
        let submit = n.into();

        let head = head_ref.load(Acquire);
        let tail = self.sq_tail_local;

        // These might wrap around
        let pending = tail.wrapping_sub(head);

        let to_submit = match submit {
            Submit::All => pending,
            Submit::N(n) => n.min(pending),
            Submit::None => 0,
        };
        let taskrun = self.sq_has_taskrun();

        if to_submit > 0 {
            tail_ref.store(tail, Release);
        }
        if to_submit > 0 || taskrun {
            let flags =
                if taskrun { EnterFlags::IORING_ENTER_GETEVENTS } else { EnterFlags::empty() };
            io_uring_enter(&self.fd, to_submit, 0, flags)?;
        }

        Ok(())
    }

    pub(super) fn pop(&self) -> Option<Completed> {
        let (head_ref, tail_ref) = self.cq_refs();

        let tail = tail_ref.load(Acquire);
        let head = head_ref.load(Relaxed);

        if tail == head {
            return None;
        }

        let index = head & self.cq_mask;
        assert!(index < self.cq_entries);

        // Safety:
        // The index doesn't go past cq_entries
        let entry = unsafe {
            let cqes = self.cqes_ptr.as_ptr() as *const CompletionQueueEntry;
            Completed::from(&*cqes.add(index as usize))
        };

        // Atomic: The entry must be read before modifying the head
        head_ref.store(head.wrapping_add(1), Release);

        Some(entry)
    }

    /// Wait for completion, and submit at the same time
    #[allow(clippy::unnecessary_unwrap)]
    pub(super) fn wait_pop(&self) -> std::io::Result<Completed> {
        loop {
            let completed = self.pop();
            let nto_submit = self.sq_pending();
            let taskrun = self.sq_has_taskrun();

            if nto_submit == 0 && !taskrun && completed.is_some() {
                return Ok(completed.unwrap());
            }

            let (min_complete, enter_flags) = match completed.is_some() {
                true => (
                    0,
                    if taskrun { EnterFlags::IORING_ENTER_GETEVENTS } else { EnterFlags::empty() },
                ),
                false => (1, EnterFlags::IORING_ENTER_GETEVENTS),
            };

            if nto_submit > 0 {
                let (_head_ref, tail_ref) = self.sq_refs();
                tail_ref.store(self.sq_tail_local, Release);
            }

            io_uring_enter(&self.fd, nto_submit, min_complete, enter_flags)?;

            if let Some(completed) = completed {
                return Ok(completed);
            };
        }
    }

    /// Wait for a completion up to `timeout`, returning `Ok(None)` if the timeout expires.
    pub(super) fn wait_pop_timeout(
        &self,
        timeout: std::time::Duration,
    ) -> std::io::Result<Option<Completed>> {
        let completed = self.pop();
        let nto_submit = self.sq_pending();
        let taskrun = self.sq_has_taskrun();

        if nto_submit == 0 && !taskrun && completed.is_some() {
            return Ok(completed);
        }

        if nto_submit > 0 {
            let (_head_ref, tail_ref) = self.sq_refs();
            tail_ref.store(self.sq_tail_local, Release);
        }

        if completed.is_some() {
            let flags =
                if taskrun { EnterFlags::IORING_ENTER_GETEVENTS } else { EnterFlags::empty() };
            io_uring_enter(&self.fd, nto_submit, 0, flags)?;
            return Ok(completed);
        }

        let got_event = io_uring_enter_timeout(
            &self.fd,
            nto_submit,
            1,
            EnterFlags::IORING_ENTER_GETEVENTS,
            timeout,
        )?;
        if !got_event {
            return Ok(self.pop());
        }
        Ok(self.pop())
    }

    /// Number of entries pushed by the kernel, but not yet read by us
    pub(super) fn cq_pending(&self) -> u32 {
        let (head_ref, tail_ref) = self.cq_refs();

        let tail = tail_ref.load(Acquire);
        let head = head_ref.load(Relaxed);

        tail.wrapping_sub(head)
    }

    #[cfg(test)]
    pub(super) fn raw_fd(&self) -> RawFd {
        self.fd.0
    }
}

impl Drop for IoUring {
    fn drop(&mut self) {
        // Harvest completions that are already queued, then unmap, then close.
        // liburing's io_uring_queue_exit uses the same unmap-then-close order.
        // In-flight operations must already have been cancelled: waiting here
        // could block on a poll that will never fire.
        let pending = self.sq_pending();
        let taskrun = self.sq_has_taskrun();
        if pending > 0 {
            let (_head_ref, tail_ref) = self.sq_refs();
            tail_ref.store(self.sq_tail_local, Release);
        }
        if pending > 0 || taskrun {
            let _ = io_uring_enter(&self.fd, pending, 0, EnterFlags::IORING_ENTER_GETEVENTS);
        }
        while self.pop().is_some() {}

        let _ = munmap(self.sqes_ptr, self.sqes_size);
        let _ = munmap(self.sq_ptr, self.sq_size);
        if self.sq_ptr != self.cq_ptr {
            let _ = munmap(self.cq_ptr, self.cq_size);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{io::Write, iter::repeat_with, os::fd::AsRawFd};

    use crate::io_uring::types::{
        timespec, IORING_SETUP_DEFER_TASKRUN, IORING_SETUP_SINGLE_ISSUER, IORING_SETUP_TASKRUN_FLAG,
    };

    use super::{IoUring, Operation, RingId, Submit, SETUP_FLAG_ATTEMPTS};

    static_assertions::assert_not_impl_any!(IoUring: Send, Sync);

    fn kernel_major_minor() -> Option<(u32, u32)> {
        let mut uts = unsafe { std::mem::zeroed::<libc::utsname>() };
        if unsafe { libc::uname(&mut uts) } != 0 {
            return None;
        }
        let release = unsafe { std::ffi::CStr::from_ptr(uts.release.as_ptr()) }
            .to_str()
            .ok()?;
        let parse_leading = |s: &str| -> Option<u32> {
            let digits_len = s.bytes().take_while(|b| b.is_ascii_digit()).count();
            if digits_len == 0 {
                return None;
            }
            s[..digits_len].parse().ok()
        };
        let mut parts = release.split('.');
        let major = parse_leading(parts.next()?)?;
        let minor = parse_leading(parts.next()?)?;
        Some((major, minor))
    }

    #[test]
    fn io_uring_enables_defer_taskrun_on_supported_kernel() {
        let Ok(mut ring) = IoUring::new(16) else {
            return;
        };
        assert!(SETUP_FLAG_ATTEMPTS.contains(&ring.params.flags));
        if let Some((major, minor)) = kernel_major_minor() {
            if (major, minor) >= (6, 1) {
                assert_eq!(
                    ring.params.flags,
                    IORING_SETUP_SINGLE_ISSUER
                        | IORING_SETUP_DEFER_TASKRUN
                        | IORING_SETUP_TASKRUN_FLAG
                );
            }
        }
        let _ = &mut ring;
    }

    #[test]
    fn submit_flushes_sq_taskrun_completions_without_blocking() {
        let Ok(mut ring) = IoUring::new(16) else {
            return;
        };
        let (rx, mut tx) = std::os::unix::net::UnixStream::pair().unwrap();
        let id = RingId::fresh();
        ring.push_entry(Operation::Poll {
            id,
            fd: rx.as_raw_fd(),
            dispatch_to: crate::runner::Redispatcher::None,
        })
        .unwrap();
        ring.submit(Submit::All).unwrap();

        tx.write_all(&[1]).unwrap();
        if (ring.params.flags & IORING_SETUP_DEFER_TASKRUN) != 0 {
            assert!(ring.sq_has_taskrun());
            assert!(ring.pop().is_none());
        }

        ring.submit(Submit::All).unwrap();
        let completed = ring
            .pop()
            .expect("submit must flush SQ_TASKRUN completion without blocking in wait_pop");
        assert_eq!(completed.id, id);
        id.release();
    }

    #[test]
    fn simple() {
        let mut iou = match IoUring::new(4) {
            Ok(iou) => iou,
            Err(_) => return, // not supported
        };

        iou.push_entry(Operation::NoOp).unwrap();
        iou.push_entry(Operation::NoOp).unwrap();
        iou.push_entry(Operation::NoOp).unwrap();
        iou.push_entry(Operation::NoOp).unwrap();
        iou.push_entry(Operation::NoOp).unwrap_err();

        iou.submit(Submit::All).unwrap();

        iou.push_entry(Operation::NoOp).unwrap();
        iou.push_entry(Operation::NoOp).unwrap();

        iou.submit(Submit::All).unwrap();

        iou.push_entry(Operation::NoOp).unwrap();
        iou.push_entry(Operation::NoOp).unwrap();
        iou.push_entry(Operation::NoOp).unwrap();
        iou.push_entry(Operation::NoOp).unwrap();
        iou.push_entry(Operation::NoOp).unwrap_err();
    }

    #[test]
    fn multiple() {
        let mut iou = match IoUring::new(4) {
            Ok(iou) => iou,
            Err(_) => return, // not supported
        };

        let mut pending = Default::default();

        let mut iter = repeat_with(|| Operation::NoOp).take(4);
        let n = iou.push_entries(|| iter.next(), &mut pending);
        assert_eq!(n, 4);

        let n = iou.push_entries(|| Some(Operation::NoOp), &mut pending);
        assert_eq!(n, 0);
    }

    #[test]
    fn pop() {
        let mut iou = match IoUring::new(4) {
            Ok(iou) => iou,
            Err(_) => return, // not supported
        };

        let mut pending = Default::default();

        let mut iter = repeat_with(|| Operation::NoOp).take(4);
        let n = iou.push_entries(|| iter.next(), &mut pending);
        assert_eq!(n, 4);
        iou.submit(Submit::All).unwrap();

        assert!(iou.cq_pending() > 0);

        iou.pop().unwrap();
        iou.pop().unwrap();
        iou.pop().unwrap();
        iou.pop().unwrap();
        assert!(iou.pop().is_none());

        let _spec = timespec {
            tv_sec: 0,
            tv_nsec: 100000000, // 0,1 sec
        };

        // iou.push_entry(Operation::TimeOut { spec: &mut spec })
        //     .unwrap();
        // iou.submit(Submit::All).unwrap();

        // assert!(iou.pop().is_none());

        // let val = iou.wait_pop().unwrap();
        // assert_eq!(val.result, -libc::ETIME);

        // iou.push_entry(Operation::NoOp).unwrap();
        // iou.push_entry(Operation::NoOp).unwrap();
        // iou.submit(Submit::All).unwrap();
        // iou.submit(Submit::All).unwrap();

        // std::thread::sleep(std::time::Duration::from_millis(100));

        // let _ = iou.wait_pop().unwrap();
        // let val = iou.wait_pop().unwrap();

        // println!("val={:?}", val);
        // println!("iou={:#?}", iou);
    }

    // #[test]
    // fn register_files() {
    //     let mut iou = match IoUring::new(4) {
    //         Ok(iou) => iou,
    //         Err(_) => return, // not supported
    //     };

    //     let temp_file = mktemp::Temp::new_file().unwrap();
    //     let fd = std::fs::OpenOptions::new()
    //         .write(true)
    //         .create(true)
    //         .read(true)
    //         .open(&temp_file)
    //         .unwrap();

    //     let registered_files = vec![-1; 512];
    //     let err = iou.register_files(&registered_files);

    //     if err.is_err() {
    //         return;
    //     }

    //     let files = vec![fd.as_raw_fd()];

    //     iou.push_entry(Operation::RegisterFiles {
    //         id: 101.into(),
    //         files: files.as_slice(),
    //         link_next: false,
    //     })
    //     .unwrap();
    //     iou.submit(Submit::All).unwrap();

    //     let completed = iou.wait_pop().unwrap();

    //     assert_eq!(completed.result, 1);

    //     println!("completed={:?}", completed);
    // }
}

#[cfg(test)]
mod ring_id_tests {
    use super::*;

    #[test]
    fn released_slot_is_reused_with_a_higher_generation_and_distinct_user_data() {
        let mut pool = RingSlotPool::new();
        let a = pool.alloc();
        pool.release(a);
        let b = pool.alloc();

        assert_eq!(a.slot_index(), b.slot_index());
        assert!(b.generation() > a.generation());
        assert_ne!(a.to_user_data(), b.to_user_data());

        let cqe_a = CompletionQueueEntry { user_data: a.to_user_data(), res: 42, flags: 0 };
        let cqe_b = CompletionQueueEntry { user_data: b.to_user_data(), res: 7, flags: 0 };
        let comp_a = Completed::from(&cqe_a);
        let comp_b = Completed::from(&cqe_b);
        assert_eq!(comp_a.id, a);
        assert_eq!(comp_a.result, 42);
        assert_eq!(comp_b.id, b);
        assert_eq!(comp_b.result, 7);
    }

    #[test]
    fn live_slot_is_never_reused_while_occupied() {
        let mut pool = RingSlotPool::new();
        let long_lived = pool.alloc();
        for _ in 0..1_000 {
            let transient = pool.alloc();
            assert_ne!(transient, long_lived);
            assert_ne!(transient.slot_index(), long_lived.slot_index());
            pool.release(transient);
        }
        assert_eq!(pool.generations.len(), 3);
    }

    #[test]
    fn stale_generation_does_not_remove_or_clear_reused_slot() {
        let mut pending = PendingOps::new();
        let stale = RingId { slot: 1, generation: 1 };
        let live = RingId { slot: 1, generation: 2 };

        pending
            .insert(live, Operation::Accept { id: live, fd: -1, dispatch_to: Redispatcher::None });
        pending.mark_ignored(live);
        assert!(pending.contains(live));
        assert!(!pending.contains(stale));

        assert!(pending.remove(stale).is_none());
        pending.clear_ignored_if_absent(stale);

        let (op, ignored) = pending.remove(live).expect("live op must remain intact");
        assert!(matches!(op, Operation::Accept { .. }));
        assert!(ignored);
        assert!(pending.is_empty());
    }

    #[test]
    fn mark_ignored_before_insert_is_preserved_for_same_generation_and_cleared_for_new() {
        let mut pending = PendingOps::new();
        let id = RingId { slot: 2, generation: 5 };
        pending.mark_ignored(id);
        pending.insert(id, Operation::Accept { id, fd: -1, dispatch_to: Redispatcher::None });

        let (_, ignored) = pending.remove(id).expect("op inserted after mark_ignored");
        assert!(ignored);

        // Now mark_ignored for generation 5 when absent, then insert generation 6:
        // ignored must be cleared for the newer generation.
        pending.mark_ignored(id);
        let newer = RingId { slot: 2, generation: 6 };
        pending.insert(
            newer,
            Operation::Accept { id: newer, fd: -1, dispatch_to: Redispatcher::None },
        );
        let (_, ignored) = pending.remove(newer).expect("newer generation inserted");
        assert!(!ignored);
    }

    #[test]
    fn double_release_and_invalid_release_are_no_ops() {
        let mut pool = RingSlotPool::new();
        pool.release(RingId::INVALID);
        assert!(pool.free.is_empty());
        assert_eq!(pool.generations, vec![0]);

        let id = pool.alloc();
        let gen_before = id.generation();
        pool.release(id);
        assert_eq!(pool.free, vec![id.slot]);
        assert_eq!(pool.generations[id.slot_index()], gen_before + 1);

        // Second release of the same stale id must do nothing.
        pool.release(id);
        assert_eq!(pool.free, vec![id.slot]);
        assert_eq!(pool.generations[id.slot_index()], gen_before + 1);

        // Out-of-bounds slot is also a no-op.
        pool.release(RingId { slot: 99, generation: 1 });
        assert_eq!(pool.free, vec![id.slot]);
    }
}
