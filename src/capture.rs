//! Shared lifecycle and capture queue (SHM readback or GPU copy into a dma-buf) for both
//! screenshot protocols. The dma-buf side is in `capture_dmabuf` (ARCHITECTURE.md 5.8).
//!
//! Output and toplevel copies record pixels, damage, and completion here. Screencopy and
//! ext-image-copy-capture copy the output framebuffer in the output's encoding and do not
//! convert those pixels. A painted screencopy
//! can blend the cursor into its own buffer. This registry also tracks which
//! protocol objects must stop when an output, toplevel, or pointer disappears, and completes each
//! queued copy once. The five capture globals are advertised at their implemented versions. Hyprland's screencopy
//! permission prompt is intentionally not copied.

use std::{
    collections::{BTreeMap, BTreeSet},
    os::fd::OwnedFd,
    rc::Rc,
};

use crate::{
    clients::{Client, ClientAction, ClientDispatcher, ClientId, Resolved},
    protocol_generated::{
        ExtForeignToplevelHandleV1Id, ExtForeignToplevelListV1Id, ExtImageCopyCaptureFrameV1Id,
        ExtImageCopyCaptureSessionV1Id, WlBufferId, WlOutputId, WlPointerId, WlSurfaceId,
        ZwlrForeignToplevelHandleV1Id, ZwlrForeignToplevelManagerV1Id, ZwlrScreencopyFrameV1Id,
    },
    region::RectI,
    runner::Dispatcher,
    seats::SeatId,
    state::{DrmId, OutputId, State},
    wayland_objects::{
        ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1,
        zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1,
    },
    window::WindowId,
};

/// Stable mapped-toplevel identity. Values are never reused after [`close_toplevel`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct ToplevelKey(u64);

impl ToplevelKey {
    pub fn identifier(self) -> String {
        format!("{:08x}", self.0)
    }
}

/// What an ext session or screencopy frame is capturing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureTarget {
    Output(OutputId),
    Toplevel(ToplevelKey),
}

/// Cursor inclusion is recorded per job. A painted copy can receive the cursor in its own
/// buffer; a hidden copy and the scanout image stay unchanged.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum CaptureCursor {
    Hidden,
    Painted,
}

/// Pixels inside the output framebuffer. Region captures are translated to this space.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CapturePixelRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// What a finished output copy recorded for a later protocol event.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CaptureSample {
    pub rect: CapturePixelRect,
    pub stride: usize,
    pub flags: u32,
    pub tv_sec_hi: u32,
    pub tv_sec_lo: u32,
    pub tv_nsec: u32,
    pub damage: Vec<CapturePixelRect>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CaptureTimestamp {
    pub sec: u64,
    pub nsec: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct CaptureJobId(u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CaptureJobRequest {
    pub target: CaptureTarget,
    pub buffer: Resolved<WlBufferId>,
    pub width: i32,
    pub height: i32,
    pub cursor: CaptureCursor,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CaptureJobStatus {
    /// Parked until the target toplevel commits new content.
    WaitingForDamage,
    Queued,
    /// A dma-buf copy is on the GPU. `CaptureJob::fence` signals when it is done.
    Rendering,
    Written,
    Failed,
}

/// Where a job's pixels go.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CaptureBufferKind {
    /// Written on the CPU from a readback.
    Shm,
    /// Drawn on the GPU by the device that advertised the constraints.
    Dmabuf { device: DrmId },
}

#[derive(Clone, Debug)]
struct CaptureJob {
    buffer: Resolved<WlBufferId>,
    target: CaptureTarget,
    width: i32,
    height: i32,
    cursor: CaptureCursor,
    outputs: Vec<OutputId>,
    status: CaptureJobStatus,
    /// Output framebuffer rect. Absent for a copy that the renderer does not sample.
    pixel_rect: Option<CapturePixelRect>,
    logical_region: Option<(i32, i32, i32, i32)>,
    with_damage: bool,
    kind: CaptureBufferKind,
    /// Fence of a dma-buf copy still on the GPU. `start_capture_fence_waiters` takes it.
    fence: Option<Rc<OwnedFd>>,
    /// The dma-buf could not be used as a render target: ext-image-copy reports
    /// `buffer_constraints`.
    buffer_rejected: bool,
    /// Toplevel commit generation snapshotted when this job entered `Queued`.
    captured_generation: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IconSummary {
    pub name: Option<String>,
    pub sizes: Vec<(u32, u32)>,
}

#[derive(Clone, Debug)]
struct ToplevelRecord {
    closed: bool,
    title: String,
    app_id: String,
    tag: Option<String>,
    description: Option<String>,
    icon: Option<IconSummary>,
    /// Keyboard focus is on this toplevel or one of its popups.
    activated: bool,
    /// `Maximized` bit last sent in `xdg_toplevel.configure`, including the tiled hint.
    maximized: bool,
    fullscreen: bool,
    /// Outputs whose `wl_surface.enter` set currently contains this toplevel.
    outputs: BTreeSet<OutputId>,
    /// Mapped XDG parent. Absent when the parent is unset or not currently mapped.
    parent: Option<ToplevelKey>,
}

/// A client watching mapped toplevels. Ext lists ignore shell, output, and parent updates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToplevelSubscriber {
    ExtList(Resolved<ExtForeignToplevelListV1Id>),
    WlrManager(Resolved<ZwlrForeignToplevelManagerV1Id>),
}

impl ToplevelSubscriber {
    fn client_id(self) -> ClientId {
        match self {
            Self::ExtList(list) => list.client_id(),
            Self::WlrManager(manager) => manager.client_id(),
        }
    }

    fn ext_list(self) -> Option<Resolved<ExtForeignToplevelListV1Id>> {
        match self {
            Self::ExtList(list) => Some(list),
            Self::WlrManager(_) => None,
        }
    }

    fn wlr_manager(self) -> Option<Resolved<ZwlrForeignToplevelManagerV1Id>> {
        match self {
            Self::WlrManager(manager) => Some(manager),
            Self::ExtList(_) => None,
        }
    }

    fn is_finished(self, state: &State) -> bool {
        match self {
            Self::ExtList(list) => list.try_ref(state).is_none_or(|list| list.is_finished()),
            Self::WlrManager(manager) => manager
                .try_ref(state)
                .is_none_or(|manager| manager.is_finished()),
        }
    }
}

/// One `zwlr_foreign_toplevel_handle_v1` created for a manager. `closed` is set when the
/// compositor sends `closed`. Destroying the object removes the slot and keeps the manager's
/// announced entry, so the same toplevel is not announced again.
#[derive(Clone, Copy, Debug)]
struct WlrHandleSlot {
    handle: Resolved<ZwlrForeignToplevelHandleV1Id>,
    manager: Resolved<ZwlrForeignToplevelManagerV1Id>,
    key: ToplevelKey,
    closed: bool,
}

#[derive(Clone, Copy, Debug)]
struct SessionSlot {
    session: Resolved<ExtImageCopyCaptureSessionV1Id>,
    target: CaptureTarget,
    pointer: Option<Resolved<WlPointerId>>,
}

#[derive(Clone, Copy, Debug)]
struct ExtFrameSlot {
    frame: Resolved<ExtImageCopyCaptureFrameV1Id>,
    target: CaptureTarget,
    pointer: Option<Resolved<WlPointerId>>,
    job: Option<CaptureJobId>,
    reported: bool,
}

#[derive(Clone, Copy, Debug)]
struct ScreencopySlot {
    frame: Resolved<ZwlrScreencopyFrameV1Id>,
    output_id: OutputId,
    job: Option<CaptureJobId>,
    reported: bool,
}

#[derive(Clone, Debug)]
enum Pending {
    StopSession(Resolved<ExtImageCopyCaptureSessionV1Id>),
    FailExtFrame(Resolved<ExtImageCopyCaptureFrameV1Id>),
    FinishExtFrame {
        frame: Resolved<ExtImageCopyCaptureFrameV1Id>,
        job: CaptureJobId,
    },
    CursorLeft(Resolved<crate::protocol_generated::ExtImageCopyCaptureCursorSessionV1Id>),
    FailScreencopy(Resolved<ZwlrScreencopyFrameV1Id>),
    FinishScreencopy {
        frame: Resolved<ZwlrScreencopyFrameV1Id>,
        job: CaptureJobId,
    },
    CloseHandle(Resolved<ExtForeignToplevelHandleV1Id>),
    CloseWlrHandle(Resolved<ZwlrForeignToplevelHandleV1Id>),
    Announce {
        key: ToplevelKey,
        title: String,
        app_id: String,
    },
    Retitle {
        key: ToplevelKey,
        title: String,
    },
    Reapp {
        key: ToplevelKey,
        app_id: String,
    },
    /// Full shell state. Ext lists do not send this.
    ShellState {
        key: ToplevelKey,
        activated: bool,
        maximized: bool,
        fullscreen: bool,
    },
    OutputEntered {
        key: ToplevelKey,
        output: OutputId,
    },
    OutputLeft {
        key: ToplevelKey,
        output: OutputId,
    },
    ParentChanged {
        key: ToplevelKey,
        parent: Option<ToplevelKey>,
    },
}

#[derive(Debug, Default)]
pub struct CaptureRegistry {
    next_toplevel: u64,
    toplevels: BTreeMap<ToplevelKey, ToplevelRecord>,
    /// Mapped windows. A new map after unmap gets a new [`ToplevelKey`].
    by_window: BTreeMap<WindowId, ToplevelKey>,
    /// Lists that already received a handle for a key. Destroying that handle does not create
    /// another one until the toplevel is unmapped and mapped again.
    announced: BTreeSet<(Resolved<ExtForeignToplevelListV1Id>, ToplevelKey)>,
    /// wlr managers that already received a handle for a key. Client `destroy` does not
    /// create another handle. A new map after unmap does, because it has a new key.
    wlr_announced: BTreeSet<(Resolved<ZwlrForeignToplevelManagerV1Id>, ToplevelKey)>,
    wlr_handles: Vec<WlrHandleSlot>,
    sessions: Vec<SessionSlot>,
    ext_frames: Vec<ExtFrameSlot>,
    screencopy: Vec<ScreencopySlot>,
    subscribers: Vec<ToplevelSubscriber>,
    handles: Vec<(Resolved<ExtForeignToplevelHandleV1Id>, ToplevelKey)>,
    pending: BTreeMap<ClientId, Vec<Pending>>,
    next_job: u64,
    jobs: BTreeMap<CaptureJobId, CaptureJob>,
    samples: BTreeMap<CaptureJobId, CaptureSample>,
    /// Damage since the previous `with_damage` copy, keyed by client, output, and cursor mode.
    damage: BTreeMap<(ClientId, OutputId, CaptureCursor), ConsumerDamage>,
    /// Same accumulator for a toplevel image. Hidden and painted consumers do not share it.
    toplevel_damage: BTreeMap<(ClientId, ToplevelKey, CaptureCursor), ConsumerDamage>,
    /// Monotonic commit generation per live toplevel, bumped on `WlSurface::commit` when `changed`.
    toplevel_generations: BTreeMap<ToplevelKey, u64>,
}

#[derive(Clone, Debug, Default)]
struct ConsumerDamage {
    started: bool,
    rects: Vec<CapturePixelRect>,
}

impl CaptureRegistry {
    pub(crate) fn track_session(
        &mut self,
        session: Resolved<ExtImageCopyCaptureSessionV1Id>,
        target: CaptureTarget,
        pointer: Option<Resolved<WlPointerId>>,
    ) {
        self.sessions.push(SessionSlot { session, target, pointer });
    }

    pub(crate) fn track_ext_frame(
        &mut self,
        frame: Resolved<ExtImageCopyCaptureFrameV1Id>,
        target: CaptureTarget,
        pointer: Option<Resolved<WlPointerId>>,
    ) {
        self.ext_frames
            .push(ExtFrameSlot { frame, target, pointer, job: None, reported: false });
    }

    pub(crate) fn bind_ext_frame_job(
        &mut self,
        frame: ExtImageCopyCaptureFrameV1Id,
        job: CaptureJobId,
    ) {
        if let Some(slot) = self
            .ext_frames
            .iter_mut()
            .find(|slot| slot.frame.wayland_id() == frame)
        {
            slot.job = Some(job);
        }
    }

    pub(crate) fn track_screencopy(
        &mut self,
        frame: Resolved<ZwlrScreencopyFrameV1Id>,
        output_id: OutputId,
    ) {
        self.screencopy
            .push(ScreencopySlot { frame, output_id, job: None, reported: false });
    }

    pub(crate) fn bind_screencopy_job(
        &mut self,
        frame: ZwlrScreencopyFrameV1Id,
        job: CaptureJobId,
    ) {
        if let Some(slot) = self
            .screencopy
            .iter_mut()
            .find(|slot| slot.frame.wayland_id() == frame)
        {
            slot.job = Some(job);
        }
    }

    pub(crate) fn track_list(&mut self, list: Resolved<ExtForeignToplevelListV1Id>) {
        self.subscribers.push(ToplevelSubscriber::ExtList(list));
    }

    pub(crate) fn track_wlr_manager(&mut self, manager: Resolved<ZwlrForeignToplevelManagerV1Id>) {
        self.subscribers
            .push(ToplevelSubscriber::WlrManager(manager));
    }

    pub(crate) fn track_wlr_handle(
        &mut self,
        handle: Resolved<ZwlrForeignToplevelHandleV1Id>,
        manager: Resolved<ZwlrForeignToplevelManagerV1Id>,
        key: ToplevelKey,
    ) {
        self.wlr_handles
            .push(WlrHandleSlot { handle, manager, key, closed: false });
    }

    pub(crate) fn track_handle(
        &mut self,
        handle: Resolved<ExtForeignToplevelHandleV1Id>,
        key: ToplevelKey,
    ) {
        self.handles.push((handle, key));
    }

    pub(crate) fn forget_session(&mut self, session: Resolved<ExtImageCopyCaptureSessionV1Id>) {
        self.sessions.retain(|slot| slot.session != session);
        self.retain_pending(|item| !matches!(item, Pending::StopSession(id) if *id == session));
    }

    pub(crate) fn forget_ext_frame(&mut self, frame: Resolved<ExtImageCopyCaptureFrameV1Id>) {
        let finished: Vec<CaptureJobId> = self
            .ext_frames
            .iter()
            .filter(|slot| slot.frame == frame)
            .filter_map(|slot| slot.job)
            .filter(|job| {
                self.jobs.get(job).is_some_and(|job| {
                    !matches!(job.status, CaptureJobStatus::Queued | CaptureJobStatus::Rendering)
                })
            })
            .collect();
        for job in finished {
            self.jobs.remove(&job);
            self.samples.remove(&job);
        }
        self.ext_frames.retain(|slot| slot.frame != frame);
        self.retain_pending(|item| !matches!(item, Pending::FailExtFrame(id) if *id == frame));
    }

    pub(crate) fn forget_screencopy(&mut self, frame: Resolved<ZwlrScreencopyFrameV1Id>) {
        let finished: Vec<CaptureJobId> = self
            .screencopy
            .iter()
            .filter(|slot| slot.frame == frame)
            .filter_map(|slot| slot.job)
            .filter(|job| {
                self.jobs.get(job).is_some_and(|job| {
                    !matches!(job.status, CaptureJobStatus::Queued | CaptureJobStatus::Rendering)
                })
            })
            .collect();
        for job in finished {
            self.jobs.remove(&job);
            self.samples.remove(&job);
        }
        self.screencopy.retain(|slot| slot.frame != frame);
        self.retain_pending(|item| !matches!(item, Pending::FailScreencopy(id) if *id == frame));
    }

    pub(crate) fn forget_list(&mut self, list: Resolved<ExtForeignToplevelListV1Id>) {
        self.subscribers
            .retain(|subscriber| subscriber.ext_list() != Some(list));
        self.announced.retain(|(candidate, _)| *candidate != list);
    }

    pub(crate) fn forget_handle(&mut self, handle: Resolved<ExtForeignToplevelHandleV1Id>) {
        self.handles.retain(|(candidate, _)| *candidate != handle);
        self.retain_pending(|item| !matches!(item, Pending::CloseHandle(id) if *id == handle));
    }

    pub(crate) fn forget_wlr_manager(&mut self, manager: Resolved<ZwlrForeignToplevelManagerV1Id>) {
        self.subscribers
            .retain(|subscriber| subscriber.wlr_manager() != Some(manager));
    }

    /// Drop the handle object. The announced entry stays, so this toplevel is not sent again.
    pub(crate) fn forget_wlr_handle(&mut self, handle: Resolved<ZwlrForeignToplevelHandleV1Id>) {
        self.wlr_handles.retain(|slot| slot.handle != handle);
        self.retain_pending(|item| !matches!(item, Pending::CloseWlrHandle(id) if *id == handle));
    }

    /// Drop every capture object and queued event owned by a disconnected client.
    pub fn drop_client(&mut self, client_id: ClientId) {
        self.sessions
            .retain(|slot| slot.session.client_id() != client_id);
        self.ext_frames
            .retain(|slot| slot.frame.client_id() != client_id);
        self.screencopy
            .retain(|slot| slot.frame.client_id() != client_id);
        self.subscribers
            .retain(|subscriber| subscriber.client_id() != client_id);
        self.handles
            .retain(|(handle, _)| handle.client_id() != client_id);
        self.announced
            .retain(|(list, _)| list.client_id() != client_id);
        self.wlr_handles
            .retain(|slot| slot.handle.client_id() != client_id);
        self.wlr_announced
            .retain(|(manager, _)| manager.client_id() != client_id);
        self.jobs
            .retain(|_, job| job.buffer.client_id() != client_id);
        self.samples.retain(|id, _| self.jobs.contains_key(id));
        self.damage.retain(|(client, _, _), _| *client != client_id);
        self.toplevel_damage
            .retain(|(client, _, _), _| *client != client_id);
        self.pending.remove(&client_id);
    }

    pub(crate) fn toplevel_is_open(&self, key: ToplevelKey) -> bool {
        self.toplevels
            .get(&key)
            .is_some_and(|record| !record.closed)
    }

    pub(crate) fn handles_for(
        &self,
        key: ToplevelKey,
    ) -> Vec<Resolved<ExtForeignToplevelHandleV1Id>> {
        self.handles
            .iter()
            .filter(|(_, candidate)| *candidate == key)
            .map(|(handle, _)| *handle)
            .collect()
    }

    fn wlr_handles_for(&self, key: ToplevelKey) -> Vec<WlrHandleSlot> {
        self.wlr_handles
            .iter()
            .copied()
            .filter(|slot| slot.key == key && !slot.closed)
            .collect()
    }

    fn retain_pending(&mut self, mut keep: impl FnMut(&Pending) -> bool) {
        for queue in self.pending.values_mut() {
            queue.retain(|item| keep(item));
        }
        self.pending.retain(|_, queue| !queue.is_empty());
    }

    fn enqueue(&mut self, client_id: ClientId, item: Pending) {
        self.pending.entry(client_id).or_default().push(item);
    }
}

pub(crate) fn target_is_live(state: &State, target: CaptureTarget) -> bool {
    match target {
        CaptureTarget::Output(output_id) => state.outputs.try_get(output_id).is_some(),
        CaptureTarget::Toplevel(key) => state.capture.toplevel_is_open(key),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureQueueError {
    SourceGone,
    Buffer(crate::wayland_objects::wl_buffer::CaptureBufferError),
    /// The destination `wl_buffer` was destroyed before the capture could write it.
    BufferGone,
    BufferBusy,
    EmptyRegion,
    /// The session is protected, so a toplevel image would expose the hidden desktop.
    Protected,
    /// The dma-buf does not fit this source's constraints, or no device can draw it.
    Dmabuf(crate::capture_dmabuf::CaptureDmabufError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureFinish {
    Written,
    Failed,
    AlreadyFinished,
}

/// Current commit generation of a toplevel (0 before any tracked commit).
pub(crate) fn toplevel_generation(capture: &CaptureRegistry, key: ToplevelKey) -> u64 {
    capture.toplevel_generations.get(&key).copied().unwrap_or(0)
}

/// Queue one capture, check its destination, and ask the relevant output for a frame.
///
/// Completion writes the supplied top-left pixels once. A missing source, a second completion, or
/// a buffer that no longer matches fails without writing again.
pub(crate) fn submit_capture(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    request: CaptureJobRequest,
) -> Result<CaptureJobId, CaptureQueueError> {
    submit_capture_inner(state, dispatcher, request, false)
}

fn submit_capture_inner(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    request: CaptureJobRequest,
    wait_for_damage: bool,
) -> Result<CaptureJobId, CaptureQueueError> {
    if !target_is_live(state, request.target) {
        return Err(CaptureQueueError::SourceGone);
    }
    if state.capture.jobs.values().any(|job| {
        matches!(
            job.status,
            CaptureJobStatus::Queued
                | CaptureJobStatus::Rendering
                | CaptureJobStatus::WaitingForDamage
        ) && job.buffer == request.buffer
    }) {
        return Err(CaptureQueueError::BufferBusy);
    }
    let Some(buffer) = request.buffer.try_ref(state) else {
        return Err(CaptureQueueError::BufferGone);
    };
    let content = buffer.content().clone();
    let kind = if content.dmabuf().is_some() {
        let Some(constraints) = crate::capture_dmabuf::dmabuf_constraints(state, request.target)
        else {
            return Err(CaptureQueueError::Dmabuf(
                crate::capture_dmabuf::CaptureDmabufError::NoDevice,
            ));
        };
        crate::capture_dmabuf::validate_capture_dmabuf(
            &content,
            request.width,
            request.height,
            &constraints,
            false,
        )
        .map_err(CaptureQueueError::Dmabuf)?;
        CaptureBufferKind::Dmabuf { device: constraints.drm_id }
    } else {
        content
            .begin_capture_write(request.width, request.height)
            .map_err(CaptureQueueError::Buffer)?;
        CaptureBufferKind::Shm
    };
    let outputs = match (kind, request.target) {
        (CaptureBufferKind::Dmabuf { device }, CaptureTarget::Toplevel(key)) => {
            let Some(output_id) = toplevel_dmabuf_render_output(state, key, device) else {
                return Err(CaptureQueueError::Dmabuf(
                    crate::capture_dmabuf::CaptureDmabufError::NoDevice,
                ));
            };
            if !wait_for_damage {
                crate::drm::request_outputs(state, [output_id], dispatcher);
            }
            vec![output_id]
        }
        (CaptureBufferKind::Shm, CaptureTarget::Toplevel(key)) if wait_for_damage => {
            outputs_for_toplevel(state, key)
        }
        _ => schedule_capture(state, dispatcher, request.target),
    };
    let status =
        if wait_for_damage { CaptureJobStatus::WaitingForDamage } else { CaptureJobStatus::Queued };
    let captured_generation = match request.target {
        CaptureTarget::Toplevel(key) if !wait_for_damage => {
            Some(toplevel_generation(&state.capture, key))
        }
        _ => None,
    };
    state.capture.next_job = state.capture.next_job.saturating_add(1);
    let id = CaptureJobId(state.capture.next_job);
    state.capture.jobs.insert(
        id,
        CaptureJob {
            buffer: request.buffer,
            target: request.target,
            width: request.width,
            height: request.height,
            cursor: request.cursor,
            outputs,
            status,
            pixel_rect: None,
            logical_region: None,
            with_damage: false,
            kind,
            fence: None,
            buffer_rejected: false,
            captured_generation,
        },
    );
    Ok(id)
}

pub(crate) fn capture_job_cursor(state: &State, job_id: CaptureJobId) -> Option<CaptureCursor> {
    state.capture.jobs.get(&job_id).map(|job| job.cursor)
}

pub(crate) fn queued_jobs_for_output(state: &State, output_id: OutputId) -> Vec<CaptureJobId> {
    state
        .capture
        .jobs
        .iter()
        .filter(|(_, job)| {
            job.status == CaptureJobStatus::Queued && job.outputs.contains(&output_id)
        })
        .map(|(id, _)| *id)
        .collect()
}

pub(crate) fn complete_capture(
    state: &mut State,
    job_id: CaptureJobId,
    src: &[u8],
    src_stride: usize,
) -> CaptureFinish {
    let Some(job) = state.capture.jobs.get(&job_id) else {
        return CaptureFinish::AlreadyFinished;
    };
    if job.status != CaptureJobStatus::Queued {
        return CaptureFinish::AlreadyFinished;
    }
    let buffer = job.buffer;
    let width = job.width;
    let height = job.height;
    let target = job.target;
    if !target_is_live(state, target) {
        if let Some(job) = state.capture.jobs.get_mut(&job_id) {
            job.status = CaptureJobStatus::Failed;
        }
        return CaptureFinish::Failed;
    }
    let written = buffer.try_ref(state).is_some_and(|buffer| {
        buffer
            .content()
            .begin_capture_write(width, height)
            .and_then(|write| write.write_top_left(src, src_stride))
            .is_ok()
    });
    if let Some(job) = state.capture.jobs.get_mut(&job_id) {
        job.status = if written { CaptureJobStatus::Written } else { CaptureJobStatus::Failed };
    }
    if written {
        CaptureFinish::Written
    } else {
        CaptureFinish::Failed
    }
}

pub(crate) fn fail_capture(state: &mut State, job_id: CaptureJobId) -> CaptureFinish {
    let Some(job) = state.capture.jobs.get_mut(&job_id) else {
        return CaptureFinish::AlreadyFinished;
    };
    if job.status != CaptureJobStatus::Queued {
        return CaptureFinish::AlreadyFinished;
    }
    job.status = CaptureJobStatus::Failed;
    CaptureFinish::Failed
}

/// A dma-buf copy's fence signaled (`ok`) or could not be waited on. Publishes the frame.
pub(crate) fn finish_dmabuf_capture(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    job_id: CaptureJobId,
    ok: bool,
) {
    let Some(job) = state.capture.jobs.get_mut(&job_id) else {
        return;
    };
    if job.status != CaptureJobStatus::Rendering {
        return;
    }
    job.status = if ok { CaptureJobStatus::Written } else { CaptureJobStatus::Failed };
    job.fence = None;
    publish_screencopy(state, dispatcher);
    publish_ext_frames(state, dispatcher);
}

/// Start one fence waiter for every dma-buf copy whose fence nobody polls yet.
pub(crate) fn start_capture_fence_waiters(state: &mut State, dispatcher: &mut Dispatcher) {
    let mut waits = Vec::new();
    for (job_id, job) in state.capture.jobs.iter_mut() {
        if job.status != CaptureJobStatus::Rendering {
            continue;
        }
        let Some(fence) = job.fence.take() else {
            continue;
        };
        match fence.try_clone() {
            Ok(fence) => waits.push((*job_id, fence)),
            Err(error) => {
                log::warn!("capture fence dup failed ({error}); waiting on the CPU");
                if let Err(error) =
                    crate::sync::wait_sync_file_cpu(std::os::fd::AsFd::as_fd(&*fence))
                {
                    log::warn!("capture fence CPU wait failed: {error}");
                }
                job.status = CaptureJobStatus::Written;
            }
        }
    }
    for (job_id, fence) in waits {
        let waiter_id = crate::capture_dmabuf::fresh_fence_waiter_id();
        dispatcher.start_model(
            waiter_id,
            crate::capture_dmabuf::CaptureFenceWaiter::new(waiter_id, job_id, fence),
        );
    }
}

fn fail_queued_jobs(state: &mut State, target: CaptureTarget) {
    for job in state.capture.jobs.values_mut() {
        if matches!(job.status, CaptureJobStatus::Queued | CaptureJobStatus::WaitingForDamage)
            && job.target == target
        {
            job.status = CaptureJobStatus::Failed;
        }
    }
}

fn schedule_capture(
    state: &State,
    dispatcher: &mut Dispatcher,
    target: CaptureTarget,
) -> Vec<OutputId> {
    match target {
        CaptureTarget::Output(output_id) => {
            crate::drm::request_outputs(state, [output_id], dispatcher);
            vec![output_id]
        }
        CaptureTarget::Toplevel(key) => {
            let outputs = outputs_for_toplevel(state, key);
            if outputs.is_empty() {
                crate::drm::request_active_output(state, dispatcher);
            } else {
                crate::drm::request_outputs(state, outputs.iter().copied(), dispatcher);
            }
            outputs
        }
    }
}

fn window_for_toplevel_key(state: &State, key: ToplevelKey) -> Option<WindowId> {
    state
        .capture
        .by_window
        .iter()
        .find(|(_, candidate)| **candidate == key)
        .map(|(window, _)| *window)
}

fn outputs_for_toplevel(state: &State, key: ToplevelKey) -> Vec<OutputId> {
    let Some(window) = window_for_toplevel_key(state, key) else {
        return Vec::new();
    };
    let Some(surface) = state.window_root_surface(window) else {
        return Vec::new();
    };
    let Some(bounds) = surface
        .try_ref(state)
        .and_then(|surface| surface.global_logical_bounds())
    else {
        return Vec::new();
    };
    state.outputs_intersecting_rect(bounds)
}

/// Output that renders a dma-buf toplevel copy: one the toplevel is on, of `device`, else
/// any enabled and powered output of `device`. Its scanout is never sampled; only the
/// device matters. Powered matters: `render_frame` does nothing for an unlit output.
pub(crate) fn toplevel_dmabuf_render_output(
    state: &State,
    key: ToplevelKey,
    device: DrmId,
) -> Option<OutputId> {
    outputs_for_toplevel(state, key)
        .into_iter()
        .find(|output_id| {
            state.outputs.try_get(*output_id).is_some_and(|output| {
                output.enabled && output.powered && output.drm_id() == Some(device)
            })
        })
        .or_else(|| {
            state
                .outputs
                .iter()
                .find(|(_, output)| {
                    output.enabled && output.powered && output.drm_id() == Some(device)
                })
                .map(|(output_id, _)| output_id)
        })
}

pub(crate) fn output_sample_pending(capture: &CaptureRegistry, output_id: OutputId) -> bool {
    capture.jobs.values().any(|job| {
        job.status == CaptureJobStatus::Queued
            && job.target == CaptureTarget::Output(output_id)
            && job.pixel_rect.is_some()
    })
}

pub(crate) fn output_capture_pending(state: &State, output_id: OutputId) -> bool {
    output_sample_pending(&state.capture, output_id)
}

/// Queue an output copy whose size is the mode buffer, or the clipped logical region in buffer pixels.
pub(crate) fn submit_output_capture(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    output_id: OutputId,
    buffer: Resolved<WlBufferId>,
    cursor: CaptureCursor,
    region: Option<(i32, i32, i32, i32)>,
    with_damage: bool,
) -> Result<CaptureJobId, CaptureQueueError> {
    let Some(output) = state.outputs.try_get(output_id) else {
        return Err(CaptureQueueError::SourceGone);
    };
    let Some(rect) = output_capture_rect(
        output.current_mode.width,
        output.current_mode.height,
        output.scale,
        output.transform,
        region,
    ) else {
        return Err(CaptureQueueError::EmptyRegion);
    };
    let id = submit_capture(
        state,
        dispatcher,
        CaptureJobRequest {
            target: CaptureTarget::Output(output_id),
            buffer,
            width: rect.width,
            height: rect.height,
            cursor,
        },
    )?;
    if let Some(job) = state.capture.jobs.get_mut(&id) {
        job.pixel_rect = Some(rect);
        job.logical_region = region;
        job.with_damage = with_damage;
    }
    Ok(id)
}

pub(crate) fn capture_sample(state: &State, job_id: CaptureJobId) -> Option<&CaptureSample> {
    state.capture.samples.get(&job_id)
}

/// Send `flags`, `damage`, and `ready` — or `failed` — for screencopy jobs that already finished.
pub(crate) fn publish_screencopy(state: &mut State, dispatcher: &mut Dispatcher) {
    let finished: Vec<_> = state
        .capture
        .screencopy
        .iter()
        .filter_map(|slot| {
            if slot.reported {
                return None;
            }
            let job = slot.job?;
            let status = state.capture.jobs.get(&job)?.status;
            if matches!(
                status,
                CaptureJobStatus::Queued
                    | CaptureJobStatus::Rendering
                    | CaptureJobStatus::WaitingForDamage
            ) {
                return None;
            }
            Some((slot.frame, job))
        })
        .collect();
    let mut clients = BTreeSet::new();
    for (frame, job) in finished {
        if let Some(slot) = state
            .capture
            .screencopy
            .iter_mut()
            .find(|slot| slot.frame == frame)
        {
            slot.reported = true;
        }
        let client_id = frame.client_id();
        state
            .capture
            .enqueue(client_id, Pending::FinishScreencopy { frame, job });
        clients.insert(client_id);
    }
    dispatch_deliver(dispatcher, clients);
}

/// Send ext-image-copy `damage`, `transform`, `presentation_time`, and `ready`, or `failed`.
pub(crate) fn publish_ext_frames(state: &mut State, dispatcher: &mut Dispatcher) {
    let finished: Vec<_> = state
        .capture
        .ext_frames
        .iter()
        .filter_map(|slot| {
            if slot.reported {
                return None;
            }
            let job = slot.job?;
            let status = state.capture.jobs.get(&job)?.status;
            if matches!(
                status,
                CaptureJobStatus::Queued
                    | CaptureJobStatus::Rendering
                    | CaptureJobStatus::WaitingForDamage
            ) {
                return None;
            }
            Some((slot.frame, job))
        })
        .collect();
    let mut clients = BTreeSet::new();
    for (frame, job) in finished {
        if let Some(slot) = state
            .capture
            .ext_frames
            .iter_mut()
            .find(|slot| slot.frame == frame)
        {
            slot.reported = true;
        }
        let client_id = frame.client_id();
        state
            .capture
            .enqueue(client_id, Pending::FinishExtFrame { frame, job });
        clients.insert(client_id);
    }
    dispatch_deliver(dispatcher, clients);
}

/// Pixel size a client must allocate for this session. Cursor sessions use the cursor image.
fn ext_failure_reason(state: &State, job_id: CaptureJobId) -> u32 {
    use crate::protocol_generated::ext_image_copy_capture_frame_v1::FailureReason;
    let Some(job) = state.capture.jobs.get(&job_id) else {
        return FailureReason::Unknown as u32;
    };
    if job.buffer_rejected {
        return FailureReason::BufferConstraints as u32;
    }
    if !target_is_live(state, job.target) {
        return FailureReason::Stopped as u32;
    }
    if let Some((width, height)) = source_pixel_size(state, job.target) {
        if job.width != width || job.height != height {
            return FailureReason::BufferConstraints as u32;
        }
    }
    FailureReason::Unknown as u32
}

/// Pixel size of an output or toplevel source. A toplevel is the window-local rect at the
/// primary output's scale, which is what `ext_image_copy_capture` advertises as buffer pixels.
pub(crate) fn source_pixel_size(state: &State, target: CaptureTarget) -> Option<(i32, i32)> {
    match target {
        CaptureTarget::Output(output_id) => {
            let output = state.outputs.try_get(output_id)?;
            let rect = output_capture_rect(
                output.current_mode.width,
                output.current_mode.height,
                output.scale,
                output.transform,
                None,
            )?;
            Some((rect.width, rect.height))
        }
        CaptureTarget::Toplevel(key) => {
            let bounds = toplevel_rendered_bounds(state, key)?;
            bounds.capture_pixel_size(toplevel_capture_scale(state, bounds))
        }
    }
}

pub(crate) fn image_copy_buffer_size(
    state: &mut State,
    target: CaptureTarget,
    cursor: Option<crate::seats::SeatId>,
) -> Option<(i32, i32)> {
    if let Some(seat) = cursor {
        let placement = cursor_placement(state, seat, target)?;
        return Some((placement.image.width, placement.image.height));
    }
    source_pixel_size(state, target)
}

/// Scale of the output that owns a toplevel capture. A window on no output stays at scale 1.
pub(crate) fn toplevel_capture_scale(
    state: &State,
    bounds: RectI,
) -> crate::state::FractionalScale {
    state
        .primary_output_for_rect(bounds, None)
        .and_then(|output_id| state.outputs.try_get(output_id))
        .map(|output| output.scale)
        .unwrap_or(crate::state::FractionalScale::ONE)
}

/// Cursor image in output-local or toplevel-local coordinates. `argb` is little-endian BGRA.
#[derive(Clone, Debug)]
pub(crate) struct CursorSnapshot {
    /// Cursor image buffer, in pixels.
    pub width: i32,
    pub height: i32,
    /// Size of that image in logical pixels. Equal to `width`/`height` at scale 1.
    pub logical_width: i32,
    pub logical_height: i32,
    /// Hotspot in the cursor image buffer.
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    pub stride: usize,
    pub argb: Vec<u8>,
    pub origin_x: i32,
    pub origin_y: i32,
}

#[derive(Clone, Debug)]
pub(crate) struct CursorPlacement {
    pub image: CursorSnapshot,
    pub inside: bool,
    /// Hotspot in the source buffer, which may lie outside that buffer.
    pub position: (i32, i32),
}

pub(crate) fn cursor_placement(
    state: &mut State,
    seat: crate::seats::SeatId,
    target: CaptureTarget,
) -> Option<CursorPlacement> {
    if state.session_lock.input_gated() {
        return None;
    }
    let scale = match target {
        CaptureTarget::Output(_) => crate::state::FractionalScale::ONE,
        CaptureTarget::Toplevel(key) => {
            let bounds = toplevel_rendered_bounds(state, key)?;
            toplevel_capture_scale(state, bounds)
        }
    };
    let image = cursor_snapshot_for_seat(state, seat, scale)?;
    let position = cursor_hotspot_position(state, seat, target, &image)?;
    let cursor_rect =
        RectI::new(image.origin_x, image.origin_y, image.logical_width, image.logical_height)?;
    let inside = source_bounds(state, target).is_some_and(|bounds| cursor_rect.intersects(bounds));
    Some(CursorPlacement { image, inside, position })
}

/// The cursor over a toplevel capture, in toplevel buffer pixels: seat0's cursor.
pub(crate) fn toplevel_cursor_image(
    state: &mut State,
    key: ToplevelKey,
) -> Option<CaptureCursorImage> {
    if state.session_lock.input_gated() || !crate::drm::seat0_draws_cursor(state) {
        return None;
    }
    let bounds = toplevel_rendered_bounds(state, key)?;
    let scale = toplevel_capture_scale(state, bounds);
    let (pixel_width, pixel_height) = bounds.capture_pixel_size(scale)?;
    // Painted toplevel captures use seat0's cursor (multi-seat Decision 5).
    let image = cursor_snapshot_for_seat(state, SeatId::SEAT0, scale)?;
    Some(CaptureCursorImage {
        local_x: image.origin_x.saturating_sub(bounds.x),
        local_y: image.origin_y.saturating_sub(bounds.y),
        width: image.logical_width,
        height: image.logical_height,
        pixel_width: image.width,
        pixel_height: image.height,
        stride: image.stride,
        argb: image.argb,
        mode_width: pixel_width,
        mode_height: pixel_height,
        scale,
        transform: 0,
    })
}

/// Blend a painted cursor into a toplevel capture. The desktop frame is not modified.
pub(crate) fn paint_toplevel_cursor(
    state: &mut State,
    key: ToplevelKey,
    bytes: &mut [u8],
    stride: usize,
) {
    let Some(cursor) = toplevel_cursor_image(state, key) else {
        return;
    };
    blend_cursor_into_copy(
        bytes,
        stride,
        CapturePixelRect {
            x: 0,
            y: 0,
            width: cursor.mode_width,
            height: cursor.mode_height,
        },
        &cursor,
    );
}

fn cursor_snapshot_for_seat(
    state: &mut State,
    seat: crate::seats::SeatId,
    scale: crate::state::FractionalScale,
) -> Option<CursorSnapshot> {
    if !state.seats.contains(seat) {
        return None;
    }
    let (pointer_x, pointer_y) = state.seats[seat].pointer_position();
    let pointer_x = pointer_x.round() as i32;
    let pointer_y = pointer_y.round() as i32;
    let named = matches!(
        state.seats[seat].visible_cursor_source(),
        Some(crate::cursor::CursorSourceRef::Named { .. })
    );
    if named {
        let pixels = if scale.is_one() {
            state.seats[seat].theme_cursor_size()
        } else {
            crate::drm::cursor_theme_pixels(state.seats[seat].theme_cursor_size(), scale)
        };
        let (image, _) =
            state.seats[seat].named_cursor_frame_at(pixels, crate::utils::monotonic_time_msec())?;
        if image.width <= 0 || image.height <= 0 {
            return None;
        }
        let logical_hotspot_x = crate::drm::logical_from_pixels(scale, image.hotspot_x);
        let logical_hotspot_y = crate::drm::logical_from_pixels(scale, image.hotspot_y);
        return Some(CursorSnapshot {
            width: image.width,
            height: image.height,
            logical_width: crate::drm::logical_from_pixels(scale, image.width),
            logical_height: crate::drm::logical_from_pixels(scale, image.height),
            hotspot_x: image.hotspot_x,
            hotspot_y: image.hotspot_y,
            stride: (image.width as usize).saturating_mul(4),
            argb: rgba_to_argb(&image.pixels_rgba, image.width as usize, image.height as usize),
            origin_x: pointer_x.saturating_sub(logical_hotspot_x),
            origin_y: pointer_y.saturating_sub(logical_hotspot_y),
        });
    }
    match state.seats[seat].visible_cursor_source()? {
        crate::cursor::CursorSourceRef::Named { .. } => None,
        crate::cursor::CursorSourceRef::Surface { cursor } => {
            let surface = cursor.surface.try_ref(state)?;
            let render = surface.render_state_at(0, 0)?;
            if render.tex_transform != crate::transform::Mat3::identity() {
                return None;
            }
            let shm = render.buffer.content.shm_cursor_argb8888()?;
            let argb = shm.argb_bytes();
            if argb.is_empty() || render.width <= 0 || render.height <= 0 {
                return None;
            }
            Some(CursorSnapshot {
                width: render.width,
                height: render.height,
                logical_width: render.width,
                logical_height: render.height,
                hotspot_x: cursor.hotspot_x,
                hotspot_y: cursor.hotspot_y,
                stride: shm.stride(),
                argb,
                origin_x: pointer_x.saturating_sub(cursor.hotspot_x),
                origin_y: pointer_y.saturating_sub(cursor.hotspot_y),
            })
        }
    }
}

fn cursor_hotspot_position(
    state: &State,
    seat: crate::seats::SeatId,
    target: CaptureTarget,
    image: &CursorSnapshot,
) -> Option<(i32, i32)> {
    let hotspot_x = image.origin_x.saturating_add(image.hotspot_x);
    let hotspot_y = image.origin_y.saturating_add(image.hotspot_y);
    match target {
        CaptureTarget::Toplevel(key) => {
            let bounds = toplevel_rendered_bounds(state, key)?;
            let scale = toplevel_capture_scale(state, bounds);
            let (pointer_x, pointer_y) = state.seats[seat].pointer_position();
            Some((
                scale.scale_edge(pointer_x.round() as i32 - bounds.x),
                scale.scale_edge(pointer_y.round() as i32 - bounds.y),
            ))
        }
        CaptureTarget::Output(output_id) => {
            let output = state.outputs.try_get(output_id)?;
            let local_x = hotspot_x.saturating_sub(output.x);
            let local_y = hotspot_y.saturating_sub(output.y);
            let wayland = crate::transform::BufferTransform::from_wayland(output.transform)
                .unwrap_or(crate::transform::BufferTransform::Normal);
            let (buffer_width, buffer_height) =
                wayland.maybe_swap((output.current_mode.width, output.current_mode.height));
            let logical_width = output.scale.logical_length(buffer_width);
            let logical_height = output.scale.logical_length(buffer_height);
            let (x, y, _, _) = transform_output_box(
                local_x,
                local_y,
                1,
                1,
                invert_output_transform(output.transform),
                logical_width,
                logical_height,
            )?;
            Some((output.scale.scale_edge(x), output.scale.scale_edge(y)))
        }
    }
}

fn source_bounds(state: &State, target: CaptureTarget) -> Option<RectI> {
    match target {
        CaptureTarget::Output(output_id) => state.outputs.try_get(output_id)?.logical_bounds(),
        CaptureTarget::Toplevel(key) => toplevel_rendered_bounds(state, key),
    }
}

fn rgba_to_argb(src: &[u8], width: usize, height: usize) -> Vec<u8> {
    let stride = width.saturating_mul(4);
    let mut dst = vec![0u8; stride.saturating_mul(height)];
    for row in 0..height {
        let start = row.saturating_mul(stride);
        let Some(src_row) = src.get(start..start + stride) else {
            break;
        };
        let dst_row = &mut dst[start..start + stride];
        for (src_px, dst_px) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
            dst_px[0] = src_px[2];
            dst_px[1] = src_px[1];
            dst_px[2] = src_px[0];
            dst_px[3] = src_px[3];
        }
    }
    dst
}

/// Blend `cursor` over one capture image. The destination is premultiplied BGRA from the
/// framebuffer read. The cursor stays out of every other buffer, including scanout.
pub(crate) fn blend_cursor_into_copy(
    bytes: &mut [u8],
    dst_stride: usize,
    rect: CapturePixelRect,
    cursor: &CaptureCursorImage,
) {
    let Some(oriented) = orient_cursor(cursor) else {
        return;
    };
    let Some(place) = cursor_buffer_rect(cursor) else {
        return;
    };
    if place.width <= 0 || place.height <= 0 || rect.width <= 0 || rect.height <= 0 {
        return;
    }
    for row in 0..rect.height {
        for column in 0..rect.width {
            let buffer_x = rect.x.saturating_add(column);
            let buffer_y = rect.y.saturating_add(row);
            if buffer_x < place.x
                || buffer_y < place.y
                || buffer_x >= place.x.saturating_add(place.width)
                || buffer_y >= place.y.saturating_add(place.height)
            {
                continue;
            }
            let src_x = (i64::from(buffer_x - place.x) * i64::from(oriented.width))
                .div_euclid(i64::from(place.width));
            let src_y = (i64::from(buffer_y - place.y) * i64::from(oriented.height))
                .div_euclid(i64::from(place.height));
            if src_x < 0
                || src_y < 0
                || src_x >= i64::from(oriented.width)
                || src_y >= i64::from(oriented.height)
            {
                continue;
            }
            let src_index = (src_y as usize)
                .saturating_mul(oriented.stride)
                .saturating_add((src_x as usize).saturating_mul(4));
            let dst_index = (row as usize)
                .saturating_mul(dst_stride)
                .saturating_add((column as usize).saturating_mul(4));
            let Some(src) = oriented.argb.get(src_index..src_index + 4) else {
                continue;
            };
            let Some(dst) = bytes.get_mut(dst_index..dst_index + 4) else {
                continue;
            };
            blend_premultiplied(dst, src);
        }
    }
}

struct OrientedCursor {
    width: i32,
    height: i32,
    stride: usize,
    argb: Vec<u8>,
}

fn orient_cursor(cursor: &CaptureCursorImage) -> Option<OrientedCursor> {
    if cursor.pixel_width <= 0 || cursor.pixel_height <= 0 {
        return None;
    }
    let width = cursor.pixel_width as usize;
    let height = cursor.pixel_height as usize;
    let needed = cursor.stride.saturating_mul(height);
    if cursor.argb.len() < needed || cursor.stride < width.saturating_mul(4) {
        return None;
    }
    let inverted = invert_output_transform(cursor.transform);
    let (dest_width, dest_height) = if inverted % 2 == 0 {
        (cursor.pixel_width, cursor.pixel_height)
    } else {
        (cursor.pixel_height, cursor.pixel_width)
    };
    let dest_stride = (dest_width as usize).saturating_mul(4);
    let mut argb = vec![0u8; dest_stride.saturating_mul(dest_height as usize)];
    for sy in 0..cursor.pixel_height {
        for sx in 0..cursor.pixel_width {
            let (dx, dy, _, _) = transform_output_box(
                sx,
                sy,
                1,
                1,
                inverted,
                cursor.pixel_width,
                cursor.pixel_height,
            )?;
            if dx < 0 || dy < 0 || dx >= dest_width || dy >= dest_height {
                continue;
            }
            let src_index = (sy as usize)
                .saturating_mul(cursor.stride)
                .saturating_add((sx as usize).saturating_mul(4));
            let dst_index = (dy as usize)
                .saturating_mul(dest_stride)
                .saturating_add((dx as usize).saturating_mul(4));
            argb[dst_index..dst_index + 4].copy_from_slice(&cursor.argb[src_index..src_index + 4]);
        }
    }
    Some(OrientedCursor {
        width: dest_width,
        height: dest_height,
        stride: dest_stride,
        argb,
    })
}

/// The cursor rotated into the capture's buffer orientation, and where it lands in buffer
/// pixels. `argb` is premultiplied DRM `ARGB8888` bytes.
pub(crate) struct OrientedCursorPixels {
    pub place: CapturePixelRect,
    pub width: i32,
    pub height: i32,
    pub stride: usize,
    pub argb: Vec<u8>,
}

pub(crate) fn oriented_cursor_pixels(cursor: &CaptureCursorImage) -> Option<OrientedCursorPixels> {
    let oriented = orient_cursor(cursor)?;
    let place = cursor_buffer_rect(cursor)?;
    if place.width <= 0 || place.height <= 0 {
        return None;
    }
    Some(OrientedCursorPixels {
        place,
        width: oriented.width,
        height: oriented.height,
        stride: oriented.stride,
        argb: oriented.argb,
    })
}

fn cursor_buffer_rect(cursor: &CaptureCursorImage) -> Option<CapturePixelRect> {
    if cursor.mode_width <= 0 || cursor.mode_height <= 0 {
        return None;
    }
    let wayland = crate::transform::BufferTransform::from_wayland(cursor.transform)
        .unwrap_or(crate::transform::BufferTransform::Normal);
    let (buffer_width, buffer_height) = wayland.maybe_swap((cursor.mode_width, cursor.mode_height));
    let logical_width = cursor.scale.logical_length(buffer_width);
    let logical_height = cursor.scale.logical_length(buffer_height);
    let (x, y, width, height) = transform_output_box(
        cursor.local_x,
        cursor.local_y,
        cursor.width,
        cursor.height,
        invert_output_transform(cursor.transform),
        logical_width,
        logical_height,
    )?;
    let x1 = cursor.scale.scale_edge(x);
    let y1 = cursor.scale.scale_edge(y);
    let x2 = cursor.scale.scale_edge(x.saturating_add(width));
    let y2 = cursor.scale.scale_edge(y.saturating_add(height));
    if x2 <= x1 || y2 <= y1 {
        return None;
    }
    Some(CapturePixelRect { x: x1, y: y1, width: x2 - x1, height: y2 - y1 })
}

fn blend_premultiplied(dst: &mut [u8], src: &[u8]) {
    let src_a = u32::from(src[3]);
    if src_a == 0 {
        return;
    }
    if src_a == 255 {
        dst.copy_from_slice(&src[..4]);
        return;
    }
    let inv = 255 - src_a;
    for channel in 0..3 {
        dst[channel] =
            ((u32::from(src[channel]) * src_a + u32::from(dst[channel]) * inv + 127) / 255) as u8;
    }
    dst[3] = ((src_a * 255 + u32::from(dst[3]) * inv + 127) / 255) as u8;
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct OutputCopySpec {
    pub job_id: CaptureJobId,
    pub rect: CapturePixelRect,
    pub stride: usize,
    pub cursor: CaptureCursor,
}

/// Cursor image in output-local logical coordinates. `width`/`height` are the logical size.
/// `pixel_width`/`pixel_height` are the `argb` buffer. `argb` is little-endian BGRA, matching
/// the SHM capture buffer.
#[derive(Clone, Debug)]
pub(crate) struct CaptureCursorImage {
    pub local_x: i32,
    pub local_y: i32,
    pub width: i32,
    pub height: i32,
    pub pixel_width: i32,
    pub pixel_height: i32,
    pub stride: usize,
    pub argb: Vec<u8>,
    pub mode_width: i32,
    pub mode_height: i32,
    pub scale: crate::state::FractionalScale,
    pub transform: i32,
}

pub(crate) fn output_copy_specs(
    capture: &CaptureRegistry,
    objects: &crate::indexmap::IndexMap<crate::state::ObjectId, Box<dyn crate::object::Object>>,
    output_id: OutputId,
) -> Vec<OutputCopySpec> {
    let mut specs = Vec::new();
    for (job_id, job) in &capture.jobs {
        if job.status != CaptureJobStatus::Queued
            || job.target != CaptureTarget::Output(output_id)
            || job.kind != CaptureBufferKind::Shm
        {
            continue;
        }
        let Some(rect) = job.pixel_rect else {
            continue;
        };
        let Some(buffer) = objects
            .try_ref_object::<crate::wayland_objects::wl_buffer::WlBuffer>(job.buffer.object_id())
        else {
            continue;
        };
        let Ok(write) = buffer
            .content()
            .begin_capture_write(rect.width, rect.height)
        else {
            continue;
        };
        specs.push(OutputCopySpec {
            job_id: *job_id,
            rect,
            stride: write.stride_bytes(),
            cursor: job.cursor,
        });
    }
    specs
}

pub(crate) struct RenderedOutputCopy {
    pub job_id: CaptureJobId,
    pub bytes: Vec<u8>,
    pub stride: usize,
    pub read_ok: bool,
}

/// One queued dma-buf output job for the GPU copy.
#[derive(Clone, Debug)]
pub(crate) struct DmabufCopyJob {
    pub job_id: CaptureJobId,
    /// Render-buffer pixels to copy; also the destination size.
    pub rect: CapturePixelRect,
    pub cursor: CaptureCursor,
    pub content: Rc<crate::buffer_content::BufferContent>,
}

/// What the GPU copy did for one job: `Ok(Some(fence))` still on the GPU.
#[derive(Debug)]
pub(crate) struct DmabufCopyResult {
    pub job_id: CaptureJobId,
    pub result: Result<Option<OwnedFd>, crate::render::RendererError>,
}

/// Write copies taken from the composed framebuffer. Each job finishes once.
pub(crate) fn apply_rendered_output(
    capture: &mut CaptureRegistry,
    objects: &crate::indexmap::IndexMap<crate::state::ObjectId, Box<dyn crate::object::Object>>,
    output_id: OutputId,
    mode_width: i32,
    mode_height: i32,
    scale: crate::state::FractionalScale,
    transform: i32,
    frame_damage: &[CapturePixelRect],
    copies: Vec<RenderedOutputCopy>,
    timestamp: CaptureTimestamp,
) {
    let touched: BTreeSet<_> = copies.iter().map(|copy| copy.job_id).collect();
    for copy in copies {
        let Some(job) = capture.jobs.get(&copy.job_id) else {
            continue;
        };
        if job.status != CaptureJobStatus::Queued
            || job.target != CaptureTarget::Output(output_id)
            || job.kind != CaptureBufferKind::Shm
        {
            continue;
        }
        let stored = job.pixel_rect;
        let region = job.logical_region;
        let with_damage = job.with_damage;
        let cursor = job.cursor;
        let client_id = job.buffer.client_id();
        let buffer = job.buffer;
        let Some(stored) = stored else {
            continue;
        };
        let current = output_capture_rect(mode_width, mode_height, scale, transform, region);
        if current != Some(stored) || !copy.read_ok {
            if let Some(job) = capture.jobs.get_mut(&copy.job_id) {
                job.status = CaptureJobStatus::Failed;
            }
            continue;
        }
        let Some(buffer) = objects
            .try_ref_object::<crate::wayland_objects::wl_buffer::WlBuffer>(buffer.object_id())
        else {
            if let Some(job) = capture.jobs.get_mut(&copy.job_id) {
                job.status = CaptureJobStatus::Failed;
            }
            continue;
        };
        let written = buffer
            .content()
            .begin_capture_write(stored.width, stored.height)
            .and_then(|write| write.write_top_left(&copy.bytes, copy.stride))
            .is_ok();
        if !written {
            if let Some(job) = capture.jobs.get_mut(&copy.job_id) {
                job.status = CaptureJobStatus::Failed;
            }
            continue;
        }
        let damage = take_capture_damage(
            capture,
            client_id,
            output_id,
            cursor,
            stored,
            with_damage,
            frame_damage,
        );
        if let Some(job) = capture.jobs.get_mut(&copy.job_id) {
            job.status = CaptureJobStatus::Written;
        }
        capture.samples.insert(
            copy.job_id,
            CaptureSample {
                rect: stored,
                stride: copy.stride,
                flags: 0,
                tv_sec_hi: (timestamp.sec >> 32) as u32,
                tv_sec_lo: timestamp.sec as u32,
                tv_nsec: timestamp.nsec,
                damage,
            },
        );
    }
    let leftovers: Vec<_> = capture
        .jobs
        .iter()
        .filter(|(id, job)| {
            !touched.contains(id)
                && job.status == CaptureJobStatus::Queued
                && job.target == CaptureTarget::Output(output_id)
                && job.pixel_rect.is_some()
                && job.kind == CaptureBufferKind::Shm
        })
        .map(|(id, _)| *id)
        .collect();
    for job_id in leftovers {
        if let Some(job) = capture.jobs.get_mut(&job_id) {
            job.status = CaptureJobStatus::Failed;
        }
    }
}

/// Dma-buf jobs this output's frame must copy on the GPU. A job whose `wl_buffer` is gone
/// is skipped and fails as a leftover in `apply_dmabuf_output_copies`.
pub(crate) fn output_dmabuf_jobs(
    capture: &CaptureRegistry,
    objects: &crate::indexmap::IndexMap<crate::state::ObjectId, Box<dyn crate::object::Object>>,
    output_id: OutputId,
) -> Vec<DmabufCopyJob> {
    let mut jobs = Vec::new();
    for (job_id, job) in &capture.jobs {
        if job.status != CaptureJobStatus::Queued
            || job.target != CaptureTarget::Output(output_id)
            || !matches!(job.kind, CaptureBufferKind::Dmabuf { .. })
        {
            continue;
        }
        let Some(rect) = job.pixel_rect else {
            continue;
        };
        let Some(buffer) = objects
            .try_ref_object::<crate::wayland_objects::wl_buffer::WlBuffer>(job.buffer.object_id())
        else {
            continue;
        };
        let content = buffer.content().clone();
        if content.dmabuf().is_none() {
            continue;
        }
        jobs.push(DmabufCopyJob { job_id: *job_id, rect, cursor: job.cursor, content });
    }
    jobs
}

/// A dma-buf job of `device` is queued or on the GPU. Target pruning waits until there
/// is none, so a recording never pays a Vulkan `device_wait_idle` in the middle.
pub(crate) fn dmabuf_jobs_pending(capture: &CaptureRegistry, device: DrmId) -> bool {
    capture.jobs.values().any(|job| {
        matches!(job.status, CaptureJobStatus::Queued | CaptureJobStatus::Rendering)
            && job.kind == CaptureBufferKind::Dmabuf { device }
    })
}

fn rejects_buffer(error: &crate::render::RendererError) -> bool {
    matches!(
        error,
        crate::render::RendererError::ImportFailed
            | crate::render::RendererError::UnsupportedFormat
            | crate::render::RendererError::TargetFailed
    )
}

fn mark_failed(capture: &mut CaptureRegistry, job_id: CaptureJobId, buffer_rejected: bool) {
    if let Some(job) = capture.jobs.get_mut(&job_id) {
        job.status = CaptureJobStatus::Failed;
        job.buffer_rejected = buffer_rejected;
    }
}

/// Record the sample, then mark the job written, or rendering while its fence is pending.
fn finish_gpu_job(
    capture: &mut CaptureRegistry,
    job_id: CaptureJobId,
    rect: CapturePixelRect,
    damage: Vec<CapturePixelRect>,
    fence: Option<OwnedFd>,
    timestamp: CaptureTimestamp,
) {
    capture.samples.insert(
        job_id,
        CaptureSample {
            rect,
            stride: 0,
            flags: 0,
            tv_sec_hi: (timestamp.sec >> 32) as u32,
            tv_sec_lo: timestamp.sec as u32,
            tv_nsec: timestamp.nsec,
            damage,
        },
    );
    if let Some(job) = capture.jobs.get_mut(&job_id) {
        match fence {
            Some(fence) => {
                job.status = CaptureJobStatus::Rendering;
                job.fence = Some(Rc::new(fence));
            }
            None => job.status = CaptureJobStatus::Written,
        }
    }
}

/// Record GPU copies of this output's frame. Same rect and damage rules as
/// `apply_rendered_output`. Untouched dma-buf jobs of this output fail.
pub(crate) fn apply_dmabuf_output_copies(
    capture: &mut CaptureRegistry,
    output_id: OutputId,
    mode_width: i32,
    mode_height: i32,
    scale: crate::state::FractionalScale,
    transform: i32,
    frame_damage: &[CapturePixelRect],
    results: Vec<DmabufCopyResult>,
    timestamp: CaptureTimestamp,
) {
    let touched: BTreeSet<_> = results.iter().map(|copy| copy.job_id).collect();
    for DmabufCopyResult { job_id, result } in results {
        let Some(job) = capture.jobs.get(&job_id) else {
            continue;
        };
        if job.status != CaptureJobStatus::Queued
            || job.target != CaptureTarget::Output(output_id)
            || job.kind == CaptureBufferKind::Shm
        {
            continue;
        }
        let Some(stored) = job.pixel_rect else {
            continue;
        };
        let region = job.logical_region;
        let with_damage = job.with_damage;
        let cursor = job.cursor;
        let client_id = job.buffer.client_id();
        if output_capture_rect(mode_width, mode_height, scale, transform, region) != Some(stored) {
            mark_failed(capture, job_id, false);
            continue;
        }
        let fence = match result {
            Ok(fence) => fence,
            Err(error) => {
                mark_failed(capture, job_id, rejects_buffer(&error));
                continue;
            }
        };
        let damage = take_capture_damage(
            capture,
            client_id,
            output_id,
            cursor,
            stored,
            with_damage,
            frame_damage,
        );
        finish_gpu_job(capture, job_id, stored, damage, fence, timestamp);
    }
    let leftovers: Vec<_> = capture
        .jobs
        .iter()
        .filter(|(id, job)| {
            !touched.contains(id)
                && job.status == CaptureJobStatus::Queued
                && job.target == CaptureTarget::Output(output_id)
                && job.pixel_rect.is_some()
                && job.kind != CaptureBufferKind::Shm
        })
        .map(|(id, _)| *id)
        .collect();
    for job_id in leftovers {
        mark_failed(capture, job_id, false);
    }
}

pub(crate) fn capture_timestamp_now() -> CaptureTimestamp {
    let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) } != 0 {
        return CaptureTimestamp { sec: 0, nsec: 0 };
    }
    CaptureTimestamp { sec: time.tv_sec as u64, nsec: time.tv_nsec as u32 }
}

fn take_capture_damage(
    capture: &mut CaptureRegistry,
    client_id: ClientId,
    output_id: OutputId,
    cursor: CaptureCursor,
    rect: CapturePixelRect,
    with_damage: bool,
    frame_damage: &[CapturePixelRect],
) -> Vec<CapturePixelRect> {
    let entry = capture
        .damage
        .entry((client_id, output_id, cursor))
        .or_default();
    if entry.started {
        entry.rects.extend(frame_damage.iter().copied());
    }
    if !with_damage {
        return Vec::new();
    }
    let damage = if entry.started {
        clip_damage_to_capture(&entry.rects, rect)
    } else {
        vec![CapturePixelRect { x: 0, y: 0, width: rect.width, height: rect.height }]
    };
    entry.started = true;
    entry.rects.clear();
    damage
}

fn clip_damage_to_capture(
    rects: &[CapturePixelRect],
    capture: CapturePixelRect,
) -> Vec<CapturePixelRect> {
    rects
        .iter()
        .filter_map(|rect| {
            let x1 = rect.x.max(capture.x);
            let y1 = rect.y.max(capture.y);
            let x2 = rect
                .x
                .saturating_add(rect.width)
                .min(capture.x.saturating_add(capture.width));
            let y2 = rect
                .y
                .saturating_add(rect.height)
                .min(capture.y.saturating_add(capture.height));
            if x2 <= x1 || y2 <= y1 {
                return None;
            }
            Some(CapturePixelRect {
                x: x1 - capture.x,
                y: y1 - capture.y,
                width: x2 - x1,
                height: y2 - y1,
            })
        })
        .collect()
}

/// Clip a logical output region and map it into mode-buffer pixels.
///
/// The transform step follows wlroots `wlr_box_transform` with the inverted output transform.
/// Edges are then scaled like Jay, rounding each edge so a fractional scale does not leave a gap.
pub(crate) fn output_capture_rect(
    mode_width: i32,
    mode_height: i32,
    scale: crate::state::FractionalScale,
    transform: i32,
    region: Option<(i32, i32, i32, i32)>,
) -> Option<CapturePixelRect> {
    if mode_width <= 0 || mode_height <= 0 {
        return None;
    }
    let wayland = crate::transform::BufferTransform::from_wayland(transform)
        .unwrap_or(crate::transform::BufferTransform::Normal);
    let (buffer_width, buffer_height) = wayland.maybe_swap((mode_width, mode_height));
    let logical_width = scale.logical_length(buffer_width);
    let logical_height = scale.logical_length(buffer_height);
    let logical = region.unwrap_or((0, 0, logical_width, logical_height));
    let full = crate::region::RectI::new(0, 0, logical_width, logical_height)?;
    let requested = crate::region::RectI::new(logical.0, logical.1, logical.2, logical.3)?;
    let clipped = requested.intersection(full)?;
    if clipped.width <= 0 || clipped.height <= 0 {
        return None;
    }
    let transformed = transform_output_box(
        clipped.x,
        clipped.y,
        clipped.width,
        clipped.height,
        invert_output_transform(transform),
        logical_width,
        logical_height,
    )?;
    let x1 = scale.scale_edge(transformed.0);
    let y1 = scale.scale_edge(transformed.1);
    let x2 = scale.scale_edge(transformed.0.saturating_add(transformed.2));
    let y2 = scale.scale_edge(transformed.1.saturating_add(transformed.3));
    let mode = crate::region::RectI::new(0, 0, mode_width, mode_height)?;
    let scaled = crate::region::RectI::new(x1, y1, x2.saturating_sub(x1), y2.saturating_sub(y1))?;
    let hit = scaled.intersection(mode)?;
    if hit.width <= 0 || hit.height <= 0 {
        return None;
    }
    Some(CapturePixelRect { x: hit.x, y: hit.y, width: hit.width, height: hit.height })
}

fn invert_output_transform(transform: i32) -> i32 {
    if transform & 1 != 0 && transform & 4 == 0 {
        transform ^ 2
    } else {
        transform
    }
}

fn transform_output_box(
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    transform: i32,
    bounds_width: i32,
    bounds_height: i32,
) -> Option<(i32, i32, i32, i32)> {
    let (dest_width, dest_height) =
        if transform % 2 == 0 { (width, height) } else { (height, width) };
    let (dest_x, dest_y) = match transform {
        0 => (x, y),
        1 => (bounds_height.saturating_sub(y).saturating_sub(height), x),
        2 => (
            bounds_width.saturating_sub(x).saturating_sub(width),
            bounds_height.saturating_sub(y).saturating_sub(height),
        ),
        3 => (y, bounds_width.saturating_sub(x).saturating_sub(width)),
        4 => (bounds_width.saturating_sub(x).saturating_sub(width), y),
        5 => (y, x),
        6 => (x, bounds_height.saturating_sub(y).saturating_sub(height)),
        7 => (
            bounds_height.saturating_sub(y).saturating_sub(height),
            bounds_width.saturating_sub(x).saturating_sub(width),
        ),
        _ => return None,
    };
    Some((dest_x, dest_y, dest_width, dest_height))
}

pub(crate) fn toplevel_sample_pending(capture: &CaptureRegistry, output_id: OutputId) -> bool {
    capture
        .jobs
        .values()
        .any(|job| toplevel_job_matches(job, output_id))
}

fn toplevel_job_matches(job: &CaptureJob, output_id: OutputId) -> bool {
    job.status == CaptureJobStatus::Queued
        && matches!(job.target, CaptureTarget::Toplevel(_))
        && job.pixel_rect.is_some()
        && (job.outputs.is_empty() || job.outputs.contains(&output_id))
}

pub(crate) fn queued_toplevel_job(
    state: &State,
    job_id: CaptureJobId,
) -> Option<(ToplevelKey, i32, i32)> {
    let job = state.capture.jobs.get(&job_id)?;
    let CaptureTarget::Toplevel(key) = job.target else {
        return None;
    };
    if job.status != CaptureJobStatus::Queued || job.pixel_rect.is_none() {
        return None;
    }
    Some((key, job.width, job.height))
}

/// The client dma-buf of a dma-buf job, while its `wl_buffer` lives.
pub(crate) fn job_dmabuf_content(
    state: &State,
    job_id: CaptureJobId,
) -> Option<Rc<crate::buffer_content::BufferContent>> {
    let job = state.capture.jobs.get(&job_id)?;
    if job.kind == CaptureBufferKind::Shm {
        return None;
    }
    let content = job.buffer.try_ref(state)?.content().clone();
    content.dmabuf()?;
    Some(content)
}

pub(crate) fn toplevel_jobs_for_output(
    capture: &CaptureRegistry,
    output_id: OutputId,
) -> Vec<CaptureJobId> {
    capture
        .jobs
        .iter()
        .filter(|(_, job)| toplevel_job_matches(job, output_id))
        .map(|(id, _)| *id)
        .collect()
}

/// Queue a toplevel copy the size of the rendered window, including its tree and decorations.
pub(crate) fn submit_toplevel_capture(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    key: ToplevelKey,
    buffer: Resolved<WlBufferId>,
    cursor: CaptureCursor,
    with_damage: bool,
) -> Result<CaptureJobId, CaptureQueueError> {
    submit_toplevel_capture_gated(state, dispatcher, key, buffer, cursor, with_damage, false)
}

/// Queue a toplevel copy, optionally parking it in `WaitingForDamage` until the
/// toplevel next commits (without requesting DRM output renders while parked).
pub(crate) fn submit_toplevel_capture_gated(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    key: ToplevelKey,
    buffer: Resolved<WlBufferId>,
    cursor: CaptureCursor,
    with_damage: bool,
    wait_for_damage: bool,
) -> Result<CaptureJobId, CaptureQueueError> {
    if state.session_lock.input_gated() {
        return Err(CaptureQueueError::Protected);
    }
    let Some(bounds) = toplevel_rendered_bounds(state, key) else {
        return Err(CaptureQueueError::SourceGone);
    };
    let Some((width, height)) = bounds.capture_pixel_size(toplevel_capture_scale(state, bounds))
    else {
        return Err(CaptureQueueError::SourceGone);
    };
    let id = submit_capture_inner(
        state,
        dispatcher,
        CaptureJobRequest {
            target: CaptureTarget::Toplevel(key),
            buffer,
            width,
            height,
            cursor,
        },
        wait_for_damage,
    )?;
    if let Some(job) = state.capture.jobs.get_mut(&id) {
        job.pixel_rect = Some(CapturePixelRect { x: 0, y: 0, width, height });
        job.with_damage = with_damage;
    }
    Ok(id)
}

/// Bump a toplevel's commit generation and wake any `WaitingForDamage` capture jobs
/// targeting it (requesting their render outputs).
pub(crate) fn note_surface_commit(
    state: &mut State,
    surface: Resolved<WlSurfaceId>,
    dispatcher: &mut Dispatcher,
) {
    let Some(root) = state.root_surface_for_surface(surface) else {
        return;
    };
    let Some(window) = state.window_for_root(root) else {
        return;
    };
    let Some(key) = state.capture.by_window.get(&window).copied() else {
        return;
    };
    let new_gen = {
        let entry = state.capture.toplevel_generations.entry(key).or_insert(0);
        *entry = entry.wrapping_add(1);
        *entry
    };
    let waiting: Vec<(CaptureJobId, CaptureBufferKind)> = state
        .capture
        .jobs
        .iter()
        .filter(|(_, job)| {
            job.status == CaptureJobStatus::WaitingForDamage
                && job.target == CaptureTarget::Toplevel(key)
        })
        .map(|(id, job)| (*id, job.kind))
        .collect();
    if waiting.is_empty() {
        return;
    }
    let mut wake_outputs = BTreeSet::new();
    let mut needs_active_output = false;
    let mut any_failed = false;
    for (job_id, kind) in waiting {
        match kind {
            CaptureBufferKind::Dmabuf { device } => {
                if let Some(out) = toplevel_dmabuf_render_output(state, key, device) {
                    if let Some(job) = state.capture.jobs.get_mut(&job_id) {
                        job.outputs = vec![out];
                        job.status = CaptureJobStatus::Queued;
                        job.captured_generation = Some(new_gen);
                    }
                    wake_outputs.insert(out);
                } else {
                    if let Some(job) = state.capture.jobs.get_mut(&job_id) {
                        job.status = CaptureJobStatus::Failed;
                    }
                    any_failed = true;
                }
            }
            CaptureBufferKind::Shm => {
                let outputs = outputs_for_toplevel(state, key);
                needs_active_output |= outputs.is_empty();
                wake_outputs.extend(outputs.iter().copied());
                if let Some(job) = state.capture.jobs.get_mut(&job_id) {
                    job.outputs = outputs;
                    job.status = CaptureJobStatus::Queued;
                    job.captured_generation = Some(new_gen);
                }
            }
        }
    }
    if !wake_outputs.is_empty() {
        crate::drm::request_outputs(state, wake_outputs, dispatcher);
    }
    if needs_active_output {
        crate::drm::request_active_output(state, dispatcher);
    }
    if any_failed {
        publish_ext_frames(state, dispatcher);
    }
}

/// Stop toplevel sessions and fail their frames while the desktop is hidden.
///
/// Foreign-toplevel handles stay listed. Output captures are left to sample the protected frame.
pub(crate) fn stop_protected_toplevel_captures(state: &mut State, dispatcher: &mut Dispatcher) {
    if !state.session_lock.input_gated() {
        return;
    }
    for job in state.capture.jobs.values_mut() {
        if matches!(job.status, CaptureJobStatus::Queued | CaptureJobStatus::WaitingForDamage)
            && matches!(job.target, CaptureTarget::Toplevel(_))
        {
            job.status = CaptureJobStatus::Failed;
        }
    }
    state.capture.toplevel_damage.clear();
    let mut clients = BTreeSet::new();
    let sessions: Vec<_> = state
        .capture
        .sessions
        .iter()
        .filter(|slot| matches!(slot.target, CaptureTarget::Toplevel(_)))
        .copied()
        .collect();
    for slot in sessions {
        state
            .capture
            .enqueue(slot.session.client_id(), Pending::StopSession(slot.session));
        clients.insert(slot.session.client_id());
    }
    state
        .capture
        .sessions
        .retain(|slot| !matches!(slot.target, CaptureTarget::Toplevel(_)));
    let cursor_hosts: Vec<_> = state
        .capture
        .sessions
        .iter()
        .filter(|slot| slot.pointer.is_some() && matches!(slot.target, CaptureTarget::Output(_)))
        .map(|slot| slot.session)
        .collect();
    let cursor_sessions: Vec<_> = cursor_hosts
        .into_iter()
        .filter_map(|session| {
            session
                .try_ref(state)
                .and_then(|session| session.cursor_session())
        })
        .collect();
    for cursor in cursor_sessions {
        state
            .capture
            .enqueue(cursor.client_id(), Pending::CursorLeft(cursor));
        clients.insert(cursor.client_id());
    }
    let frames: Vec<_> = state
        .capture
        .ext_frames
        .iter()
        .filter(|slot| matches!(slot.target, CaptureTarget::Toplevel(_)))
        .copied()
        .collect();
    for slot in frames {
        state
            .capture
            .enqueue(slot.frame.client_id(), Pending::FailExtFrame(slot.frame));
        clients.insert(slot.frame.client_id());
    }
    state
        .capture
        .ext_frames
        .retain(|slot| !matches!(slot.target, CaptureTarget::Toplevel(_)));
    dispatch_deliver(dispatcher, clients);
}

pub(crate) fn toplevel_root_surface(
    state: &State,
    key: ToplevelKey,
) -> Option<Resolved<crate::protocol_generated::WlSurfaceId>> {
    state.window_root_surface(window_for_toplevel_key(state, key)?)
}

/// Bounds of the window as this compositor draws it: the surface tree, popups, and decoration box.
pub(crate) fn toplevel_rendered_bounds(state: &State, key: ToplevelKey) -> Option<RectI> {
    let root = toplevel_root_surface(state, key)?;
    let mut bounds = None;
    let mut seen = BTreeSet::new();
    accumulate_rendered_bounds(state, root, &mut bounds, &mut seen);
    if let Some(visual) = state.root_surface_visual_state(root) {
        bounds = union_bounds(bounds, visual.influence_bounds());
    }
    bounds.filter(|bounds| bounds.width > 0 && bounds.height > 0)
}

fn accumulate_rendered_bounds(
    state: &State,
    surface: Resolved<crate::protocol_generated::WlSurfaceId>,
    bounds: &mut Option<RectI>,
    seen: &mut BTreeSet<Resolved<crate::protocol_generated::WlSurfaceId>>,
) {
    if !seen.insert(surface) {
        return;
    }
    if let Some(rect) = state.surface_scene_bounds(surface) {
        *bounds = union_bounds(*bounds, rect);
    }
    for popup in state.popup_child_surfaces(surface) {
        accumulate_rendered_bounds(state, popup, bounds, seen);
    }
}

fn union_bounds(current: Option<RectI>, next: RectI) -> Option<RectI> {
    if next.width <= 0 || next.height <= 0 {
        return current;
    }
    let Some(current) = current else {
        return Some(next);
    };
    RectI::from_extents(
        current.x.min(next.x),
        current.y.min(next.y),
        current.x2().max(next.x2()),
        current.y2().max(next.y2()),
    )
}

/// Read-only view of the toplevel tree. Damage, frame callbacks, feedbacks, and retired buffers stay put.
pub(crate) fn peek_toplevel_snapshots(
    state: &State,
    key: ToplevelKey,
) -> Vec<crate::wayland_objects::wl_surface::SurfaceRenderState> {
    let Some(root) = toplevel_root_surface(state, key) else {
        return Vec::new();
    };
    let mut snapshots = Vec::new();
    peek_surface_snapshots(state, root, 0, 0, true, &mut snapshots);
    snapshots
}

/// Complete pending `wl_surface.frame` callbacks for an off-workspace toplevel being captured.
///
/// Active-workspace windows receive frame callbacks from the output VBlank; inactive-workspace
/// windows are excluded from `in_frame_surfaces`, so without this they sleep indefinitely while
/// a preview or screencast captures them.
pub(crate) fn complete_offscreen_toplevel_frame_callbacks(
    state: &mut State,
    key: ToplevelKey,
    time_msec: u32,
    dispatcher: &mut Dispatcher,
) {
    if state.session_lock.input_gated() {
        return;
    }
    let Some(root) = toplevel_root_surface(state, key) else {
        return;
    };
    if crate::scene::visibility::root_is_globally_visible(state, root) {
        return;
    }
    let mut surfaces = Vec::new();
    collect_toplevel_surface_ids(state, root, 0, &mut surfaces);
    let mut per_client =
        BTreeMap::<ClientId, Vec<Resolved<crate::protocol_generated::WlCallbackId>>>::new();
    for surface in surfaces {
        let callbacks = surface
            .try_ref_mut(state)
            .map(|s| s.take_frame_callbacks())
            .unwrap_or_default();
        for callback in callbacks {
            per_client
                .entry(callback.client_id())
                .or_default()
                .push(callback);
        }
    }
    for (client_id, callbacks) in per_client {
        dispatcher.dispatch_to(
            client_id,
            crate::clients::ClientAction::CompleteFrameCallbacks { callbacks, time_msec },
        );
    }
}

fn collect_toplevel_surface_ids(
    state: &State,
    surface: Resolved<crate::protocol_generated::WlSurfaceId>,
    depth: usize,
    out: &mut Vec<Resolved<crate::protocol_generated::WlSurfaceId>>,
) {
    if depth > crate::wayland_objects::wl_surface::MAX_SURFACE_TREE_DEPTH {
        return;
    }
    let Some(surface_obj) = surface.try_ref(state) else {
        return;
    };
    out.push(surface);
    let stack = surface_obj.current_stack().to_vec();
    let xdg_surface = surface_obj.xdg_surface();
    for entry in stack {
        if let crate::wayland_objects::wl_surface::StackEntry::Child(child) = entry {
            collect_toplevel_surface_ids(state, child, depth + 1, out);
        }
    }
    if let Some(xdg_id) = xdg_surface {
        if let Some(xdg) = xdg_id.try_ref(state) {
            let popups: Vec<_> = xdg.popup_children().to_vec();
            for popup in popups {
                if let Some(popup_surface) = popup
                    .try_ref(state)
                    .and_then(|p| p.xdg_surface().try_ref(state))
                    .map(|xdg| xdg.wl_surface())
                {
                    collect_toplevel_surface_ids(state, popup_surface, depth + 1, out);
                }
            }
        }
    }
}

fn peek_surface_snapshots(
    state: &State,
    surface: Resolved<crate::protocol_generated::WlSurfaceId>,
    base_x: i32,
    base_y: i32,
    inherit_root_clip: bool,
    snapshots: &mut Vec<crate::wayland_objects::wl_surface::SurfaceRenderState>,
) {
    let Some(surface_obj) = surface.try_ref(state) else {
        return;
    };
    let stack = surface_obj.current_stack().to_vec();
    let Some(mut surface_state) = surface_obj.render_state_at(base_x, base_y) else {
        return;
    };
    surface_state.surface = Some(surface);
    surface_state.inherit_root_clip = inherit_root_clip;
    surface_state.presentation_feedbacks.clear();
    for entry in &stack {
        if let crate::wayland_objects::wl_surface::StackEntry::Child(child) = *entry {
            let Some(child_surface) = child.try_ref(state) else {
                continue;
            };
            let (x, y) = child_surface.current_subsurface_position();
            peek_surface_snapshots(
                state,
                child,
                surface_state.x.saturating_add(x),
                surface_state.y.saturating_add(y),
                inherit_root_clip,
                snapshots,
            );
        } else {
            snapshots.push(surface_state.clone());
        }
    }
    for popup in state.popup_child_surfaces(surface) {
        let Some((x, y)) = state.surface_scene_origin(popup) else {
            continue;
        };
        peek_surface_snapshots(state, popup, x, y, false, snapshots);
    }
}

pub(crate) fn apply_rendered_toplevel(
    capture: &mut CaptureRegistry,
    objects: &crate::indexmap::IndexMap<crate::state::ObjectId, Box<dyn crate::object::Object>>,
    key: ToplevelKey,
    bounds_width: i32,
    bounds_height: i32,
    frame_damage: &[CapturePixelRect],
    copy: RenderedOutputCopy,
    timestamp: CaptureTimestamp,
) {
    let Some(job) = capture.jobs.get(&copy.job_id) else {
        return;
    };
    if job.status != CaptureJobStatus::Queued || job.target != CaptureTarget::Toplevel(key) {
        return;
    }
    let cursor = job.cursor;
    let with_damage = job.with_damage;
    let client_id = job.buffer.client_id();
    let buffer = job.buffer;
    let stored = job.pixel_rect;
    let Some(stored) = stored else {
        return;
    };
    if bounds_width != stored.width || bounds_height != stored.height || !copy.read_ok {
        if let Some(job) = capture.jobs.get_mut(&copy.job_id) {
            job.status = CaptureJobStatus::Failed;
        }
        return;
    }
    let Some(buffer) =
        objects.try_ref_object::<crate::wayland_objects::wl_buffer::WlBuffer>(buffer.object_id())
    else {
        if let Some(job) = capture.jobs.get_mut(&copy.job_id) {
            job.status = CaptureJobStatus::Failed;
        }
        return;
    };
    let written = buffer
        .content()
        .begin_capture_write(stored.width, stored.height)
        .and_then(|write| write.write_top_left(&copy.bytes, copy.stride))
        .is_ok();
    if !written {
        if let Some(job) = capture.jobs.get_mut(&copy.job_id) {
            job.status = CaptureJobStatus::Failed;
        }
        return;
    }
    let damage =
        take_toplevel_damage(capture, client_id, key, cursor, stored, with_damage, frame_damage);
    if let Some(job) = capture.jobs.get_mut(&copy.job_id) {
        job.status = CaptureJobStatus::Written;
    }
    capture.samples.insert(
        copy.job_id,
        CaptureSample {
            rect: stored,
            stride: copy.stride,
            flags: 0,
            tv_sec_hi: (timestamp.sec >> 32) as u32,
            tv_sec_lo: timestamp.sec as u32,
            tv_nsec: timestamp.nsec,
            damage,
        },
    );
}

/// Record a GPU toplevel copy. Same size and damage rules as `apply_rendered_toplevel`.
pub(crate) fn apply_dmabuf_toplevel(
    capture: &mut CaptureRegistry,
    key: ToplevelKey,
    bounds_width: i32,
    bounds_height: i32,
    frame_damage: &[CapturePixelRect],
    job_id: CaptureJobId,
    result: Result<Option<OwnedFd>, crate::render::RendererError>,
    timestamp: CaptureTimestamp,
) {
    let Some(job) = capture.jobs.get(&job_id) else {
        return;
    };
    if job.status != CaptureJobStatus::Queued || job.target != CaptureTarget::Toplevel(key) {
        return;
    }
    let cursor = job.cursor;
    let with_damage = job.with_damage;
    let client_id = job.buffer.client_id();
    let Some(stored) = job.pixel_rect else {
        return;
    };
    if bounds_width != stored.width || bounds_height != stored.height {
        mark_failed(capture, job_id, false);
        return;
    }
    let fence = match result {
        Ok(fence) => fence,
        Err(error) => {
            mark_failed(capture, job_id, rejects_buffer(&error));
            return;
        }
    };
    let damage =
        take_toplevel_damage(capture, client_id, key, cursor, stored, with_damage, frame_damage);
    finish_gpu_job(capture, job_id, stored, damage, fence, timestamp);
}

fn take_toplevel_damage(
    capture: &mut CaptureRegistry,
    client_id: ClientId,
    key: ToplevelKey,
    cursor: CaptureCursor,
    rect: CapturePixelRect,
    with_damage: bool,
    frame_damage: &[CapturePixelRect],
) -> Vec<CapturePixelRect> {
    let entry = capture
        .toplevel_damage
        .entry((client_id, key, cursor))
        .or_default();
    if entry.started {
        entry.rects.extend(frame_damage.iter().copied());
    }
    if !with_damage {
        return Vec::new();
    }
    let damage = if entry.started {
        clip_damage_to_capture(&entry.rects, rect)
    } else {
        vec![CapturePixelRect { x: 0, y: 0, width: rect.width, height: rect.height }]
    };
    entry.started = true;
    entry.rects.clear();
    damage
}

pub(crate) fn output_removed(state: &mut State, dispatcher: &mut Dispatcher, output_id: OutputId) {
    let target = CaptureTarget::Output(output_id);
    let mut clients = BTreeSet::new();
    let sessions: Vec<_> = state
        .capture
        .sessions
        .iter()
        .filter(|slot| slot.target == target)
        .copied()
        .collect();
    for slot in sessions {
        let client_id = slot.session.client_id();
        state
            .capture
            .enqueue(client_id, Pending::StopSession(slot.session));
        clients.insert(client_id);
    }
    state.capture.sessions.retain(|slot| slot.target != target);

    let frames: Vec<_> = state
        .capture
        .ext_frames
        .iter()
        .filter(|slot| slot.target == target)
        .copied()
        .collect();
    for slot in frames {
        let client_id = slot.frame.client_id();
        state
            .capture
            .enqueue(client_id, Pending::FailExtFrame(slot.frame));
        clients.insert(client_id);
    }
    state
        .capture
        .ext_frames
        .retain(|slot| slot.target != target);

    let screencopy: Vec<_> = state
        .capture
        .screencopy
        .iter()
        .filter(|slot| slot.output_id == output_id)
        .copied()
        .collect();
    for slot in screencopy {
        let client_id = slot.frame.client_id();
        state
            .capture
            .enqueue(client_id, Pending::FailScreencopy(slot.frame));
        clients.insert(client_id);
    }
    state
        .capture
        .screencopy
        .retain(|slot| slot.output_id != output_id);
    fail_queued_jobs(state, target);
    state
        .capture
        .damage
        .retain(|(_, damaged, _), _| *damaged != output_id);
    dispatch_deliver(dispatcher, clients);
}

pub(crate) fn pointer_released(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    pointer: Resolved<WlPointerId>,
) {
    let mut clients = BTreeSet::new();
    let sessions: Vec<_> = state
        .capture
        .sessions
        .iter()
        .filter(|slot| slot.pointer == Some(pointer))
        .copied()
        .collect();
    for slot in sessions {
        let client_id = slot.session.client_id();
        state
            .capture
            .enqueue(client_id, Pending::StopSession(slot.session));
        clients.insert(client_id);
    }
    state
        .capture
        .sessions
        .retain(|slot| slot.pointer != Some(pointer));

    let frames: Vec<_> = state
        .capture
        .ext_frames
        .iter()
        .filter(|slot| slot.pointer == Some(pointer))
        .copied()
        .collect();
    for slot in frames {
        let client_id = slot.frame.client_id();
        state
            .capture
            .enqueue(client_id, Pending::FailExtFrame(slot.frame));
        clients.insert(client_id);
    }
    state
        .capture
        .ext_frames
        .retain(|slot| slot.pointer != Some(pointer));
    dispatch_deliver(dispatcher, clients);
}

/// Create one toplevel identity and queue its initial events for every live list.
pub(crate) fn announce_toplevel(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    title: impl Into<String>,
    app_id: impl Into<String>,
) -> ToplevelKey {
    state.capture.next_toplevel = state.capture.next_toplevel.saturating_add(1);
    let key = ToplevelKey(state.capture.next_toplevel);
    let title = title.into();
    let app_id = app_id.into();
    debug_assert!(key.identifier().len() <= 32);
    debug_assert!(key
        .identifier()
        .bytes()
        .all(|byte| byte.is_ascii() && !byte.is_ascii_control()));
    state.capture.toplevels.insert(
        key,
        ToplevelRecord {
            closed: false,
            title: title.clone(),
            app_id: app_id.clone(),
            tag: None,
            description: None,
            icon: None,
            activated: false,
            maximized: false,
            fullscreen: false,
            outputs: BTreeSet::new(),
            parent: None,
        },
    );
    let subscribers = state.capture.subscribers.clone();
    let mut clients = BTreeSet::new();
    for subscriber in subscribers {
        if subscriber.is_finished(state) {
            continue;
        }
        state.capture.enqueue(
            subscriber.client_id(),
            Pending::Announce { key, title: title.clone(), app_id: app_id.clone() },
        );
        clients.insert(subscriber.client_id());
    }
    dispatch_deliver(dispatcher, clients);
    crate::ipc::mark_dirty_topics(
        state,
        dispatcher,
        crate::ipc::TopicMask::FOCUSED_WINDOW
            | crate::ipc::TopicMask::WINDOWS
            | crate::ipc::TopicMask::WORKSPACES,
    );
    key
}

/// Unmap a toplevel: close its handles and stop sessions that captured it.
pub(crate) fn close_toplevel(state: &mut State, dispatcher: &mut Dispatcher, key: ToplevelKey) {
    let already_closed = match state.capture.toplevels.get_mut(&key) {
        Some(record) if !record.closed => {
            record.closed = true;
            false
        }
        _ => true,
    };
    if already_closed {
        return;
    }
    state.capture.retain_pending(|item| match item {
        Pending::Announce { key: announced, .. }
        | Pending::Retitle { key: announced, .. }
        | Pending::Reapp { key: announced, .. }
        | Pending::ShellState { key: announced, .. }
        | Pending::OutputEntered { key: announced, .. }
        | Pending::OutputLeft { key: announced, .. }
        | Pending::ParentChanged { key: announced, .. } => *announced != key,
        _ => true,
    });
    state
        .capture
        .announced
        .retain(|(_, announced)| *announced != key);
    state
        .capture
        .by_window
        .retain(|_, announced| *announced != key);
    fail_queued_jobs(state, CaptureTarget::Toplevel(key));
    state
        .capture
        .toplevel_damage
        .retain(|(_, damaged, _), _| *damaged != key);
    state.capture.toplevel_generations.remove(&key);

    let mut clients = BTreeSet::new();
    let handles = state.capture.handles_for(key);
    for handle in handles {
        state
            .capture
            .enqueue(handle.client_id(), Pending::CloseHandle(handle));
        clients.insert(handle.client_id());
    }
    let wlr_handles = state.capture.wlr_handles_for(key);
    for slot in wlr_handles {
        state
            .capture
            .enqueue(slot.handle.client_id(), Pending::CloseWlrHandle(slot.handle));
        clients.insert(slot.handle.client_id());
    }
    let target = CaptureTarget::Toplevel(key);
    let sessions: Vec<_> = state
        .capture
        .sessions
        .iter()
        .filter(|slot| slot.target == target)
        .copied()
        .collect();
    for slot in sessions {
        state
            .capture
            .enqueue(slot.session.client_id(), Pending::StopSession(slot.session));
        clients.insert(slot.session.client_id());
    }
    state.capture.sessions.retain(|slot| slot.target != target);
    let frames: Vec<_> = state
        .capture
        .ext_frames
        .iter()
        .filter(|slot| slot.target == target)
        .copied()
        .collect();
    for slot in frames {
        state
            .capture
            .enqueue(slot.frame.client_id(), Pending::FailExtFrame(slot.frame));
        clients.insert(slot.frame.client_id());
    }
    state
        .capture
        .ext_frames
        .retain(|slot| slot.target != target);
    clients.extend(clear_parent_references(state, dispatcher, key));
    crate::ipc::mark_dirty_topics(
        state,
        dispatcher,
        crate::ipc::TopicMask::FOCUSED_WINDOW
            | crate::ipc::TopicMask::WINDOWS
            | crate::ipc::TopicMask::WORKSPACES
            | crate::ipc::TopicMask::ANR,
    );
    dispatch_deliver(dispatcher, clients);
}

fn record_mut(state: &mut State, key: ToplevelKey) -> Option<&mut ToplevelRecord> {
    let record = state.capture.toplevels.get_mut(&key)?;
    (!record.closed).then_some(record)
}

fn is_announced(state: &State, key: ToplevelKey) -> bool {
    state
        .capture
        .announced
        .iter()
        .any(|(_, announced)| *announced == key)
        || state
            .capture
            .wlr_handles
            .iter()
            .any(|slot| slot.key == key && !slot.closed)
}

fn watcher_clients(state: &State, key: ToplevelKey) -> BTreeSet<ClientId> {
    let mut clients: BTreeSet<_> = state
        .capture
        .announced
        .iter()
        .filter(|(_, announced)| *announced == key)
        .map(|(list, _)| list.client_id())
        .collect();
    clients.extend(
        state
            .capture
            .wlr_handles
            .iter()
            .filter(|slot| slot.key == key && !slot.closed)
            .map(|slot| slot.handle.client_id()),
    );
    clients
}

fn enqueue_if_announced(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    key: ToplevelKey,
    item: Pending,
) {
    if !is_announced(state, key) {
        return;
    }
    let clients = watcher_clients(state, key);
    for client_id in clients.iter().copied() {
        state.capture.enqueue(client_id, item.clone());
    }
    dispatch_deliver(dispatcher, clients);
}

fn note_shell_state(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    key: ToplevelKey,
    maximized: bool,
    fullscreen: bool,
) {
    let activated = {
        let Some(record) = record_mut(state, key) else {
            return;
        };
        if record.maximized == maximized && record.fullscreen == fullscreen {
            return;
        }
        record.maximized = maximized;
        record.fullscreen = fullscreen;
        record.activated
    };
    enqueue_if_announced(
        state,
        dispatcher,
        key,
        Pending::ShellState { key, activated, maximized, fullscreen },
    );
}

fn note_parent(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    key: ToplevelKey,
    parent: Option<ToplevelKey>,
) {
    let changed = {
        let Some(record) = record_mut(state, key) else {
            return;
        };
        if record.parent == parent {
            return;
        }
        record.parent = parent;
        true
    };
    if changed {
        enqueue_if_announced(state, dispatcher, key, Pending::ParentChanged { key, parent });
    }
}

fn clear_parent_references(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    parent: ToplevelKey,
) -> BTreeSet<ClientId> {
    let children: Vec<ToplevelKey> = state
        .capture
        .toplevels
        .iter()
        .filter(|(_, record)| !record.closed && record.parent == Some(parent))
        .map(|(key, _)| *key)
        .collect();
    let mut clients = BTreeSet::new();
    for child in children {
        note_parent(state, dispatcher, child, None);
        if is_announced(state, child) {
            clients.extend(
                state
                    .capture
                    .announced
                    .iter()
                    .filter(|(_, announced)| *announced == child)
                    .map(|(list, _)| list.client_id()),
            );
        }
    }
    clients
}

/// `xdg_toplevel.configure` sent `maximized` and `fullscreen`. Stored even while the window is
/// still unmapped, then copied onto the record at map.
pub(crate) fn note_window_state(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    window: WindowId,
    maximized: bool,
    fullscreen: bool,
) {
    let Some(key) = state.capture.by_window.get(&window).copied() else {
        return;
    };
    note_shell_state(state, dispatcher, key, maximized, fullscreen);
    // Unchanged bits still mark dirty. The snapshot diff sends nothing.
    crate::ipc::mark_dirty_topics(
        state,
        dispatcher,
        crate::ipc::TopicMask::FOCUSED_WINDOW | crate::ipc::TopicMask::WINDOWS,
    );
}

/// Copy the layout's maximized and fullscreen bits onto a window whose role publishes no configure.
///
/// An unchanged record queues nothing.
pub(crate) fn sync_layout_shell_state(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    window: WindowId,
) {
    note_window_state(
        state,
        dispatcher,
        window,
        state.window_is_maximized(window),
        state.window_is_fullscreen(window),
    );
}

pub(crate) fn note_window_parent(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    window: WindowId,
    parent: Option<WindowId>,
) {
    let Some(key) = state.capture.by_window.get(&window).copied() else {
        return;
    };
    let parent_key = parent.and_then(|parent| state.capture.by_window.get(&parent).copied());
    note_parent(state, dispatcher, key, parent_key);
}

fn adopt_children_of(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    parent: WindowId,
    parent_key: ToplevelKey,
) {
    let mapped: Vec<WindowId> = state.capture.by_window.keys().copied().collect();
    let children: Vec<WindowId> = mapped
        .into_iter()
        .filter(|window| {
            state
                .toplevel(*window)
                .and_then(|toplevel| toplevel.parent_window())
                == Some(parent)
        })
        .collect();
    for child in children {
        if let Some(child_key) = state.capture.by_window.get(&child).copied() {
            note_parent(state, dispatcher, child_key, Some(parent_key));
        }
    }
}

pub(crate) fn sync_activated_from_keyboard_focus(state: &mut State, dispatcher: &mut Dispatcher) {
    let active = keyboard_activated_toplevels(state);
    apply_activated(state, dispatcher, &active);
}

fn apply_activated(state: &mut State, dispatcher: &mut Dispatcher, active: &[ToplevelKey]) {
    let changes: Vec<(ToplevelKey, bool)> = state
        .capture
        .toplevels
        .iter()
        .filter(|(_, record)| !record.closed)
        .filter_map(|(key, record)| {
            let activated = active.contains(key);
            (record.activated != activated).then_some((*key, activated))
        })
        .collect();
    if !changes.is_empty() {
        crate::ipc::mark_dirty_topics(
            state,
            dispatcher,
            crate::ipc::TopicMask::FOCUSED_WINDOW | crate::ipc::TopicMask::WORKSPACES,
        );
    }
    for (key, activated) in changes {
        let item = {
            let Some(record) = record_mut(state, key) else {
                continue;
            };
            record.activated = activated;
            Pending::ShellState {
                key,
                activated,
                maximized: record.maximized,
                fullscreen: record.fullscreen,
            }
        };
        enqueue_if_announced(state, dispatcher, key, item);
    }
}

/// Toplevels any live seat's keyboard focus is on.
fn keyboard_activated_toplevels(state: &State) -> Vec<ToplevelKey> {
    state
        .seats
        .ids()
        .into_iter()
        .filter_map(|seat| {
            let focus = state.seats[seat].keyboard_focus()?;
            let root = state
                .root_surface_for_surface(focus.surface)
                .unwrap_or(focus.surface);
            let window = state.window_for_root(root)?;
            state.capture.by_window.get(&window).copied()
        })
        .collect()
}

/// Copy the window root's `wl_surface` output membership.
pub(crate) fn sync_toplevel_outputs(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    window: WindowId,
) {
    let Some(surface) = state.window_root_surface(window) else {
        return;
    };
    let Some(key) = state.capture.by_window.get(&window).copied() else {
        return;
    };
    let next = surface
        .try_ref(state)
        .map(|surface| {
            surface
                .output_membership_ids()
                .into_iter()
                .collect::<BTreeSet<_>>()
        })
        .unwrap_or_default();
    let (entered, left) = {
        let Some(record) = record_mut(state, key) else {
            return;
        };
        if record.outputs == next {
            return;
        }
        let entered: Vec<OutputId> = next.difference(&record.outputs).copied().collect();
        let left: Vec<OutputId> = record.outputs.difference(&next).copied().collect();
        record.outputs = next;
        (entered, left)
    };
    for output in entered {
        enqueue_if_announced(state, dispatcher, key, Pending::OutputEntered { key, output });
    }
    for output in left {
        enqueue_if_announced(state, dispatcher, key, Pending::OutputLeft { key, output });
    }
}

pub fn deliver(client: &mut Client, state: &mut State, dispatcher: &mut ClientDispatcher) {
    let Some(pending) = state.capture.pending.remove(&client.client_id()) else {
        return;
    };
    // Create every wlr handle before sending details. A child's parent event can then point
    // at a handle created for the same manager in this delivery, matching wlroots' bind.
    let mut created = Vec::new();
    let mut rest = Vec::new();
    for item in pending {
        match item {
            Pending::Announce { key, title, app_id } => {
                if state.capture.toplevel_is_open(key) {
                    announce_to_client(client, state, dispatcher, key, &title, &app_id);
                    created.extend(create_wlr_handles(client, state, dispatcher, key));
                }
            }
            other => rest.push(other),
        }
    }
    for handle in created {
        send_wlr_initial(client, state, dispatcher, handle);
    }
    // One `done` for every wlr update in this delivery. wlroots does the same with an idle
    // callback after the changes from one turn. `closed` is not followed by `done`.
    let mut wlr_updated = BTreeSet::new();
    for item in rest {
        match item {
            Pending::StopSession(session) => {
                if let Some(session) = session.try_ref_mut(state) {
                    session.mark_stopped(dispatcher);
                }
            }
            Pending::FailExtFrame(frame) => {
                if let Some(frame) = frame.try_ref_mut(state) {
                    frame.fail_stopped(dispatcher);
                }
            }
            Pending::FinishExtFrame { frame, job } => {
                let status = state.capture.jobs.get(&job).map(|job| job.status);
                let captured_gen = state
                    .capture
                    .jobs
                    .get(&job)
                    .and_then(|job| job.captured_generation);
                let sample = state.capture.samples.get(&job).cloned();
                let reason = ext_failure_reason(state, job);
                let session_id = frame.try_ref(state).map(|f| f.session());
                if status != Some(CaptureJobStatus::Written)
                    && reason
                        == crate::protocol_generated::ext_image_copy_capture_frame_v1::FailureReason::BufferConstraints
                            as u32
                {
                    if let Some((target, pointer, advertised, advertised_dmabuf)) =
                        session_id.and_then(|s| s.try_ref(state)).map(|s| {
                            (
                                s.target(),
                                s.pointer(),
                                s.advertised_size(),
                                s.advertised_dmabuf(),
                            )
                        })
                    {
                        let cursor_seat = pointer.map(|pointer| {
                            pointer
                                .try_ref(state)
                                .map(|pointer| pointer.seat())
                                .unwrap_or(SeatId::TOMBSTONE)
                        });
                        let size = image_copy_buffer_size(state, target, cursor_seat);
                        let dmabuf = crate::capture_dmabuf::session_dmabuf_constraints(
                            state,
                            target,
                            cursor_seat.is_some(),
                        );
                        if advertised != size || advertised_dmabuf != dmabuf {
                            if let Some(session) = session_id.and_then(|s| s.try_ref_mut(state)) {
                                session.send_constraints(size, dmabuf, dispatcher);
                            }
                        }
                    }
                }
                let mut succeeded = false;
                if let Some(frame) = frame.try_ref_mut(state) {
                    if let (Some(CaptureJobStatus::Written), Some(sample)) = (status, sample) {
                        frame.ready(&sample, dispatcher);
                        succeeded = true;
                    } else {
                        frame.fail_reason(reason, dispatcher);
                    }
                }
                if succeeded && captured_gen.is_some() {
                    if let Some(session) = session_id.and_then(|s| s.try_ref_mut(state)) {
                        session.set_last_captured_generation(captured_gen);
                    }
                }
                state.capture.jobs.remove(&job);
                state.capture.samples.remove(&job);
            }
            Pending::CursorLeft(cursor) => {
                if let Some(cursor) = cursor.try_ref_mut(state) {
                    cursor.note_left(dispatcher);
                }
            }
            Pending::FailScreencopy(frame) => {
                if let Some(frame) = frame.try_ref_mut(state) {
                    frame.fail(dispatcher);
                }
            }
            Pending::FinishScreencopy { frame, job } => {
                let status = state.capture.jobs.get(&job).map(|job| job.status);
                let sample = state.capture.samples.get(&job).cloned();
                if let Some(frame) = frame.try_ref_mut(state) {
                    if let (Some(CaptureJobStatus::Written), Some(sample)) = (status, sample) {
                        frame.ready(&sample, dispatcher);
                    } else {
                        frame.fail(dispatcher);
                    }
                }
                state.capture.jobs.remove(&job);
                state.capture.samples.remove(&job);
            }
            Pending::CloseHandle(handle) => {
                if let Some(handle) = handle.try_ref_mut(state) {
                    handle.send_closed(dispatcher);
                }
            }
            Pending::CloseWlrHandle(handle) => {
                if let Some(slot) = state
                    .capture
                    .wlr_handles
                    .iter_mut()
                    .find(|slot| slot.handle == handle)
                {
                    slot.closed = true;
                }
                if let Some(handle) = handle.try_ref_mut(state) {
                    handle.send_closed(dispatcher);
                }
            }
            Pending::Retitle { key, title } => {
                for handle in state.capture.handles_for(key) {
                    if let Some(handle) = handle.try_ref_mut(state) {
                        handle.send_title(&title, dispatcher);
                    }
                }
                send_wlr_title(client, state, dispatcher, key, &title, &mut wlr_updated);
            }
            Pending::Reapp { key, app_id } => {
                for handle in state.capture.handles_for(key) {
                    if let Some(handle) = handle.try_ref_mut(state) {
                        handle.send_app_id(&app_id, dispatcher);
                    }
                }
                send_wlr_app_id(client, state, dispatcher, key, &app_id, &mut wlr_updated);
            }
            Pending::ShellState { key, activated, maximized, fullscreen } => {
                send_wlr_state(
                    client,
                    state,
                    dispatcher,
                    key,
                    activated,
                    maximized,
                    fullscreen,
                    &mut wlr_updated,
                );
            }
            Pending::OutputEntered { key, output } => {
                send_wlr_output(client, state, dispatcher, key, output, true, &mut wlr_updated);
            }
            Pending::OutputLeft { key, output } => {
                send_wlr_output(client, state, dispatcher, key, output, false, &mut wlr_updated);
            }
            Pending::ParentChanged { key, parent } => {
                send_wlr_parent(client, state, dispatcher, key, parent, &mut wlr_updated);
            }
            // Taken out of `rest` before this loop. Kept so the match stays exhaustive.
            Pending::Announce { .. } => unreachable!("announce is sent in the first pass"),
        }
    }
    for handle in wlr_updated {
        let closed = state
            .capture
            .wlr_handles
            .iter()
            .any(|slot| slot.handle == handle && slot.closed);
        if closed {
            continue;
        }
        let Some(object) = handle.try_ref(state) else {
            continue;
        };
        if !object.is_closed() {
            object.send_done(dispatcher);
        }
    }
}

fn announce_to_client(
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    key: ToplevelKey,
    title: &str,
    app_id: &str,
) {
    let lists: Vec<_> = state
        .capture
        .subscribers
        .iter()
        .copied()
        .filter_map(ToplevelSubscriber::ext_list)
        .filter(|list| list.client_id() == client.client_id())
        .filter(|list| list.try_ref(state).is_some_and(|list| !list.is_finished()))
        .collect();
    let lists: Vec<_> = lists
        .into_iter()
        .filter(|list| !state.capture.announced.contains(&(*list, key)))
        .collect();
    for list in lists {
        let handle_id = client.allocate_server_object_id::<ExtForeignToplevelHandleV1Id>();
        let (handle, _) = client.insert_object(
            state,
            ExtForeignToplevelHandleV1::new(handle_id, key, title.to_string(), app_id.to_string()),
        );
        state.capture.track_handle(handle, key);
        state.capture.announced.insert((list, key));
        list.rref(state).send_toplevel(handle_id, dispatcher);
        handle.rref(state).send_initial(dispatcher);
    }
}

fn create_wlr_handles(
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    key: ToplevelKey,
) -> Vec<Resolved<ZwlrForeignToplevelHandleV1Id>> {
    let managers: Vec<_> = state
        .capture
        .subscribers
        .iter()
        .copied()
        .filter_map(ToplevelSubscriber::wlr_manager)
        .filter(|manager| manager.client_id() == client.client_id())
        .filter(|manager| {
            !manager
                .try_ref(state)
                .is_none_or(|manager| manager.is_finished())
        })
        .filter(|manager| !state.capture.wlr_announced.contains(&(*manager, key)))
        .collect();
    let mut created = Vec::new();
    for manager in managers {
        let version = manager
            .try_ref(state)
            .map(|manager| manager.version())
            .unwrap_or(1);
        let handle_id = client.allocate_server_object_id::<ZwlrForeignToplevelHandleV1Id>();
        let (handle, _) = client.insert_object(
            state,
            ZwlrForeignToplevelHandleV1::new(handle_id, key, version, manager),
        );
        state.capture.track_wlr_handle(handle, manager, key);
        state.capture.wlr_announced.insert((manager, key));
        manager.rref(state).send_toplevel(handle_id, dispatcher);
        created.push(handle);
    }
    created
}

fn live_wlr_handles(
    client: &Client,
    state: &State,
    key: ToplevelKey,
) -> Vec<Resolved<ZwlrForeignToplevelHandleV1Id>> {
    state
        .capture
        .wlr_handles
        .iter()
        .filter(|slot| {
            slot.key == key && !slot.closed && slot.handle.client_id() == client.client_id()
        })
        .map(|slot| slot.handle)
        .collect()
}

/// Title, app id, entered outputs, state, and parent, then one `done`.
/// Strings are sent even when empty. A missing parent handle is omitted: the client destroyed it.
fn send_wlr_initial(
    client: &Client,
    state: &State,
    dispatcher: &mut ClientDispatcher,
    handle: Resolved<ZwlrForeignToplevelHandleV1Id>,
) {
    let Some(object) = handle.try_ref(state) else {
        return;
    };
    if object.is_closed() {
        return;
    }
    let version = object.version();
    let manager = object.manager();
    let key = object.key();
    let Some(record) = state.capture.toplevels.get(&key) else {
        return;
    };
    let title = record.title.clone();
    let app_id = record.app_id.clone();
    let outputs: Vec<OutputId> = record.outputs.iter().copied().collect();
    let parent = record.parent;
    let activated = record.activated;
    let maximized = record.maximized;
    let fullscreen = record.fullscreen;
    let object = handle.rref(state);
    object.send_title(&title, dispatcher);
    object.send_app_id(&app_id, dispatcher);
    for output in outputs {
        for wl_output in client.output_object_ids_for_output(state, output) {
            handle
                .rref(state)
                .send_output_enter(wl_output.wayland_id(), dispatcher);
        }
    }
    handle.rref(state).send_state(
        ZwlrForeignToplevelHandleV1::state_values(version, activated, maximized, fullscreen),
        dispatcher,
    );
    if version >= crate::protocol_generated::zwlr_foreign_toplevel_handle_v1::PARENT_SINCE {
        if let Some(parent) = wlr_parent_id(state, manager, parent) {
            handle.rref(state).send_parent(parent, dispatcher);
        }
    }
    handle.rref(state).send_done(dispatcher);
}

/// `None` means the client has no live handle for a parent that exists, so no event is sent.
/// A toplevel with no parent produces the null parent id.
fn wlr_parent_id(
    state: &State,
    manager: Resolved<ZwlrForeignToplevelManagerV1Id>,
    parent: Option<ToplevelKey>,
) -> Option<ZwlrForeignToplevelHandleV1Id> {
    match parent {
        None => Some(ZwlrForeignToplevelHandleV1Id::from(0)),
        Some(parent) => state.capture.wlr_handles.iter().find_map(|slot| {
            (slot.manager == manager && slot.key == parent && !slot.closed)
                .then_some(slot.handle.wayland_id())
        }),
    }
}

fn send_wlr_title(
    client: &Client,
    state: &State,
    dispatcher: &mut ClientDispatcher,
    key: ToplevelKey,
    title: &str,
    updated: &mut BTreeSet<Resolved<ZwlrForeignToplevelHandleV1Id>>,
) {
    for handle in live_wlr_handles(client, state, key) {
        let Some(object) = handle.try_ref(state) else {
            continue;
        };
        if object.is_closed() {
            continue;
        }
        object.send_title(title, dispatcher);
        updated.insert(handle);
    }
}

fn send_wlr_app_id(
    client: &Client,
    state: &State,
    dispatcher: &mut ClientDispatcher,
    key: ToplevelKey,
    app_id: &str,
    updated: &mut BTreeSet<Resolved<ZwlrForeignToplevelHandleV1Id>>,
) {
    for handle in live_wlr_handles(client, state, key) {
        let Some(object) = handle.try_ref(state) else {
            continue;
        };
        if object.is_closed() {
            continue;
        }
        object.send_app_id(app_id, dispatcher);
        updated.insert(handle);
    }
}

fn send_wlr_state(
    client: &Client,
    state: &State,
    dispatcher: &mut ClientDispatcher,
    key: ToplevelKey,
    activated: bool,
    maximized: bool,
    fullscreen: bool,
    updated: &mut BTreeSet<Resolved<ZwlrForeignToplevelHandleV1Id>>,
) {
    for handle in live_wlr_handles(client, state, key) {
        let Some(object) = handle.try_ref(state) else {
            continue;
        };
        if object.is_closed() {
            continue;
        }
        let version = object.version();
        object.send_state(
            ZwlrForeignToplevelHandleV1::state_values(version, activated, maximized, fullscreen),
            dispatcher,
        );
        updated.insert(handle);
    }
}

fn send_wlr_output(
    client: &Client,
    state: &State,
    dispatcher: &mut ClientDispatcher,
    key: ToplevelKey,
    output: OutputId,
    entered: bool,
    updated: &mut BTreeSet<Resolved<ZwlrForeignToplevelHandleV1Id>>,
) {
    for handle in live_wlr_handles(client, state, key) {
        let Some(object) = handle.try_ref(state) else {
            continue;
        };
        if object.is_closed() {
            continue;
        }
        let wl_outputs = client.output_object_ids_for_output(state, output);
        if wl_outputs.is_empty() {
            continue;
        }
        for wl_output in wl_outputs {
            if entered {
                handle
                    .rref(state)
                    .send_output_enter(wl_output.wayland_id(), dispatcher);
            } else {
                handle
                    .rref(state)
                    .send_output_leave(wl_output.wayland_id(), dispatcher);
            }
        }
        updated.insert(handle);
    }
}

fn send_wlr_parent(
    client: &Client,
    state: &State,
    dispatcher: &mut ClientDispatcher,
    key: ToplevelKey,
    parent: Option<ToplevelKey>,
    updated: &mut BTreeSet<Resolved<ZwlrForeignToplevelHandleV1Id>>,
) {
    for handle in live_wlr_handles(client, state, key) {
        let Some(object) = handle.try_ref(state) else {
            continue;
        };
        if object.is_closed()
            || object.version()
                < crate::protocol_generated::zwlr_foreign_toplevel_handle_v1::PARENT_SINCE
        {
            continue;
        }
        let Some(parent) = wlr_parent_id(state, object.manager(), parent) else {
            continue;
        };
        object.send_parent(parent, dispatcher);
        updated.insert(handle);
    }
}

/// Publish one mapped window. A later map gets a new identifier.
///
/// Title, app id, tag, description, and icon come from the toplevel trait. Shell bits come from
/// the xdg role's last configure. Another role sets them through [`sync_layout_shell_state`].
pub(crate) fn map_window(state: &mut State, dispatcher: &mut Dispatcher, window: WindowId) {
    if state.capture.by_window.contains_key(&window) {
        return;
    }
    let Some((title, app_id, parent, tag, description, icon)) =
        state.toplevel(window).map(|toplevel| {
            (
                toplevel.title().to_string(),
                toplevel.app_id().to_string(),
                toplevel.parent_window(),
                toplevel.tag().map(str::to_owned),
                toplevel.description().map(str::to_owned),
                toplevel.icon().map(|icon| icon.summary()),
            )
        })
    else {
        return;
    };
    let shell = state.window_role_object(window).and_then(|role| {
        state
            .objects
            .try_get(role)?
            .downcast_ref::<crate::wayland_objects::xdg_surface::xdg_toplevel::XdgToplevel>()
            .map(|toplevel| toplevel.published_shell_state())
    });
    let key = announce_toplevel(state, dispatcher, title, app_id);
    state.capture.by_window.insert(window, key);
    if let Some(record) = state.capture.toplevels.get_mut(&key) {
        record.tag = tag;
        record.description = description;
        record.icon = icon;
    }
    if let Some((maximized, fullscreen)) = shell {
        note_shell_state(state, dispatcher, key, maximized, fullscreen);
    }
    let parent_key = parent.and_then(|parent| state.capture.by_window.get(&parent).copied());
    note_parent(state, dispatcher, key, parent_key);
    adopt_children_of(state, dispatcher, window, key);
}

/// Stop listing and capturing a window that unmapped or was destroyed.
pub(crate) fn unmap_window(state: &mut State, dispatcher: &mut Dispatcher, window: WindowId) {
    crate::window_switcher::prune_unmapped_window(state, dispatcher, window);
    let Some(key) = state.capture.by_window.remove(&window) else {
        return;
    };
    close_toplevel(state, dispatcher, key);
}

pub(crate) fn retitle_window(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    window: WindowId,
    title: String,
) {
    update_window_detail(state, dispatcher, window, true, title);
}

pub(crate) fn reapp_window(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    window: WindowId,
    app_id: String,
) {
    update_window_detail(state, dispatcher, window, false, app_id);
}

fn update_window_detail(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    window: WindowId,
    title: bool,
    value: String,
) {
    let Some(key) = state.capture.by_window.get(&window).copied() else {
        return;
    };
    let Some(record) = state.capture.toplevels.get_mut(&key) else {
        return;
    };
    if record.closed {
        return;
    }
    if title {
        if record.title == value {
            return;
        }
        record.title = value.clone();
    } else {
        if record.app_id == value {
            return;
        }
        record.app_id = value.clone();
    }
    crate::ipc::mark_dirty_topics(
        state,
        dispatcher,
        crate::ipc::TopicMask::FOCUSED_WINDOW
            | crate::ipc::TopicMask::WINDOWS
            | crate::ipc::TopicMask::ANR,
    );
    let mut clients: BTreeSet<_> = state
        .capture
        .handles_for(key)
        .into_iter()
        .map(|handle| handle.client_id())
        .collect();
    clients.extend(
        state
            .capture
            .wlr_handles
            .iter()
            .filter(|slot| slot.key == key && !slot.closed)
            .map(|slot| slot.handle.client_id()),
    );
    for client_id in clients.iter().copied() {
        let item = if title {
            Pending::Retitle { key, title: value.clone() }
        } else {
            Pending::Reapp { key, app_id: value.clone() }
        };
        state.capture.enqueue(client_id, item);
    }
    dispatch_deliver(dispatcher, clients);
}

/// Send every currently mapped toplevel to a list that just bound.
pub(crate) fn sync_mapped_toplevels(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    list: Resolved<ExtForeignToplevelListV1Id>,
) {
    if list.try_ref(state).is_none_or(|list| list.is_finished()) {
        return;
    }
    let open: Vec<_> = state
        .capture
        .toplevels
        .iter()
        .filter(|(_, record)| !record.closed)
        .map(|(key, record)| (*key, record.title.clone(), record.app_id.clone()))
        .collect();
    if open.is_empty() {
        return;
    }
    let client_id = list.client_id();
    for (key, title, app_id) in open {
        state
            .capture
            .enqueue(client_id, Pending::Announce { key, title, app_id });
    }
    dispatch_deliver(dispatcher, BTreeSet::from([client_id]));
}

/// Send every currently mapped toplevel to a wlr manager that just bound.
/// The root `wl_surface` for a mapped window, when this key still has one.
pub(crate) fn root_surface_for_toplevel_key(
    state: &State,
    key: ToplevelKey,
) -> Option<Resolved<WlSurfaceId>> {
    state.window_root_surface(window_for_toplevel_key(state, key)?)
}

pub(crate) fn sync_wlr_manager(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    manager: Resolved<ZwlrForeignToplevelManagerV1Id>,
) {
    if manager
        .try_ref(state)
        .is_none_or(|manager| manager.is_finished())
    {
        return;
    }
    let open: Vec<_> = state
        .capture
        .toplevels
        .iter()
        .filter(|(_, record)| !record.closed)
        .map(|(key, record)| (*key, record.title.clone(), record.app_id.clone()))
        .collect();
    if open.is_empty() {
        return;
    }
    let client_id = manager.client_id();
    for (key, title, app_id) in open {
        state
            .capture
            .enqueue(client_id, Pending::Announce { key, title, app_id });
    }
    dispatch_deliver(dispatcher, BTreeSet::from([client_id]));
}

/// A client bound `wl_output` after the handle already existed. Send `output_enter` for that
/// object only, then one `done`, for each toplevel currently on this output.
pub(crate) fn replay_wlr_toplevel_output(
    client: &Client,
    state: &State,
    dispatcher: &mut ClientDispatcher,
    output_id: OutputId,
    wl_output: Resolved<WlOutputId>,
) {
    let handles: Vec<_> = state
        .capture
        .wlr_handles
        .iter()
        .filter(|slot| {
            slot.handle.client_id() == client.client_id()
                && !slot.closed
                && state
                    .capture
                    .toplevels
                    .get(&slot.key)
                    .is_some_and(|record| record.outputs.contains(&output_id))
        })
        .map(|slot| slot.handle)
        .collect();
    let wl_output = wl_output.wayland_id();
    for handle in handles {
        let Some(object) = handle.try_ref(state) else {
            continue;
        };
        if object.is_closed() {
            continue;
        }
        object.send_output_enter(wl_output, dispatcher);
        object.send_done(dispatcher);
    }
}

fn dispatch_deliver(dispatcher: &mut Dispatcher, clients: BTreeSet<ClientId>) {
    for client_id in clients {
        dispatcher.dispatch_to(client_id, ClientAction::DeliverCaptureEvents);
    }
}

/// Title, app id, and fullscreen of one open toplevel.
///
/// `None` when `window` has no capture record, or that record is already closed.
pub(crate) struct ToplevelInfo<'a> {
    pub title: &'a str,
    pub app_id: &'a str,
    pub fullscreen: bool,
    pub tag: Option<&'a str>,
    pub description: Option<&'a str>,
    pub icon: Option<&'a IconSummary>,
    pub identifier: String,
}

pub(crate) fn toplevel_info(state: &State, window: WindowId) -> Option<ToplevelInfo<'_>> {
    let key = state.capture.by_window.get(&window).copied()?;
    let record = state.capture.toplevels.get(&key)?;
    if record.closed {
        return None;
    }
    Some(ToplevelInfo {
        title: &record.title,
        app_id: &record.app_id,
        fullscreen: record.fullscreen,
        tag: record.tag.as_deref(),
        description: record.description.as_deref(),
        icon: record.icon.as_ref(),
        identifier: key.identifier(),
    })
}

pub(crate) fn toplevel_key_for_window(state: &State, window: WindowId) -> Option<ToplevelKey> {
    let key = state.capture.by_window.get(&window).copied()?;
    let record = state.capture.toplevels.get(&key)?;
    (!record.closed).then_some(key)
}

pub(crate) fn mapped_window_ids(state: &State) -> Vec<WindowId> {
    let mut ids: Vec<WindowId> = state
        .capture
        .by_window
        .iter()
        .filter_map(|(&window, &key)| {
            let record = state.capture.toplevels.get(&key)?;
            (!record.closed).then_some(window)
        })
        .collect();
    ids.sort_by_key(|id| id.as_u64());
    ids
}

pub(crate) fn note_window_metadata(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    window: WindowId,
    tag: Option<String>,
    description: Option<String>,
    icon: Option<IconSummary>,
) {
    let Some(&key) = state.capture.by_window.get(&window) else {
        return;
    };
    let Some(record) = state.capture.toplevels.get_mut(&key) else {
        return;
    };
    if record.closed
        || (record.tag == tag && record.description == description && record.icon == icon)
    {
        return;
    }
    record.tag = tag;
    record.description = description;
    record.icon = icon;
    crate::ipc::mark_dirty_topics(
        state,
        dispatcher,
        crate::ipc::TopicMask::FOCUSED_WINDOW | crate::ipc::TopicMask::WINDOWS,
    );
}

/// One open foreign-toplevel record, for tests.
#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct TestToplevel {
    pub(crate) key: ToplevelKey,
    pub(crate) title: String,
    pub(crate) app_id: String,
    pub(crate) activated: bool,
    pub(crate) maximized: bool,
    pub(crate) fullscreen: bool,
    pub(crate) parent: Option<ToplevelKey>,
    pub(crate) outputs: BTreeSet<OutputId>,
    pub(crate) ext_handles: Vec<Resolved<ExtForeignToplevelHandleV1Id>>,
    pub(crate) wlr_handles: Vec<Resolved<ZwlrForeignToplevelHandleV1Id>>,
}

/// The open record for `window`. A missing map, or a closed record, is `None`.
#[cfg(test)]
pub(crate) fn test_toplevel_for_window(state: &State, window: WindowId) -> Option<TestToplevel> {
    let key = state.capture.by_window.get(&window).copied()?;
    let record = state.capture.toplevels.get(&key)?;
    if record.closed {
        return None;
    }
    let ext_handles = state
        .capture
        .handles_for(key)
        .into_iter()
        .filter(|handle| {
            handle
                .try_ref(state)
                .is_some_and(|handle| !handle.is_closed())
        })
        .collect();
    let wlr_handles = state
        .capture
        .wlr_handles_for(key)
        .into_iter()
        .map(|slot| slot.handle)
        .collect();
    Some(TestToplevel {
        key,
        title: record.title.clone(),
        app_id: record.app_id.clone(),
        activated: record.activated,
        maximized: record.maximized,
        fullscreen: record.fullscreen,
        parent: record.parent,
        outputs: record.outputs.clone(),
        ext_handles,
        wlr_handles,
    })
}

#[cfg(test)]
pub(crate) fn test_toplevel_is_open(state: &State, key: ToplevelKey) -> bool {
    state.capture.toplevel_is_open(key)
}

/// Size and status of one queued or finished copy.
#[cfg(test)]
pub(crate) struct TestCaptureJob {
    pub(crate) width: i32,
    pub(crate) height: i32,
    pub(crate) queued: bool,
    pub(crate) failed: bool,
}

#[cfg(test)]
pub(crate) fn test_capture_job(state: &State, id: CaptureJobId) -> Option<TestCaptureJob> {
    let job = state.capture.jobs.get(&id)?;
    Some(TestCaptureJob {
        width: job.width,
        height: job.height,
        queued: job.status == CaptureJobStatus::Queued,
        failed: job.status == CaptureJobStatus::Failed,
    })
}

#[cfg(test)]
pub(crate) fn test_request(object: u32, opcode: u16, words: u16) -> crate::clients::RawEvent {
    crate::clients::RawEvent::new(
        crate::protocol_generated::WaylandId::from(object),
        opcode,
        words.into(),
    )
}

#[cfg(test)]
pub(crate) fn test_dispatch<K>(
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut Dispatcher,
    object: K,
    event: crate::clients::RawEvent,
) where
    K: crate::object::IdToObject + Into<crate::protocol_generated::WaylandId> + Copy,
{
    let mut client_dispatcher = client.test_dispatcher(dispatcher);
    client_dispatcher.set_requester_object_id_for_tests(object.into());
    client
        .dispatch_request_for_tests(
            object,
            state,
            crate::test_support::raw_request_from_event(event),
            &mut client_dispatcher,
        )
        .unwrap();
}

#[cfg(test)]
pub(crate) fn test_sent_opcodes(dispatcher: &Dispatcher, object: u32) -> Vec<u32> {
    let mut opcodes = Vec::new();
    dispatcher.test_for_each_sent_event(|event| {
        let buffer = &event.buffer;
        if buffer.len() >= 8 && u32::from_ne_bytes(buffer[0..4].try_into().unwrap()) == object {
            opcodes.push(u32::from_ne_bytes(buffer[4..8].try_into().unwrap()) & 0xffff);
        }
    });
    opcodes
}

#[cfg(test)]
pub(crate) fn test_sent(dispatcher: &Dispatcher, object: u32, opcode: u32) -> bool {
    dispatcher.test_has_sent_event(|event| {
        let buffer = &event.buffer;
        buffer.len() >= 8
            && u32::from_ne_bytes(buffer[0..4].try_into().unwrap()) == object
            && u32::from_ne_bytes(buffer[4..8].try_into().unwrap()) & 0xffff == opcode
    })
}

#[cfg(test)]
pub(crate) fn test_sent_arg(dispatcher: &Dispatcher, object: u32, opcode: u32, value: u32) -> bool {
    dispatcher.test_has_sent_event(|event| {
        let buffer = &event.buffer;
        buffer.len() >= 12
            && u32::from_ne_bytes(buffer[0..4].try_into().unwrap()) == object
            && u32::from_ne_bytes(buffer[4..8].try_into().unwrap()) & 0xffff == opcode
            && u32::from_ne_bytes(buffer[8..12].try_into().unwrap()) == value
    })
}

#[cfg(test)]
pub(crate) fn test_closed(dispatcher: &Dispatcher, client: &Client) -> bool {
    dispatcher.test_has_queued_action::<crate::clients::ClientManagerAction>(|action| {
        matches!(action, crate::clients::ClientManagerAction::Close { id } if *id == client.client_id())
    })
}

#[cfg(test)]
pub(crate) fn test_deliver(client: &mut Client, state: &mut State, dispatcher: &mut Dispatcher) {
    use crate::runner::Model;
    client
        .process(state, ClientAction::DeliverCaptureEvents, dispatcher)
        .unwrap();
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            clients::{ClientAction, RawEvent},
            protocol_generated::{
                Constants, ExtForeignToplevelImageCaptureSourceManagerV1Id,
                ExtForeignToplevelListV1Id, ExtImageCaptureSourceV1Id,
                ExtImageCopyCaptureCursorSessionV1Id, ExtImageCopyCaptureFrameV1Id,
                ExtImageCopyCaptureManagerV1Id, ExtImageCopyCaptureSessionV1Id,
                ExtOutputImageCaptureSourceManagerV1Id, WlBufferId, WlOutputId, WlPointerId,
                ZwlrScreencopyFrameV1Id, ZwlrScreencopyManagerV1Id,
            },
            runner::Model,
            test_support::{state_for_tests, test_client_and_dispatcher, test_output_drm1},
            wayland_objects::{
                ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
                ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1,
                ext_image_copy_capture_cursor_session_v1::ExtImageCopyCaptureCursorSessionV1,
                ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1,
                ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1,
                ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
                ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
                wl_buffer::{NewWlBufferParams, WlBuffer},
                wl_output::WlOutput,
                wl_pointer::WlPointer,
                zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
                zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
            },
        },
    };

    const OUTPUT_OBJECT: u32 = 20;
    const BUFFER: u32 = 21;

    fn client_state() -> (crate::clients::Client, Dispatcher, State) {
        let (client, dispatcher) = test_client_and_dispatcher(1);
        (client, dispatcher, state_for_tests())
    }

    fn insert_output(client: &mut crate::clients::Client, state: &mut State) -> OutputId {
        let output_id = state.insert_output(test_output_drm1(0, 0, 640, 480));
        client.insert_object(state, WlOutput::new(WlOutputId::from(OUTPUT_OBJECT), output_id, 4));
        output_id
    }

    fn insert_buffer(client: &mut crate::clients::Client, state: &mut State) {
        let bytes = vec![0u8; 16];
        client.insert_object(
            state,
            WlBuffer::new(NewWlBufferParams {
                id: WlBufferId::from(BUFFER),
                offset: 0,
                width: 2,
                height: 2,
                stride: 8,
                format: &crate::drm::ARGB8888,
                mem: crate::wayland_objects::wl_shm_pool::shared_memory_from_bytes(&bytes),
            })
            .unwrap(),
        );
    }

    fn with_id(
        mut event: RawEvent,
        id: impl Into<crate::protocol_generated::WaylandId>,
    ) -> RawEvent {
        event.id(id.into());
        event
    }

    #[test]
    fn capture_globals_are_advertised_at_their_implemented_versions() {
        let state = state_for_tests();
        for (interface, version) in [
            (ZwlrScreencopyManagerV1::INTERFACE_NAME, ZwlrScreencopyManagerV1::INTERFACE_VERSION),
            (
                ExtImageCopyCaptureManagerV1::INTERFACE_NAME,
                ExtImageCopyCaptureManagerV1::INTERFACE_VERSION,
            ),
            (
                ExtOutputImageCaptureSourceManagerV1::INTERFACE_NAME,
                ExtOutputImageCaptureSourceManagerV1::INTERFACE_VERSION,
            ),
            (
                ExtForeignToplevelImageCaptureSourceManagerV1::INTERFACE_NAME,
                ExtForeignToplevelImageCaptureSourceManagerV1::INTERFACE_VERSION,
            ),
            (ExtForeignToplevelListV1::INTERFACE_NAME, ExtForeignToplevelListV1::INTERFACE_VERSION),
        ] {
            let advertised = state.globals.iter().find_map(|(_, global)| {
                (global.interface().0 == interface).then_some(global.interface().1)
            });
            assert_eq!(advertised, Some(version), "{interface}");
        }
    }

    #[test]
    fn screencopy_copy_is_one_shot_and_survives_manager_destruction() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let _output_id = insert_output(&mut client, &mut state);
        insert_buffer(&mut client, &mut state);
        client.insert_object(
            &mut state,
            ZwlrScreencopyManagerV1::new(ZwlrScreencopyManagerV1Id::from(8), 3),
        );
        let mut event = test_request(8, 1, 7);
        event.id(ZwlrScreencopyFrameV1Id::from(9));
        event.int(1);
        event.id(WlOutputId::from(OUTPUT_OBJECT));
        event.int(0);
        event.int(0);
        event.int(2);
        event.int(2);
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrScreencopyManagerV1Id::from(8),
            event,
        );
        let frame = client
            .resolve(ZwlrScreencopyFrameV1Id::from(9), &state)
            .unwrap()
            .rref(&state);
        assert!(frame.overlay_cursor());
        assert_eq!(frame.region(), Some((0, 0, 2, 2)));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrScreencopyManagerV1Id::from(8),
            test_request(8, 2, 0),
        );
        assert!(client
            .resolve(ZwlrScreencopyFrameV1Id::from(9), &state)
            .is_some());
        let copy = with_id(test_request(9, 0, 1), WlBufferId::from(BUFFER));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrScreencopyFrameV1Id::from(9),
            copy,
        );
        assert!(!test_closed(&dispatcher, &client));
        let copy_again = with_id(test_request(9, 0, 1), WlBufferId::from(BUFFER));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrScreencopyFrameV1Id::from(9),
            copy_again,
        );
        assert!(test_closed(&dispatcher, &client));
    }

    #[test]
    fn screencopy_region_is_kept_and_a_new_frame_can_replace_a_destroyed_one() {
        let (mut client, mut dispatcher, mut state) = client_state();
        insert_output(&mut client, &mut state);
        client.insert_object(
            &mut state,
            ZwlrScreencopyManagerV1::new(ZwlrScreencopyManagerV1Id::from(8), 3),
        );
        let mut event = test_request(8, 1, 7);
        event.id(ZwlrScreencopyFrameV1Id::from(9));
        event.int(0);
        event.id(WlOutputId::from(OUTPUT_OBJECT));
        event.int(4);
        event.int(6);
        event.int(20);
        event.int(10);
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrScreencopyManagerV1Id::from(8),
            event,
        );
        assert_eq!(
            client
                .resolve(ZwlrScreencopyFrameV1Id::from(9), &state)
                .unwrap()
                .rref(&state)
                .region(),
            Some((4, 6, 20, 10))
        );
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrScreencopyFrameV1Id::from(9),
            test_request(9, 1, 0),
        );
        assert!(state.capture.screencopy.is_empty());
        let mut event = test_request(8, 0, 3);
        event.id(ZwlrScreencopyFrameV1Id::from(10));
        event.int(0);
        event.id(WlOutputId::from(OUTPUT_OBJECT));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrScreencopyManagerV1Id::from(8),
            event,
        );
        assert!(client
            .resolve(ZwlrScreencopyFrameV1Id::from(10), &state)
            .is_some());
    }

    #[test]
    fn losing_the_output_fails_an_unfinished_screencopy_frame() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        client.insert_object(
            &mut state,
            ZwlrScreencopyManagerV1::new(ZwlrScreencopyManagerV1Id::from(8), 3),
        );
        let mut event = test_request(8, 0, 3);
        event.id(ZwlrScreencopyFrameV1Id::from(9));
        event.int(0);
        event.id(WlOutputId::from(OUTPUT_OBJECT));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrScreencopyManagerV1Id::from(8),
            event,
        );
        assert!(state.remove_output(output_id, &mut dispatcher).is_some());
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert!(test_sent(&dispatcher, 9, 3));
        assert!(state.capture.screencopy.is_empty());
    }

    #[test]
    fn copy_with_damage_on_version_one_is_rejected() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        insert_buffer(&mut client, &mut state);
        client.insert_object(
            &mut state,
            ZwlrScreencopyFrameV1::new(ZwlrScreencopyFrameV1Id::from(9), 1, output_id, false, None),
        );
        let copy = with_id(test_request(9, 2, 1), WlBufferId::from(BUFFER));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrScreencopyFrameV1Id::from(9),
            copy,
        );
        assert!(test_closed(&dispatcher, &client));
    }

    #[test]
    fn screencopy_v3_offers_one_linux_dmabuf_before_buffer_done() {
        let (mut client, mut dispatcher, mut state) = client_state();
        insert_output(&mut client, &mut state);
        screencopy_device(&mut state, xrgb_constraints(&[0]));
        client.insert_object(
            &mut state,
            ZwlrScreencopyManagerV1::new(ZwlrScreencopyManagerV1Id::from(8), 3),
        );
        let mut event = test_request(8, 1, 7);
        event.id(ZwlrScreencopyFrameV1Id::from(9));
        event.int(0);
        event.id(WlOutputId::from(OUTPUT_OBJECT));
        event.int(0);
        event.int(0);
        event.int(2);
        event.int(2);
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrScreencopyManagerV1Id::from(8),
            event,
        );
        assert_eq!(test_sent_opcodes(&dispatcher, 9), vec![0, 0, 5, 6]);
        assert!(test_sent_arg(&dispatcher, 9, 5, crate::kms::DrmFourcc::Xrgb8888 as u32));
    }

    #[test]
    fn screencopy_v2_never_offers_linux_dmabuf() {
        let (mut client, mut dispatcher, mut state) = client_state();
        insert_output(&mut client, &mut state);
        screencopy_device(&mut state, xrgb_constraints(&[0]));
        client.insert_object(
            &mut state,
            ZwlrScreencopyManagerV1::new(ZwlrScreencopyManagerV1Id::from(8), 2),
        );
        let mut event = test_request(8, 1, 7);
        event.id(ZwlrScreencopyFrameV1Id::from(9));
        event.int(0);
        event.id(WlOutputId::from(OUTPUT_OBJECT));
        event.int(0);
        event.int(0);
        event.int(2);
        event.int(2);
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrScreencopyManagerV1Id::from(8),
            event,
        );
        assert_eq!(test_sent_opcodes(&dispatcher, 9), vec![0, 0]);
    }

    #[test]
    fn screencopy_for_an_output_on_another_gpu_stays_shm() {
        let (mut client, mut dispatcher, mut state) = client_state();
        insert_output(&mut client, &mut state);
        state.capture_dmabuf_override = Some(xrgb_constraints(&[0]));
        state.dmabuf_main_device_override = Some(0x1234);
        client.insert_object(
            &mut state,
            ZwlrScreencopyManagerV1::new(ZwlrScreencopyManagerV1Id::from(8), 3),
        );
        let mut event = test_request(8, 1, 7);
        event.id(ZwlrScreencopyFrameV1Id::from(9));
        event.int(0);
        event.id(WlOutputId::from(OUTPUT_OBJECT));
        event.int(0);
        event.int(0);
        event.int(2);
        event.int(2);
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrScreencopyManagerV1Id::from(8),
            event,
        );
        assert_eq!(test_sent_opcodes(&dispatcher, 9), vec![0, 0, 6]);
    }

    fn sent_args(dispatcher: &Dispatcher, object: u32, opcode: u32) -> Vec<Vec<u32>> {
        let mut found = Vec::new();
        dispatcher.test_for_each_sent_event(|event| {
            let buffer = &event.buffer;
            if buffer.len() < 8 {
                return;
            }
            let header = u32::from_ne_bytes(buffer[4..8].try_into().unwrap());
            if u32::from_ne_bytes(buffer[0..4].try_into().unwrap()) != object
                || header & 0xffff != opcode
            {
                return;
            }
            let end = ((header >> 16) as usize).min(buffer.len());
            found.push(
                buffer[8..end]
                    .chunks_exact(4)
                    .map(|word| u32::from_ne_bytes(word.try_into().unwrap()))
                    .collect(),
            );
        });
        found
    }

    /// Manager 8 at version 3 and frame 9 over the whole 640x480 output (`capture_output`).
    fn screencopy_full_output_frame(
        client: &mut crate::clients::Client,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        overlay_cursor: i32,
    ) {
        client.insert_object(
            state,
            ZwlrScreencopyManagerV1::new(ZwlrScreencopyManagerV1Id::from(8), 3),
        );
        let mut event = test_request(8, 0, 3);
        event.id(ZwlrScreencopyFrameV1Id::from(9));
        event.int(overlay_cursor);
        event.id(WlOutputId::from(OUTPUT_OBJECT));
        test_dispatch(client, state, dispatcher, ZwlrScreencopyManagerV1Id::from(8), event);
    }

    /// Frame 9 `copy` (opcode 0) or `copy_with_damage` (opcode 2) of wl_buffer `buffer`.
    fn screencopy_copy_request(
        client: &mut crate::clients::Client,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        opcode: u16,
        buffer: u32,
    ) {
        test_dispatch(
            client,
            state,
            dispatcher,
            ZwlrScreencopyFrameV1Id::from(9),
            with_id(test_request(9, opcode, 1), WlBufferId::from(buffer)),
        );
    }

    /// Whether a dma-buf copy of the given size and format closes the client.
    fn screencopy_dmabuf_copy_closes(
        device: bool,
        width: i32,
        height: i32,
        format: &'static crate::drm::Format,
    ) -> bool {
        let (mut client, mut dispatcher, mut state) = client_state();
        insert_output(&mut client, &mut state);
        if device {
            screencopy_device(&mut state, xrgb_constraints(&[0]));
        }
        screencopy_full_output_frame(&mut client, &mut state, &mut dispatcher, 0);
        insert_dmabuf_buffer(
            &mut client,
            &mut state,
            40,
            width,
            height,
            format,
            crate::drm::Modifier::LINEAR,
        );
        screencopy_copy_request(&mut client, &mut state, &mut dispatcher, 0, 40);
        test_closed(&dispatcher, &client)
    }

    #[test]
    fn screencopy_copies_into_a_dmabuf_with_the_cursor_overlay() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        screencopy_device(&mut state, xrgb_constraints(&[0]));
        screencopy_full_output_frame(&mut client, &mut state, &mut dispatcher, 1);
        insert_dmabuf_buffer(
            &mut client,
            &mut state,
            40,
            640,
            480,
            crate::drm::XRGB8888,
            crate::drm::Modifier::LINEAR,
        );
        screencopy_copy_request(&mut client, &mut state, &mut dispatcher, 0, 40);
        assert!(!test_closed(&dispatcher, &client));
        assert!(output_copy_specs(&state.capture, &state.objects, output_id).is_empty());
        let jobs = output_dmabuf_jobs(&state.capture, &state.objects, output_id);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].cursor, CaptureCursor::Painted);
        assert_eq!(jobs[0].rect, CapturePixelRect { x: 0, y: 0, width: 640, height: 480 });
        apply_dmabuf_output_copies(
            &mut state.capture,
            output_id,
            640,
            480,
            crate::state::FractionalScale::ONE,
            0,
            &[],
            vec![DmabufCopyResult { job_id: jobs[0].job_id, result: Ok(None) }],
            CaptureTimestamp { sec: 5, nsec: 7 },
        );
        publish_screencopy(&mut state, &mut dispatcher);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert!(test_sent_arg(&dispatcher, 9, 1, 0));
        assert!(test_sent(&dispatcher, 9, 2));
        assert!(!test_sent(&dispatcher, 9, 4));
    }

    #[test]
    fn screencopy_dmabuf_ready_waits_for_the_copy_fence() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        screencopy_device(&mut state, xrgb_constraints(&[0]));
        screencopy_full_output_frame(&mut client, &mut state, &mut dispatcher, 0);
        insert_dmabuf_buffer(
            &mut client,
            &mut state,
            40,
            640,
            480,
            crate::drm::XRGB8888,
            crate::drm::Modifier::LINEAR,
        );
        screencopy_copy_request(&mut client, &mut state, &mut dispatcher, 0, 40);
        let jobs = output_dmabuf_jobs(&state.capture, &state.objects, output_id);
        let (read, _write) = pipe_pair();
        apply_dmabuf_output_copies(
            &mut state.capture,
            output_id,
            640,
            480,
            crate::state::FractionalScale::ONE,
            0,
            &[],
            vec![DmabufCopyResult { job_id: jobs[0].job_id, result: Ok(Some(read)) }],
            CaptureTimestamp { sec: 5, nsec: 7 },
        );
        publish_screencopy(&mut state, &mut dispatcher);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert!(!test_sent(&dispatcher, 9, 2));
        finish_dmabuf_capture(&mut state, &mut dispatcher, jobs[0].job_id, true);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert!(test_sent(&dispatcher, 9, 2));
    }

    #[test]
    fn screencopy_copy_with_damage_on_a_dmabuf_reports_full_damage_first() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        screencopy_device(&mut state, xrgb_constraints(&[0]));
        screencopy_full_output_frame(&mut client, &mut state, &mut dispatcher, 0);
        insert_dmabuf_buffer(
            &mut client,
            &mut state,
            40,
            640,
            480,
            crate::drm::XRGB8888,
            crate::drm::Modifier::LINEAR,
        );
        screencopy_copy_request(&mut client, &mut state, &mut dispatcher, 2, 40);
        let jobs = output_dmabuf_jobs(&state.capture, &state.objects, output_id);
        apply_dmabuf_output_copies(
            &mut state.capture,
            output_id,
            640,
            480,
            crate::state::FractionalScale::ONE,
            0,
            &[CapturePixelRect { x: 0, y: 0, width: 640, height: 480 }],
            vec![DmabufCopyResult { job_id: jobs[0].job_id, result: Ok(None) }],
            CaptureTimestamp { sec: 5, nsec: 7 },
        );
        publish_screencopy(&mut state, &mut dispatcher);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert_eq!(sent_args(&dispatcher, 9, 4), vec![vec![0, 0, 640, 480]]);
        assert!(test_sent(&dispatcher, 9, 2));
    }

    #[test]
    fn screencopy_accepts_any_capture_format_and_modifier() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        screencopy_device(
            &mut state,
            crate::capture_dmabuf::test_constraints(&[
                (crate::kms::DrmFourcc::Argb8888, &[0]),
                (crate::kms::DrmFourcc::Xrgb8888, &[0]),
            ]),
        );
        screencopy_full_output_frame(&mut client, &mut state, &mut dispatcher, 0);
        insert_dmabuf_buffer(
            &mut client,
            &mut state,
            40,
            640,
            480,
            crate::drm::ARGB8888,
            crate::drm::Modifier(0x0100_0000_0000_0001),
        );
        screencopy_copy_request(&mut client, &mut state, &mut dispatcher, 0, 40);
        assert!(!test_closed(&dispatcher, &client));
        let jobs = output_dmabuf_jobs(&state.capture, &state.objects, output_id);
        assert_eq!(jobs.len(), 1);
        apply_dmabuf_output_copies(
            &mut state.capture,
            output_id,
            640,
            480,
            crate::state::FractionalScale::ONE,
            0,
            &[],
            vec![DmabufCopyResult {
                job_id: jobs[0].job_id,
                result: Err(crate::render::RendererError::ImportFailed),
            }],
            CaptureTimestamp { sec: 5, nsec: 7 },
        );
        publish_screencopy(&mut state, &mut dispatcher);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert!(test_sent(&dispatcher, 9, 3));
        assert!(!test_closed(&dispatcher, &client));
    }

    #[test]
    fn screencopy_accepts_a_dmabuf_without_a_modifier() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        screencopy_device(&mut state, xrgb_constraints(&[0]));
        screencopy_full_output_frame(&mut client, &mut state, &mut dispatcher, 0);
        insert_dmabuf_buffer(
            &mut client,
            &mut state,
            40,
            640,
            480,
            crate::drm::XRGB8888,
            crate::drm::Modifier::INVALID,
        );
        screencopy_copy_request(&mut client, &mut state, &mut dispatcher, 0, 40);
        assert!(!test_closed(&dispatcher, &client));
        assert_eq!(output_dmabuf_jobs(&state.capture, &state.objects, output_id).len(), 1);
    }

    #[test]
    fn screencopy_fails_a_rejected_dmabuf_without_disconnecting() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        screencopy_device(&mut state, xrgb_constraints(&[0]));
        screencopy_full_output_frame(&mut client, &mut state, &mut dispatcher, 0);
        let fd = std::os::fd::OwnedFd::from(std::fs::File::open("/dev/null").unwrap());
        let dmabuf = crate::dmabuf::DmaBuf {
            id: crate::dmabuf::DmaBufId::next(),
            width: 640,
            height: 480,
            format: crate::drm::XRGB8888,
            modifier: crate::drm::Modifier::LINEAR,
            planes: Box::new([crate::dmabuf::DmaBufPlane { offset: 0, stride: 640 * 4, fd }]),
            sampling_device: None,
        };
        client.insert_object(
            &mut state,
            WlBuffer::new_dmabuf(crate::wayland_objects::wl_buffer::NewDmabufWlBufferParams {
                id: WlBufferId::from(40),
                dmabuf,
                y_inverted: false,
                import_rejected: true,
            })
            .unwrap(),
        );
        screencopy_copy_request(&mut client, &mut state, &mut dispatcher, 0, 40);
        assert!(test_sent(&dispatcher, 9, 3));
        assert!(!test_closed(&dispatcher, &client));
        assert!(output_dmabuf_jobs(&state.capture, &state.objects, output_id).is_empty());
    }

    #[test]
    fn screencopy_fails_a_correctly_sized_dmabuf_once_dmabuf_is_withdrawn() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        screencopy_device(&mut state, xrgb_constraints(&[0]));
        screencopy_full_output_frame(&mut client, &mut state, &mut dispatcher, 0);
        // The output stops offering dma-buf between `linux_dmabuf` and `copy`.
        state.capture_dmabuf_override = None;
        insert_dmabuf_buffer(
            &mut client,
            &mut state,
            40,
            640,
            480,
            crate::drm::XRGB8888,
            crate::drm::Modifier::LINEAR,
        );
        screencopy_copy_request(&mut client, &mut state, &mut dispatcher, 0, 40);
        assert!(test_sent(&dispatcher, 9, 3));
        assert!(!test_closed(&dispatcher, &client));
        assert!(output_dmabuf_jobs(&state.capture, &state.objects, output_id).is_empty());
    }

    #[test]
    fn screencopy_rejects_a_dmabuf_of_the_wrong_size_or_format() {
        // Wrong size, format outside the constraints, and no linux-dmabuf at all.
        assert!(screencopy_dmabuf_copy_closes(true, 320, 240, crate::drm::XRGB8888));
        assert!(screencopy_dmabuf_copy_closes(true, 640, 480, crate::drm::ARGB2101010));
        assert!(screencopy_dmabuf_copy_closes(false, 640, 480, crate::drm::XRGB8888));
    }

    #[test]
    fn screencopy_rejects_a_dmabuf_for_an_output_on_another_gpu() {
        let (mut client, mut dispatcher, mut state) = client_state();
        insert_output(&mut client, &mut state);
        state.capture_dmabuf_override = Some(xrgb_constraints(&[0]));
        state.dmabuf_main_device_override = Some(0x1234);
        screencopy_full_output_frame(&mut client, &mut state, &mut dispatcher, 0);
        insert_dmabuf_buffer(
            &mut client,
            &mut state,
            40,
            640,
            480,
            crate::drm::XRGB8888,
            crate::drm::Modifier::LINEAR,
        );
        screencopy_copy_request(&mut client, &mut state, &mut dispatcher, 0, 40);
        assert!(test_closed(&dispatcher, &client));
    }

    #[test]
    fn a_region_screencopy_into_a_dmabuf_uses_the_region_size() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        screencopy_device(&mut state, xrgb_constraints(&[0]));
        client.insert_object(
            &mut state,
            ZwlrScreencopyManagerV1::new(ZwlrScreencopyManagerV1Id::from(8), 3),
        );
        let mut event = test_request(8, 1, 7);
        event.id(ZwlrScreencopyFrameV1Id::from(9));
        event.int(0);
        event.id(WlOutputId::from(OUTPUT_OBJECT));
        event.int(0);
        event.int(0);
        event.int(2);
        event.int(2);
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrScreencopyManagerV1Id::from(8),
            event,
        );
        insert_dmabuf_buffer(
            &mut client,
            &mut state,
            40,
            2,
            2,
            crate::drm::XRGB8888,
            crate::drm::Modifier::LINEAR,
        );
        screencopy_copy_request(&mut client, &mut state, &mut dispatcher, 0, 40);
        assert!(!test_closed(&dispatcher, &client));
        let jobs = output_dmabuf_jobs(&state.capture, &state.objects, output_id);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].rect, CapturePixelRect { x: 0, y: 0, width: 2, height: 2 });
    }

    #[test]
    fn screencopy_advertises_shm_and_completes_in_protocol_order() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        insert_buffer(&mut client, &mut state);
        client.insert_object(
            &mut state,
            ZwlrScreencopyManagerV1::new(ZwlrScreencopyManagerV1Id::from(8), 3),
        );
        let mut event = test_request(8, 1, 7);
        event.id(ZwlrScreencopyFrameV1Id::from(9));
        event.int(0);
        event.id(WlOutputId::from(OUTPUT_OBJECT));
        event.int(0);
        event.int(0);
        event.int(2);
        event.int(2);
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrScreencopyManagerV1Id::from(8),
            event,
        );
        assert!(test_sent_arg(&dispatcher, 9, 0, 0));
        assert!(test_sent_arg(&dispatcher, 9, 0, 1));
        assert!(test_sent(&dispatcher, 9, 6));
        assert!(!test_sent(&dispatcher, 9, 5));
        let copy = with_id(test_request(9, 2, 1), WlBufferId::from(BUFFER));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrScreencopyFrameV1Id::from(9),
            copy,
        );
        assert!(!test_closed(&dispatcher, &client));
        let specs = output_copy_specs(&state.capture, &state.objects, output_id);
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].rect, CapturePixelRect { x: 0, y: 0, width: 2, height: 2 });
        let pixels = vec![9u8; specs[0].stride * 2];
        apply_rendered_output(
            &mut state.capture,
            &state.objects,
            output_id,
            640,
            480,
            crate::state::FractionalScale::ONE,
            0,
            &[CapturePixelRect { x: 0, y: 0, width: 2, height: 2 }],
            vec![RenderedOutputCopy {
                job_id: specs[0].job_id,
                bytes: pixels,
                stride: specs[0].stride,
                read_ok: true,
            }],
            CaptureTimestamp { sec: 5, nsec: 7 },
        );
        publish_screencopy(&mut state, &mut dispatcher);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert!(state.capture.jobs.is_empty());
        assert!(state.capture.samples.is_empty());
        assert!(test_sent_arg(&dispatcher, 9, 1, 0));
        assert!(test_sent_arg(&dispatcher, 9, 4, 0));
        assert!(test_sent(&dispatcher, 9, 2));
        let stored = client
            .resolve(WlBufferId::from(BUFFER), &state)
            .unwrap()
            .rref(&state)
            .content()
            .begin_capture_write(2, 2)
            .unwrap();
        assert_eq!(stored.as_slice()[..8], [9, 9, 9, 9, 9, 9, 9, 9]);

        let mut again = test_request(8, 1, 7);
        again.id(ZwlrScreencopyFrameV1Id::from(11));
        again.int(0);
        again.id(WlOutputId::from(OUTPUT_OBJECT));
        again.int(0);
        again.int(0);
        again.int(2);
        again.int(2);
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrScreencopyManagerV1Id::from(8),
            again,
        );
        let copy = with_id(test_request(11, 2, 1), WlBufferId::from(BUFFER));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrScreencopyFrameV1Id::from(11),
            copy,
        );
        let specs = output_copy_specs(&state.capture, &state.objects, output_id);
        assert_eq!(specs.len(), 1);
        apply_rendered_output(
            &mut state.capture,
            &state.objects,
            output_id,
            640,
            480,
            crate::state::FractionalScale::ONE,
            0,
            &[CapturePixelRect { x: 1, y: 0, width: 1, height: 1 }],
            vec![RenderedOutputCopy {
                job_id: specs[0].job_id,
                bytes: vec![0; specs[0].stride * 2],
                stride: specs[0].stride,
                read_ok: true,
            }],
            CaptureTimestamp { sec: 6, nsec: 1 },
        );
        publish_screencopy(&mut state, &mut dispatcher);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert!(test_sent_arg(&dispatcher, 11, 4, 1));
        assert!(!test_sent_arg(&dispatcher, 11, 4, 0));
    }

    #[test]
    fn screencopy_rejects_a_mismatched_buffer_and_fails_an_empty_region() {
        let (mut client, mut dispatcher, mut state) = client_state();
        insert_output(&mut client, &mut state);
        insert_buffer(&mut client, &mut state);
        client.insert_object(
            &mut state,
            ZwlrScreencopyManagerV1::new(ZwlrScreencopyManagerV1Id::from(8), 3),
        );
        let mut event = test_request(8, 0, 3);
        event.id(ZwlrScreencopyFrameV1Id::from(9));
        event.int(0);
        event.id(WlOutputId::from(OUTPUT_OBJECT));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrScreencopyManagerV1Id::from(8),
            event,
        );
        let copy = with_id(test_request(9, 0, 1), WlBufferId::from(BUFFER));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrScreencopyFrameV1Id::from(9),
            copy,
        );
        assert!(test_closed(&dispatcher, &client));

        let (mut client, mut dispatcher, mut state) = client_state();
        insert_output(&mut client, &mut state);
        client.insert_object(
            &mut state,
            ZwlrScreencopyManagerV1::new(ZwlrScreencopyManagerV1Id::from(8), 3),
        );
        let mut event = test_request(8, 1, 7);
        event.id(ZwlrScreencopyFrameV1Id::from(9));
        event.int(0);
        event.id(WlOutputId::from(OUTPUT_OBJECT));
        event.int(0);
        event.int(0);
        event.int(0);
        event.int(2);
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrScreencopyManagerV1Id::from(8),
            event,
        );
        assert!(test_sent(&dispatcher, 9, 3));
        assert!(!test_sent(&dispatcher, 9, 0));
    }

    #[test]
    fn a_painted_capture_blends_the_cursor_without_changing_a_hidden_copy() {
        let cursor = CaptureCursorImage {
            local_x: 1,
            local_y: 0,
            width: 1,
            height: 1,
            pixel_width: 1,
            pixel_height: 1,
            stride: 4,
            argb: vec![10, 20, 30, 255],
            mode_width: 4,
            mode_height: 2,
            scale: crate::state::FractionalScale::ONE,
            transform: 0,
        };
        let rect = CapturePixelRect { x: 0, y: 0, width: 2, height: 1 };
        let hidden = vec![1, 1, 1, 255, 2, 2, 2, 255];
        let mut painted = hidden.clone();
        blend_cursor_into_copy(&mut painted, 8, rect, &cursor);
        assert_eq!(hidden, [1, 1, 1, 255, 2, 2, 2, 255]);
        assert_eq!(painted, [1, 1, 1, 255, 10, 20, 30, 255]);
    }

    #[test]
    fn client_disconnect_drops_screencopy_tracking() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        client.insert_object(
            &mut state,
            ZwlrScreencopyFrameV1::new(ZwlrScreencopyFrameV1Id::from(9), 3, output_id, false, None),
        );
        state.capture.track_screencopy(
            client
                .resolve(ZwlrScreencopyFrameV1Id::from(9), &state)
                .unwrap(),
            output_id,
        );
        client
            .process(&mut state, ClientAction::Close, &mut dispatcher)
            .unwrap();
        assert!(state.capture.screencopy.is_empty());
        assert!(state.capture.pending.is_empty());
    }

    fn output_source(
        client: &mut crate::clients::Client,
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) {
        insert_output(client, state);
        client.insert_object(
            state,
            ExtOutputImageCaptureSourceManagerV1::new(
                ExtOutputImageCaptureSourceManagerV1Id::from(30),
            ),
        );
        let mut event = test_request(30, 0, 2);
        event.id(ExtImageCaptureSourceV1Id::from(31));
        event.id(WlOutputId::from(OUTPUT_OBJECT));
        test_dispatch(
            client,
            state,
            dispatcher,
            ExtOutputImageCaptureSourceManagerV1Id::from(30),
            event,
        );
    }

    #[test]
    fn invalid_capture_option_disconnects() {
        let (mut client, mut dispatcher, mut state) = client_state();
        output_source(&mut client, &mut state, &mut dispatcher);
        client.insert_object(
            &mut state,
            ExtImageCopyCaptureManagerV1::new(ExtImageCopyCaptureManagerV1Id::from(32)),
        );
        let mut event = test_request(32, 0, 3);
        event.id(ExtImageCopyCaptureSessionV1Id::from(33));
        event.id(ExtImageCaptureSourceV1Id::from(31));
        event.uint(2);
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureManagerV1Id::from(32),
            event,
        );
        assert!(test_closed(&dispatcher, &client));
        assert!(client
            .resolve(ExtImageCopyCaptureSessionV1Id::from(33), &state)
            .is_none());
    }

    #[test]
    fn a_second_frame_on_the_same_session_disconnects() {
        let (mut client, mut dispatcher, mut state) = client_state();
        output_source(&mut client, &mut state, &mut dispatcher);
        insert_buffer(&mut client, &mut state);
        client.insert_object(
            &mut state,
            ExtImageCopyCaptureManagerV1::new(ExtImageCopyCaptureManagerV1Id::from(32)),
        );
        let mut event = test_request(32, 0, 3);
        event.id(ExtImageCopyCaptureSessionV1Id::from(33));
        event.id(ExtImageCaptureSourceV1Id::from(31));
        event.uint(1);
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureManagerV1Id::from(32),
            event,
        );
        assert!(client
            .resolve(ExtImageCopyCaptureSessionV1Id::from(33), &state)
            .unwrap()
            .rref(&state)
            .paint_cursors());
        let mut event = test_request(33, 0, 1);
        event.id(ExtImageCopyCaptureFrameV1Id::from(34));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureSessionV1Id::from(33),
            event,
        );
        let mut again = test_request(33, 0, 1);
        again.id(ExtImageCopyCaptureFrameV1Id::from(35));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureSessionV1Id::from(33),
            again,
        );
        assert!(test_closed(&dispatcher, &client));
    }

    #[test]
    fn capture_without_a_buffer_disconnects() {
        let (mut client, mut dispatcher, mut state) = client_state();
        output_source(&mut client, &mut state, &mut dispatcher);
        insert_buffer(&mut client, &mut state);
        let output_id = state.outputs.iter().next().unwrap().0;
        client.insert_object(
            &mut state,
            ExtImageCopyCaptureSessionV1::new(
                ExtImageCopyCaptureSessionV1Id::from(33),
                CaptureTarget::Output(output_id),
                false,
                None,
            ),
        );
        let session = client
            .resolve(ExtImageCopyCaptureSessionV1Id::from(33), &state)
            .unwrap();
        state
            .capture
            .track_session(session, session.rref(&state).target(), None);
        let mut event = test_request(33, 0, 1);
        event.id(ExtImageCopyCaptureFrameV1Id::from(34));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureSessionV1Id::from(33),
            event,
        );
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureFrameV1Id::from(34),
            test_request(34, 3, 0),
        );
        assert!(test_closed(&dispatcher, &client));
    }

    #[test]
    fn invalid_buffer_damage_disconnects() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        insert_buffer(&mut client, &mut state);
        let session_id = ExtImageCopyCaptureSessionV1Id::from(33);
        client.insert_object(
            &mut state,
            ExtImageCopyCaptureSessionV1::new(
                session_id,
                CaptureTarget::Output(output_id),
                false,
                None,
            ),
        );
        let session = client.resolve(session_id, &state).unwrap();
        client.insert_object(
            &mut state,
            ExtImageCopyCaptureFrameV1::new(ExtImageCopyCaptureFrameV1Id::from(34), session),
        );
        let mut damage = test_request(34, 2, 4);
        damage.int(-1);
        damage.int(0);
        damage.int(1);
        damage.int(1);
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureFrameV1Id::from(34),
            damage,
        );
        assert!(test_closed(&dispatcher, &client));
    }

    #[test]
    fn output_loss_stops_the_session_and_fails_a_capturing_frame() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = state.insert_output(test_output_drm1(0, 0, 2, 2));
        insert_buffer(&mut client, &mut state);
        let session_id = ExtImageCopyCaptureSessionV1Id::from(33);
        client.insert_object(
            &mut state,
            ExtImageCopyCaptureSessionV1::new(
                session_id,
                CaptureTarget::Output(output_id),
                false,
                None,
            ),
        );
        let session = client.resolve(session_id, &state).unwrap();
        state
            .capture
            .track_session(session, CaptureTarget::Output(output_id), None);
        client.insert_object(
            &mut state,
            ExtImageCopyCaptureFrameV1::new(ExtImageCopyCaptureFrameV1Id::from(34), session),
        );
        let frame = client
            .resolve(ExtImageCopyCaptureFrameV1Id::from(34), &state)
            .unwrap();
        state
            .capture
            .track_ext_frame(frame, CaptureTarget::Output(output_id), None);
        let attach = with_id(test_request(34, 1, 1), WlBufferId::from(BUFFER));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureFrameV1Id::from(34),
            attach,
        );
        let mut damage = test_request(34, 2, 4);
        damage.int(0);
        damage.int(0);
        damage.int(2);
        damage.int(2);
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureFrameV1Id::from(34),
            damage,
        );
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureFrameV1Id::from(34),
            test_request(34, 3, 0),
        );
        assert!(!test_closed(&dispatcher, &client));
        assert!(state.remove_output(output_id, &mut dispatcher).is_some());
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert!(test_sent(&dispatcher, 33, 5));
        assert!(test_sent_arg(&dispatcher, 34, 4, 2));
    }

    #[test]
    fn destroying_a_source_leaves_the_session_usable_until_the_output_is_gone() {
        let (mut client, mut dispatcher, mut state) = client_state();
        output_source(&mut client, &mut state, &mut dispatcher);
        client.insert_object(
            &mut state,
            ExtImageCopyCaptureManagerV1::new(ExtImageCopyCaptureManagerV1Id::from(32)),
        );
        let mut event = test_request(32, 0, 3);
        event.id(ExtImageCopyCaptureSessionV1Id::from(33));
        event.id(ExtImageCaptureSourceV1Id::from(31));
        event.uint(0);
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureManagerV1Id::from(32),
            event,
        );
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCaptureSourceV1Id::from(31),
            test_request(31, 0, 0),
        );
        assert!(client
            .resolve(ExtImageCopyCaptureSessionV1Id::from(33), &state)
            .is_some());
        assert_eq!(state.capture.sessions.len(), 1);
    }

    #[test]
    fn cursor_capture_sessions_cannot_be_requested_twice() {
        let (mut client, mut dispatcher, mut state) = client_state();
        output_source(&mut client, &mut state, &mut dispatcher);
        client.insert_object(&mut state, WlPointer::new(WlPointerId::from(40), 3));
        client.insert_object(
            &mut state,
            ExtImageCopyCaptureManagerV1::new(ExtImageCopyCaptureManagerV1Id::from(32)),
        );
        let mut event = test_request(32, 1, 3);
        event.id(ExtImageCopyCaptureCursorSessionV1Id::from(41));
        event.id(ExtImageCaptureSourceV1Id::from(31));
        event.id(WlPointerId::from(40));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureManagerV1Id::from(32),
            event,
        );
        let mut event = test_request(41, 1, 1);
        event.id(ExtImageCopyCaptureSessionV1Id::from(33));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureCursorSessionV1Id::from(41),
            event,
        );
        let mut again = test_request(41, 1, 1);
        again.id(ExtImageCopyCaptureSessionV1Id::from(42));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureCursorSessionV1Id::from(41),
            again,
        );
        assert!(test_closed(&dispatcher, &client));
    }

    #[test]
    fn destroying_an_ext_frame_allows_another_and_a_second_capture_is_rejected() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        insert_buffer(&mut client, &mut state);
        client.insert_object(
            &mut state,
            ExtImageCopyCaptureSessionV1::new(
                ExtImageCopyCaptureSessionV1Id::from(33),
                CaptureTarget::Output(output_id),
                false,
                None,
            ),
        );
        let mut event = test_request(33, 0, 1);
        event.id(ExtImageCopyCaptureFrameV1Id::from(34));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureSessionV1Id::from(33),
            event,
        );
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureFrameV1Id::from(34),
            test_request(34, 0, 0),
        );
        let mut event = test_request(33, 0, 1);
        event.id(ExtImageCopyCaptureFrameV1Id::from(35));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureSessionV1Id::from(33),
            event,
        );
        assert!(client
            .resolve(ExtImageCopyCaptureFrameV1Id::from(35), &state)
            .is_some());
        let attach = with_id(test_request(35, 1, 1), WlBufferId::from(BUFFER));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureFrameV1Id::from(35),
            attach,
        );
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureFrameV1Id::from(35),
            test_request(35, 3, 0),
        );
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureFrameV1Id::from(35),
            test_request(35, 3, 0),
        );
        assert!(test_closed(&dispatcher, &client));
    }

    #[test]
    fn pointer_release_stops_a_cursor_capture_session() {
        let (mut client, mut dispatcher, mut state) = client_state();
        output_source(&mut client, &mut state, &mut dispatcher);
        client.insert_object(&mut state, WlPointer::new(WlPointerId::from(40), 3));
        let pointer = client.resolve(WlPointerId::from(40), &state).unwrap();
        let output_id = state.outputs.iter().next().unwrap().0;
        client.insert_object(
            &mut state,
            ExtImageCopyCaptureCursorSessionV1::new(
                ExtImageCopyCaptureCursorSessionV1Id::from(41),
                CaptureTarget::Output(output_id),
                pointer,
            ),
        );
        let mut event = test_request(41, 1, 1);
        event.id(ExtImageCopyCaptureSessionV1Id::from(33));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureCursorSessionV1Id::from(41),
            event,
        );
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            WlPointerId::from(40),
            test_request(40, 1, 0),
        );
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert!(test_sent(&dispatcher, 33, 5));
    }

    #[test]
    fn an_ext_session_advertises_shm_constraints_and_completes_a_frame() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = state.insert_output(test_output_drm1(0, 0, 2, 2));
        client.insert_object(
            &mut state,
            WlOutput::new(WlOutputId::from(OUTPUT_OBJECT), output_id, 4),
        );
        client.insert_object(
            &mut state,
            ExtOutputImageCaptureSourceManagerV1::new(
                ExtOutputImageCaptureSourceManagerV1Id::from(30),
            ),
        );
        let mut event = test_request(30, 0, 2);
        event.id(ExtImageCaptureSourceV1Id::from(31));
        event.id(WlOutputId::from(OUTPUT_OBJECT));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtOutputImageCaptureSourceManagerV1Id::from(30),
            event,
        );
        insert_buffer(&mut client, &mut state);
        client.insert_object(
            &mut state,
            ExtImageCopyCaptureManagerV1::new(ExtImageCopyCaptureManagerV1Id::from(32)),
        );
        let mut event = test_request(32, 0, 3);
        event.id(ExtImageCopyCaptureSessionV1Id::from(33));
        event.id(ExtImageCaptureSourceV1Id::from(31));
        event.uint(1);
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureManagerV1Id::from(32),
            event,
        );
        assert!(test_sent_arg(&dispatcher, 33, 1, 0));
        assert!(test_sent_arg(&dispatcher, 33, 1, 1));
        assert!(test_sent_arg(&dispatcher, 33, 0, 2));
        assert!(test_sent(&dispatcher, 33, 4));
        assert!(!test_sent(&dispatcher, 33, 2));
        let mut frame = test_request(33, 0, 1);
        frame.id(ExtImageCopyCaptureFrameV1Id::from(34));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureSessionV1Id::from(33),
            frame,
        );
        let attach = with_id(test_request(34, 1, 1), WlBufferId::from(BUFFER));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureFrameV1Id::from(34),
            attach,
        );
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureFrameV1Id::from(34),
            test_request(34, 3, 0),
        );
        assert!(!test_closed(&dispatcher, &client));
        let specs = output_copy_specs(&state.capture, &state.objects, output_id);
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].cursor, CaptureCursor::Painted);
        apply_rendered_output(
            &mut state.capture,
            &state.objects,
            output_id,
            2,
            2,
            crate::state::FractionalScale::ONE,
            0,
            &[CapturePixelRect { x: 0, y: 0, width: 2, height: 2 }],
            vec![RenderedOutputCopy {
                job_id: specs[0].job_id,
                bytes: vec![4, 5, 6, 7, 4, 5, 6, 7, 4, 5, 6, 7, 4, 5, 6, 7],
                stride: specs[0].stride,
                read_ok: true,
            }],
            CaptureTimestamp { sec: 9, nsec: 8 },
        );
        publish_ext_frames(&mut state, &mut dispatcher);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert!(test_sent_arg(&dispatcher, 34, 1, 0));
        assert!(test_sent_arg(&dispatcher, 34, 0, 0));
        assert!(test_sent(&dispatcher, 34, 2));
        assert!(test_sent(&dispatcher, 34, 3));
        let stored = client
            .resolve(WlBufferId::from(BUFFER), &state)
            .unwrap()
            .rref(&state)
            .content()
            .begin_capture_write(2, 2)
            .unwrap();
        assert_eq!(stored.as_slice()[..4], [4, 5, 6, 7]);
        assert!(state.capture.jobs.is_empty());
        assert!(state.capture.samples.is_empty());
    }

    #[test]
    fn an_ext_frame_fails_a_buffer_that_misses_the_constraints() {
        let (mut client, mut dispatcher, mut state) = client_state();
        output_source(&mut client, &mut state, &mut dispatcher);
        insert_buffer(&mut client, &mut state);
        client.insert_object(
            &mut state,
            ExtImageCopyCaptureManagerV1::new(ExtImageCopyCaptureManagerV1Id::from(32)),
        );
        let mut event = test_request(32, 0, 3);
        event.id(ExtImageCopyCaptureSessionV1Id::from(33));
        event.id(ExtImageCaptureSourceV1Id::from(31));
        event.uint(0);
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureManagerV1Id::from(32),
            event,
        );
        let mut frame = test_request(33, 0, 1);
        frame.id(ExtImageCopyCaptureFrameV1Id::from(34));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureSessionV1Id::from(33),
            frame,
        );
        let attach = with_id(test_request(34, 1, 1), WlBufferId::from(BUFFER));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureFrameV1Id::from(34),
            attach,
        );
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureFrameV1Id::from(34),
            test_request(34, 3, 0),
        );
        assert!(!test_closed(&dispatcher, &client));
        assert!(test_sent_arg(&dispatcher, 34, 4, 1));
    }

    /// The 2x2 output, its source, the copy manager and a session that paints cursors (object 33),
    /// set up as in `an_ext_session_advertises_shm_constraints_and_completes_a_frame`.
    fn ext_session_2x2(
        client: &mut crate::clients::Client,
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) -> OutputId {
        let output_id = state.insert_output(test_output_drm1(0, 0, 2, 2));
        client.insert_object(state, WlOutput::new(WlOutputId::from(OUTPUT_OBJECT), output_id, 4));
        client.insert_object(
            state,
            ExtOutputImageCaptureSourceManagerV1::new(
                ExtOutputImageCaptureSourceManagerV1Id::from(30),
            ),
        );
        let mut event = test_request(30, 0, 2);
        event.id(ExtImageCaptureSourceV1Id::from(31));
        event.id(WlOutputId::from(OUTPUT_OBJECT));
        test_dispatch(
            client,
            state,
            dispatcher,
            ExtOutputImageCaptureSourceManagerV1Id::from(30),
            event,
        );
        client.insert_object(
            state,
            ExtImageCopyCaptureManagerV1::new(ExtImageCopyCaptureManagerV1Id::from(32)),
        );
        let mut event = test_request(32, 0, 3);
        event.id(ExtImageCopyCaptureSessionV1Id::from(33));
        event.id(ExtImageCaptureSourceV1Id::from(31));
        event.uint(1);
        test_dispatch(client, state, dispatcher, ExtImageCopyCaptureManagerV1Id::from(32), event);
        output_id
    }

    /// Frame 34 on session 33 with the `wl_buffer` BUFFER attached, then a capture request.
    fn ext_capture_frame(
        client: &mut crate::clients::Client,
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) {
        let mut frame = test_request(33, 0, 1);
        frame.id(ExtImageCopyCaptureFrameV1Id::from(34));
        test_dispatch(client, state, dispatcher, ExtImageCopyCaptureSessionV1Id::from(33), frame);
        let attach = with_id(test_request(34, 1, 1), WlBufferId::from(BUFFER));
        test_dispatch(client, state, dispatcher, ExtImageCopyCaptureFrameV1Id::from(34), attach);
        test_dispatch(
            client,
            state,
            dispatcher,
            ExtImageCopyCaptureFrameV1Id::from(34),
            test_request(34, 3, 0),
        );
    }

    /// A 2x2 XRGB8888 LINEAR dma-buf captured into frame 34 on a session whose dma-buf
    /// constraints are `xrgb_constraints(&[0])`.
    fn matching_dmabuf_capture() -> (crate::clients::Client, Dispatcher, State, OutputId) {
        let (mut client, mut dispatcher, mut state) = client_state();
        state.capture_dmabuf_override = Some(xrgb_constraints(&[0]));
        let output_id = ext_session_2x2(&mut client, &mut state, &mut dispatcher);
        insert_dmabuf_buffer(
            &mut client,
            &mut state,
            BUFFER,
            2,
            2,
            crate::drm::XRGB8888,
            crate::drm::Modifier::LINEAR,
        );
        ext_capture_frame(&mut client, &mut state, &mut dispatcher);
        (client, dispatcher, state, output_id)
    }

    /// Like `matching_dmabuf_capture`, but with the given constraints and dma-buf.
    fn ext_dmabuf_frame_attempt(
        constraints: Option<crate::capture_dmabuf::CaptureDmabufConstraints>,
        width: i32,
        height: i32,
        format: &'static crate::drm::Format,
        modifier: crate::drm::Modifier,
    ) -> (crate::clients::Client, Dispatcher, State) {
        let (mut client, mut dispatcher, mut state) = client_state();
        state.capture_dmabuf_override = constraints;
        ext_session_2x2(&mut client, &mut state, &mut dispatcher);
        insert_dmabuf_buffer(&mut client, &mut state, BUFFER, width, height, format, modifier);
        ext_capture_frame(&mut client, &mut state, &mut dispatcher);
        (client, dispatcher, state)
    }

    #[test]
    fn an_ext_session_advertises_dmabuf_constraints_in_order() {
        let (mut client, mut dispatcher, mut state) = client_state();
        state.capture_dmabuf_override = Some(xrgb_constraints(&[0]));
        ext_session_2x2(&mut client, &mut state, &mut dispatcher);
        assert_eq!(test_sent_opcodes(&dispatcher, 33), vec![1, 1, 2, 3, 0, 4]);
        assert!(test_sent_arg(&dispatcher, 33, 2, 8));
        assert!(test_sent_arg(&dispatcher, 33, 3, crate::kms::DrmFourcc::Xrgb8888 as u32));
    }

    #[test]
    fn an_ext_frame_copies_into_a_matching_dmabuf() {
        let (mut client, mut dispatcher, mut state, output_id) = matching_dmabuf_capture();
        assert!(!test_closed(&dispatcher, &client));
        assert!(!test_sent(&dispatcher, 34, 4));
        let jobs = output_dmabuf_jobs(&state.capture, &state.objects, output_id);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].cursor, CaptureCursor::Painted);
        apply_dmabuf_output_copies(
            &mut state.capture,
            output_id,
            2,
            2,
            crate::state::FractionalScale::ONE,
            0,
            &[CapturePixelRect { x: 0, y: 0, width: 2, height: 2 }],
            vec![DmabufCopyResult { job_id: jobs[0].job_id, result: Ok(None) }],
            CaptureTimestamp { sec: 9, nsec: 8 },
        );
        publish_ext_frames(&mut state, &mut dispatcher);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert!(test_sent_arg(&dispatcher, 34, 0, 0));
        assert!(test_sent_arg(&dispatcher, 34, 1, 0));
        assert!(test_sent(&dispatcher, 34, 2));
        assert!(test_sent(&dispatcher, 34, 3));
    }

    #[test]
    fn an_ext_frame_is_ready_only_after_the_copy_fence() {
        let (mut client, mut dispatcher, mut state, output_id) = matching_dmabuf_capture();
        let jobs = output_dmabuf_jobs(&state.capture, &state.objects, output_id);
        let (fence, _write) = pipe_pair();
        apply_dmabuf_output_copies(
            &mut state.capture,
            output_id,
            2,
            2,
            crate::state::FractionalScale::ONE,
            0,
            &[CapturePixelRect { x: 0, y: 0, width: 2, height: 2 }],
            vec![DmabufCopyResult { job_id: jobs[0].job_id, result: Ok(Some(fence)) }],
            CaptureTimestamp { sec: 9, nsec: 8 },
        );
        publish_ext_frames(&mut state, &mut dispatcher);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert!(!test_sent(&dispatcher, 34, 3));
        finish_dmabuf_capture(&mut state, &mut dispatcher, jobs[0].job_id, true);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert!(test_sent(&dispatcher, 34, 3));
    }

    #[test]
    fn an_ext_frame_fails_a_dmabuf_outside_the_constraints() {
        let xrgb = || Some(xrgb_constraints(&[0]));
        for (constraints, width, height, format, modifier) in [
            (xrgb(), 2, 2, crate::drm::XRGB8888, crate::drm::Modifier(0x0100_0000_0000_0001)),
            (xrgb(), 3, 2, crate::drm::XRGB8888, crate::drm::Modifier::LINEAR),
            (xrgb(), 2, 2, crate::drm::ARGB8888, crate::drm::Modifier::LINEAR),
            (None, 2, 2, crate::drm::XRGB8888, crate::drm::Modifier::LINEAR),
        ] {
            let (client, dispatcher, _state) =
                ext_dmabuf_frame_attempt(constraints, width, height, format, modifier);
            assert!(!test_closed(&dispatcher, &client));
            assert!(test_sent_arg(&dispatcher, 34, 4, 1));
        }
    }

    #[test]
    fn an_ext_frame_whose_dmabuf_import_fails_reports_buffer_constraints() {
        for (error, reason) in [
            (crate::render::RendererError::ImportFailed, 1),
            (crate::render::RendererError::RenderFailed, 0),
        ] {
            let (mut client, mut dispatcher, mut state, output_id) = matching_dmabuf_capture();
            let jobs = output_dmabuf_jobs(&state.capture, &state.objects, output_id);
            apply_dmabuf_output_copies(
                &mut state.capture,
                output_id,
                2,
                2,
                crate::state::FractionalScale::ONE,
                0,
                &[CapturePixelRect { x: 0, y: 0, width: 2, height: 2 }],
                vec![DmabufCopyResult { job_id: jobs[0].job_id, result: Err(error) }],
                CaptureTimestamp { sec: 9, nsec: 8 },
            );
            publish_ext_frames(&mut state, &mut dispatcher);
            test_deliver(&mut client, &mut state, &mut dispatcher);
            assert!(test_sent_arg(&dispatcher, 34, 4, reason));
        }
    }

    #[test]
    fn a_cursor_session_never_advertises_or_accepts_a_dmabuf() {
        let (mut client, mut dispatcher, mut state) = client_state();
        state.capture_dmabuf_override = Some(xrgb_constraints(&[0]));
        output_source(&mut client, &mut state, &mut dispatcher);
        let pixels = vec![10, 20, 30, 255];
        let (cursor_buffer, _) = client.insert_object(
            &mut state,
            WlBuffer::new(NewWlBufferParams {
                id: WlBufferId::from(70),
                offset: 0,
                width: 1,
                height: 1,
                stride: 4,
                format: &crate::drm::ARGB8888,
                mem: crate::wayland_objects::wl_shm_pool::shared_memory_from_bytes(&pixels),
            })
            .unwrap(),
        );
        let shown = crate::buffer_content::AttachedBuffer::resolve(&state, cursor_buffer).unwrap();
        let surface = {
            let (resolved, surface) = client.insert_object(
                &mut state,
                crate::wayland_objects::wl_surface::WlSurface::new(
                    crate::protocol_generated::WlSurfaceId::from(72),
                    client.client_id(),
                    6,
                ),
            );
            surface.test_map(cursor_buffer.object_id(), 0, 0, 1, 1);
            surface.test_show_buffer(shown);
            resolved
        };
        state.seats.seat0.set_cursor_surface(surface, 0, 0);
        state.seats.seat0.pointer_pos = (10.0, 20.0);
        client.insert_object(&mut state, WlPointer::new(WlPointerId::from(40), 3));
        client.insert_object(
            &mut state,
            ExtImageCopyCaptureManagerV1::new(ExtImageCopyCaptureManagerV1Id::from(32)),
        );
        let mut event = test_request(32, 1, 3);
        event.id(ExtImageCopyCaptureCursorSessionV1Id::from(41));
        event.id(ExtImageCaptureSourceV1Id::from(31));
        event.id(WlPointerId::from(40));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureManagerV1Id::from(32),
            event,
        );
        let mut event = test_request(41, 1, 1);
        event.id(ExtImageCopyCaptureSessionV1Id::from(33));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureCursorSessionV1Id::from(41),
            event,
        );
        assert!(test_sent(&dispatcher, 33, 4));
        assert!(!test_sent(&dispatcher, 33, 2));
        assert!(!test_sent(&dispatcher, 33, 3));
        insert_dmabuf_buffer(
            &mut client,
            &mut state,
            BUFFER,
            1,
            1,
            crate::drm::XRGB8888,
            crate::drm::Modifier::LINEAR,
        );
        ext_capture_frame(&mut client, &mut state, &mut dispatcher);
        assert!(!test_sent(&dispatcher, 33, 2));
        assert!(!test_sent(&dispatcher, 33, 3));
        assert!(test_sent_arg(&dispatcher, 34, 4, 1));
    }

    #[test]
    fn changed_constraints_are_resent_on_the_next_capture() {
        let (mut client, mut dispatcher, mut state) = client_state();
        state.capture_dmabuf_override = Some(xrgb_constraints(&[0]));
        ext_session_2x2(&mut client, &mut state, &mut dispatcher);
        state.capture_dmabuf_override = Some(crate::capture_dmabuf::test_constraints(&[(
            crate::kms::DrmFourcc::Argb8888,
            &[0],
        )]));
        insert_dmabuf_buffer(
            &mut client,
            &mut state,
            BUFFER,
            2,
            2,
            crate::drm::XRGB8888,
            crate::drm::Modifier::LINEAR,
        );
        ext_capture_frame(&mut client, &mut state, &mut dispatcher);
        let dmabuf_devices = test_sent_opcodes(&dispatcher, 33)
            .iter()
            .filter(|opcode| **opcode == 2)
            .count();
        assert_eq!(dmabuf_devices, 2);
        assert!(test_sent_arg(&dispatcher, 34, 4, 1));
    }

    #[test]
    fn a_pointer_cursor_session_copies_the_cursor_image() {
        let (mut client, mut dispatcher, mut state) = client_state();
        output_source(&mut client, &mut state, &mut dispatcher);
        let pixels = vec![10, 20, 30, 255];
        let (cursor_buffer, _) = client.insert_object(
            &mut state,
            WlBuffer::new(NewWlBufferParams {
                id: WlBufferId::from(70),
                offset: 0,
                width: 1,
                height: 1,
                stride: 4,
                format: &crate::drm::ARGB8888,
                mem: crate::wayland_objects::wl_shm_pool::shared_memory_from_bytes(&pixels),
            })
            .unwrap(),
        );
        let shown = crate::buffer_content::AttachedBuffer::resolve(&state, cursor_buffer).unwrap();
        let surface = {
            let (resolved, surface) = client.insert_object(
                &mut state,
                crate::wayland_objects::wl_surface::WlSurface::new(
                    crate::protocol_generated::WlSurfaceId::from(72),
                    client.client_id(),
                    6,
                ),
            );
            surface.test_map(cursor_buffer.object_id(), 0, 0, 1, 1);
            surface.test_show_buffer(shown);
            resolved
        };
        state.seats.seat0.set_cursor_surface(surface, 0, 0);
        state.seats.seat0.pointer_pos = (10.0, 20.0);
        client.insert_object(&mut state, WlPointer::new(WlPointerId::from(40), 3));
        client.insert_object(
            &mut state,
            ExtImageCopyCaptureManagerV1::new(ExtImageCopyCaptureManagerV1Id::from(32)),
        );
        let mut event = test_request(32, 1, 3);
        event.id(ExtImageCopyCaptureCursorSessionV1Id::from(41));
        event.id(ExtImageCaptureSourceV1Id::from(31));
        event.id(WlPointerId::from(40));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureManagerV1Id::from(32),
            event,
        );
        let mut event = test_request(41, 1, 1);
        event.id(ExtImageCopyCaptureSessionV1Id::from(33));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureCursorSessionV1Id::from(41),
            event,
        );
        assert!(test_sent(&dispatcher, 41, 0));
        assert!(test_sent_arg(&dispatcher, 41, 2, 10));
        assert!(test_sent_arg(&dispatcher, 41, 3, 0));
        assert!(test_sent_arg(&dispatcher, 33, 0, 1));
        assert!(test_sent(&dispatcher, 33, 4));
        let capture_pixels = vec![0, 0, 0, 0];
        client.insert_object(
            &mut state,
            WlBuffer::new(NewWlBufferParams {
                id: WlBufferId::from(71),
                offset: 0,
                width: 1,
                height: 1,
                stride: 4,
                format: &crate::drm::ARGB8888,
                mem: crate::wayland_objects::wl_shm_pool::shared_memory_from_bytes(&capture_pixels),
            })
            .unwrap(),
        );
        let mut frame = test_request(33, 0, 1);
        frame.id(ExtImageCopyCaptureFrameV1Id::from(34));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureSessionV1Id::from(33),
            frame,
        );
        let attach = with_id(test_request(34, 1, 1), WlBufferId::from(71));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureFrameV1Id::from(34),
            attach,
        );
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureFrameV1Id::from(34),
            test_request(34, 3, 0),
        );
        assert!(!test_closed(&dispatcher, &client));
        assert!(test_sent(&dispatcher, 34, 3));
        let stored = client
            .resolve(WlBufferId::from(71), &state)
            .unwrap()
            .rref(&state)
            .content()
            .begin_capture_write(1, 1)
            .unwrap();
        assert_eq!(stored.as_slice(), [10, 20, 30, 255]);
    }

    #[test]
    fn closing_a_toplevel_closes_its_handle_and_stops_capture() {
        let (mut client, mut dispatcher, mut state) = client_state();
        ExtForeignToplevelListV1::attach(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtForeignToplevelListV1Id::from(50),
        );
        let key = announce_toplevel(&mut state, &mut dispatcher, "Terminal", "app");
        test_deliver(&mut client, &mut state, &mut dispatcher);
        let handle = state.capture.handles_for(key)[0];
        let handle_id: u32 = handle.wayland_id().into();
        assert!(test_sent(&dispatcher, handle_id, 4));
        assert!(!handle.rref(&state).is_closed());
        client.insert_object(
            &mut state,
            ExtForeignToplevelImageCaptureSourceManagerV1::new(
                ExtForeignToplevelImageCaptureSourceManagerV1Id::from(51),
            ),
        );
        let mut event = test_request(51, 0, 2);
        event.id(ExtImageCaptureSourceV1Id::from(52));
        event.id(handle.wayland_id());
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtForeignToplevelImageCaptureSourceManagerV1Id::from(51),
            event,
        );
        client.insert_object(
            &mut state,
            ExtImageCopyCaptureManagerV1::new(ExtImageCopyCaptureManagerV1Id::from(53)),
        );
        insert_buffer(&mut client, &mut state);
        let mut event = test_request(53, 0, 3);
        event.id(ExtImageCopyCaptureSessionV1Id::from(54));
        event.id(ExtImageCaptureSourceV1Id::from(52));
        event.uint(0);
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureManagerV1Id::from(53),
            event,
        );
        let mut event = test_request(54, 0, 1);
        event.id(ExtImageCopyCaptureFrameV1Id::from(55));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureSessionV1Id::from(54),
            event,
        );
        let attach = with_id(test_request(55, 1, 1), WlBufferId::from(BUFFER));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureFrameV1Id::from(55),
            attach,
        );
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureFrameV1Id::from(55),
            test_request(55, 3, 0),
        );
        close_toplevel(&mut state, &mut dispatcher, key);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert!(test_sent(&dispatcher, handle_id, 0));
        assert!(handle.rref(&state).is_closed());
        assert!(test_sent(&dispatcher, 54, 5));
        assert!(test_sent_arg(&dispatcher, 55, 4, 2));
        let mut event = test_request(51, 0, 2);
        event.id(ExtImageCaptureSourceV1Id::from(56));
        event.id(handle.wayland_id());
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtForeignToplevelImageCaptureSourceManagerV1Id::from(51),
            event,
        );
        assert!(test_closed(&dispatcher, &client));
    }

    #[test]
    fn stopping_a_toplevel_list_sends_finished_once() {
        let (mut client, mut dispatcher, mut state) = client_state();
        ExtForeignToplevelListV1::attach(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtForeignToplevelListV1Id::from(50),
        );
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtForeignToplevelListV1Id::from(50),
            test_request(50, 0, 0),
        );
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtForeignToplevelListV1Id::from(50),
            test_request(50, 0, 0),
        );
        assert!(test_sent(&dispatcher, 50, 1));
        let key = announce_toplevel(&mut state, &mut dispatcher, "Hidden", "app");
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert!(state.capture.handles_for(key).is_empty());
    }

    fn insert_toplevel(
        client: &mut crate::clients::Client,
        state: &mut State,
    ) -> (WindowId, Resolved<crate::protocol_generated::XdgToplevelId>) {
        let window = state.allocate_window_id();
        let toplevel = client
            .insert_object(
                state,
                crate::wayland_objects::xdg_toplevel::XdgToplevel::new(
                    crate::protocol_generated::XdgToplevelId::from(60),
                    Resolved::new(
                        client.client_id(),
                        crate::protocol_generated::XdgSurfaceId::from(1),
                        crate::state::ObjectId::from(1usize),
                    ),
                    7,
                    window,
                ),
            )
            .0;
        let root = Resolved::new(
            client.client_id(),
            WlSurfaceId::from(60),
            crate::state::ObjectId::from(60usize),
        );
        state.insert_window(window, root, toplevel.object_id());
        toplevel.ref_mut(state).test_set_identity("Terminal", "app");
        (window, toplevel)
    }

    fn pending_shell_states(state: &State, key: ToplevelKey) -> usize {
        state
            .capture
            .pending
            .values()
            .flatten()
            .filter(
                |item| matches!(item, Pending::ShellState { key: queued, .. } if *queued == key),
            )
            .count()
    }

    #[test]
    fn the_test_accessor_reads_a_mapped_window_and_drops_a_closed_one() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let (window, _toplevel) = insert_toplevel(&mut client, &mut state);
        assert!(test_toplevel_for_window(&state, window).is_none());

        map_window(&mut state, &mut dispatcher, window);
        let record = test_toplevel_for_window(&state, window).expect("mapped record");
        assert_eq!(record.title, "Terminal");
        assert_eq!(record.app_id, "app");
        assert!(test_toplevel_is_open(&state, record.key));
        assert!(record.ext_handles.is_empty());
        assert!(record.wlr_handles.is_empty());

        let key = record.key;
        unmap_window(&mut state, &mut dispatcher, window);
        assert!(test_toplevel_for_window(&state, window).is_none());
        assert!(!test_toplevel_is_open(&state, key));
    }

    #[test]
    fn sync_layout_shell_state_publishes_fullscreen_once() {
        let (mut client, mut dispatcher, mut state) = client_state();
        insert_output(&mut client, &mut state);
        let (surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            surface
                .ref_mut(&mut state)
                .set_role(
                    crate::wayland_objects::wl_surface::Role::XdgSurface,
                    &mut client_dispatcher,
                )
                .expect("xdg role");
        }
        let window = window_for_key(&state, key);
        assert!(state.set_window_fullscreen(window, true));

        sync_layout_shell_state(&mut state, &mut dispatcher, window);
        let record = test_toplevel_for_window(&state, window).expect("mapped record");
        assert!(record.fullscreen);
        assert!(!record.maximized);
        assert_eq!(pending_shell_states(&state, key), 1);

        test_deliver(&mut client, &mut state, &mut dispatcher);
        sync_layout_shell_state(&mut state, &mut dispatcher, window);
        assert_eq!(pending_shell_states(&state, key), 0);
        let again = test_toplevel_for_window(&state, window).expect("mapped record");
        assert!(again.fullscreen);
        assert!(!again.maximized);
    }

    #[test]
    fn mapping_a_toplevel_publishes_its_identity_and_unmap_stops_capture() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let (window, toplevel) = insert_toplevel(&mut client, &mut state);
        ExtForeignToplevelListV1::attach(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtForeignToplevelListV1Id::from(50),
        );
        map_window(&mut state, &mut dispatcher, window);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        let key = state.capture.by_window[&window];
        let handle = state.capture.handles_for(key)[0];
        let handle_id: u32 = handle.wayland_id().into();
        assert_eq!(handle.rref(&state).title(), "Terminal");
        assert_eq!(handle.rref(&state).identifier(), key.identifier());
        assert!(test_sent(&dispatcher, handle_id, 4));
        assert!(test_sent(&dispatcher, handle_id, 1));

        let mut event = test_request(60, 2, 1);
        event.string("Next");
        test_dispatch(&mut client, &mut state, &mut dispatcher, toplevel.wayland_id(), event);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert_eq!(handle.rref(&state).title(), "Next");
        retitle_window(&mut state, &mut dispatcher, window, "Next".to_string());
        assert!(state.capture.pending.get(&client.client_id()).is_none());

        client.insert_object(
            &mut state,
            ExtForeignToplevelImageCaptureSourceManagerV1::new(
                ExtForeignToplevelImageCaptureSourceManagerV1Id::from(51),
            ),
        );
        let mut event = test_request(51, 0, 2);
        event.id(ExtImageCaptureSourceV1Id::from(52));
        event.id(handle.wayland_id());
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtForeignToplevelImageCaptureSourceManagerV1Id::from(51),
            event,
        );
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtForeignToplevelImageCaptureSourceManagerV1Id::from(51),
            test_request(51, 1, 0),
        );
        assert!(client
            .resolve(ExtImageCaptureSourceV1Id::from(52), &state)
            .is_some());
        client.insert_object(
            &mut state,
            ExtImageCopyCaptureManagerV1::new(ExtImageCopyCaptureManagerV1Id::from(53)),
        );
        let mut event = test_request(53, 0, 3);
        event.id(ExtImageCopyCaptureSessionV1Id::from(54));
        event.id(ExtImageCaptureSourceV1Id::from(52));
        event.uint(0);
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureManagerV1Id::from(53),
            event,
        );
        let first_identifier = handle.rref(&state).identifier().to_string();
        unmap_window(&mut state, &mut dispatcher, window);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert!(handle.rref(&state).is_closed());
        assert!(test_sent(&dispatcher, 54, 5));

        map_window(&mut state, &mut dispatcher, window);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        let remapped = state.capture.by_window[&window];
        let again = state.capture.handles_for(remapped)[0];
        assert_ne!(again.rref(&state).identifier(), first_identifier);
        assert_ne!(remapped, key);
    }

    #[test]
    fn a_later_list_receives_mapped_toplevels_without_replacing_old_handles() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let (window, _toplevel) = insert_toplevel(&mut client, &mut state);
        map_window(&mut state, &mut dispatcher, window);
        let first = ExtForeignToplevelListV1::attach(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtForeignToplevelListV1Id::from(50),
        );
        test_deliver(&mut client, &mut state, &mut dispatcher);
        let key = state.capture.by_window[&window];
        assert_eq!(state.capture.handles_for(key).len(), 1);
        let original = state.capture.handles_for(key)[0];
        ExtForeignToplevelListV1::attach(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtForeignToplevelListV1Id::from(61),
        );
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert_eq!(state.capture.handles_for(key).len(), 2);
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            original.wayland_id(),
            test_request(original.wayland_id().into(), 0, 0),
        );
        assert_eq!(state.capture.handles_for(key).len(), 1);
        sync_mapped_toplevels(&mut state, &mut dispatcher, first);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert_eq!(state.capture.handles_for(key).len(), 1);
        assert!(test_sent(&dispatcher, 50, 0));
        assert!(test_sent(&dispatcher, 61, 0));
    }

    #[test]
    fn destroying_an_output_source_manager_leaves_the_source() {
        let (mut client, mut dispatcher, mut state) = client_state();
        output_source(&mut client, &mut state, &mut dispatcher);
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtOutputImageCaptureSourceManagerV1Id::from(30),
            test_request(30, 1, 0),
        );
        assert!(client
            .resolve(ExtOutputImageCaptureSourceManagerV1Id::from(30), &state)
            .is_none());
        assert!(client
            .resolve(ExtImageCaptureSourceV1Id::from(31), &state)
            .is_some());
    }

    fn shm_capture_buffer(
        client: &mut crate::clients::Client,
        state: &mut State,
        id: u32,
        width: i32,
        height: i32,
        stride: i32,
        pixels: Vec<u8>,
        format: &'static crate::drm::Format,
    ) -> Resolved<crate::protocol_generated::WlBufferId> {
        client
            .insert_object(
                state,
                WlBuffer::new(NewWlBufferParams {
                    id: crate::protocol_generated::WlBufferId::from(id),
                    offset: 0,
                    width,
                    height,
                    stride,
                    format,
                    mem: crate::wayland_objects::wl_shm_pool::shared_memory_from_bytes(&pixels),
                })
                .unwrap(),
            )
            .0
    }

    fn insert_dmabuf_buffer(
        client: &mut crate::clients::Client,
        state: &mut State,
        id: u32,
        width: i32,
        height: i32,
        format: &'static crate::drm::Format,
        modifier: crate::drm::Modifier,
    ) -> Resolved<WlBufferId> {
        let fd = std::os::fd::OwnedFd::from(std::fs::File::open("/dev/null").unwrap());
        let dmabuf = crate::dmabuf::DmaBuf {
            id: crate::dmabuf::DmaBufId::next(),
            width,
            height,
            format,
            modifier,
            planes: Box::new([crate::dmabuf::DmaBufPlane {
                offset: 0,
                stride: (width as u32) * 4,
                fd,
            }]),
            sampling_device: None,
        };
        client
            .insert_object(
                state,
                WlBuffer::new_dmabuf(crate::wayland_objects::wl_buffer::NewDmabufWlBufferParams {
                    id: WlBufferId::from(id),
                    dmabuf,
                    y_inverted: false,
                    import_rejected: false,
                })
                .unwrap(),
            )
            .0
    }

    fn pipe_pair() -> (std::os::fd::OwnedFd, std::os::fd::OwnedFd) {
        use std::os::fd::FromRawFd;
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        unsafe {
            (std::os::fd::OwnedFd::from_raw_fd(fds[0]), std::os::fd::OwnedFd::from_raw_fd(fds[1]))
        }
    }

    fn xrgb_constraints(modifiers: &[u64]) -> crate::capture_dmabuf::CaptureDmabufConstraints {
        crate::capture_dmabuf::test_constraints(&[(crate::kms::DrmFourcc::Xrgb8888, modifiers)])
    }

    fn screencopy_device(
        state: &mut State,
        constraints: crate::capture_dmabuf::CaptureDmabufConstraints,
    ) {
        state.dmabuf_main_device_override = Some(constraints.device);
        state.capture_dmabuf_override = Some(constraints);
    }

    #[test]
    fn submit_capture_checks_a_dmabuf_against_the_device() {
        use crate::capture_dmabuf::CaptureDmabufError;
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        let buffer = insert_dmabuf_buffer(
            &mut client,
            &mut state,
            40,
            640,
            480,
            crate::drm::XRGB8888,
            crate::drm::Modifier::LINEAR,
        );
        let request = CaptureJobRequest {
            target: CaptureTarget::Output(output_id),
            buffer,
            width: 640,
            height: 480,
            cursor: CaptureCursor::Hidden,
        };
        assert_eq!(
            submit_capture(&mut state, &mut dispatcher, request),
            Err(CaptureQueueError::Dmabuf(CaptureDmabufError::NoDevice))
        );
        state.capture_dmabuf_override = Some(crate::capture_dmabuf::test_constraints(&[(
            crate::kms::DrmFourcc::Argb8888,
            &[0],
        )]));
        assert_eq!(
            submit_capture(&mut state, &mut dispatcher, request),
            Err(CaptureQueueError::Dmabuf(CaptureDmabufError::Format))
        );
        state.capture_dmabuf_override = Some(xrgb_constraints(&[0]));
        let small = CaptureJobRequest { width: 320, ..request };
        assert_eq!(
            submit_capture(&mut state, &mut dispatcher, small),
            Err(CaptureQueueError::Dmabuf(CaptureDmabufError::Size))
        );
        state.capture_dmabuf_override = Some(xrgb_constraints(&[0x0100_0000_0000_0001]));
        let job = submit_capture(&mut state, &mut dispatcher, request).unwrap();
        assert_eq!(
            state.capture.jobs[&job].kind,
            CaptureBufferKind::Dmabuf { device: DrmId::from(1usize) }
        );
        assert_eq!(
            submit_capture(&mut state, &mut dispatcher, request),
            Err(CaptureQueueError::BufferBusy)
        );
    }

    #[test]
    fn a_rendering_dmabuf_job_is_busy_unpublished_and_finished_by_its_fence() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        let buffer = insert_dmabuf_buffer(
            &mut client,
            &mut state,
            40,
            640,
            480,
            crate::drm::XRGB8888,
            crate::drm::Modifier::LINEAR,
        );
        state.capture_dmabuf_override = Some(xrgb_constraints(&[0]));
        let request = CaptureJobRequest {
            target: CaptureTarget::Output(output_id),
            buffer,
            width: 640,
            height: 480,
            cursor: CaptureCursor::Hidden,
        };
        let job = submit_capture(&mut state, &mut dispatcher, request).unwrap();
        let (read, _write) = pipe_pair();
        {
            let entry = state.capture.jobs.get_mut(&job).unwrap();
            entry.status = CaptureJobStatus::Rendering;
            entry.fence = Some(Rc::new(read));
        }
        assert_eq!(
            submit_capture(&mut state, &mut dispatcher, request),
            Err(CaptureQueueError::BufferBusy)
        );
        start_capture_fence_waiters(&mut state, &mut dispatcher);
        assert!(dispatcher
            .test_has_queued_action::<crate::capture_dmabuf::CaptureFenceWaiterAction>(
                |action| matches!(action, crate::capture_dmabuf::CaptureFenceWaiterAction::Start)
            ));
        assert!(state.capture.jobs[&job].fence.is_none());
        start_capture_fence_waiters(&mut state, &mut dispatcher);
        assert_eq!(
            dispatcher.test_count_queued_action::<crate::capture_dmabuf::CaptureFenceWaiterAction>(
                |action| matches!(action, crate::capture_dmabuf::CaptureFenceWaiterAction::Start)
            ),
            1
        );
        finish_dmabuf_capture(&mut state, &mut dispatcher, job, true);
        assert_eq!(state.capture.jobs[&job].status, CaptureJobStatus::Written);
        finish_dmabuf_capture(&mut state, &mut dispatcher, job, false);
        assert_eq!(state.capture.jobs[&job].status, CaptureJobStatus::Written);
    }

    #[test]
    fn the_shm_pass_leaves_dmabuf_jobs_to_the_gpu_copy() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        let buffer = insert_dmabuf_buffer(
            &mut client,
            &mut state,
            40,
            640,
            480,
            crate::drm::XRGB8888,
            crate::drm::Modifier::LINEAR,
        );
        state.capture_dmabuf_override = Some(xrgb_constraints(&[0]));
        let job = submit_output_capture(
            &mut state,
            &mut dispatcher,
            output_id,
            buffer,
            CaptureCursor::Painted,
            None,
            true,
        )
        .unwrap();
        assert!(output_copy_specs(&state.capture, &state.objects, output_id).is_empty());
        apply_rendered_output(
            &mut state.capture,
            &state.objects,
            output_id,
            640,
            480,
            crate::state::FractionalScale::ONE,
            0,
            &[],
            vec![],
            CaptureTimestamp { sec: 1, nsec: 0 },
        );
        assert_eq!(state.capture.jobs[&job].status, CaptureJobStatus::Queued);
        let jobs = output_dmabuf_jobs(&state.capture, &state.objects, output_id);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].job_id, job);
        assert_eq!(jobs[0].rect, CapturePixelRect { x: 0, y: 0, width: 640, height: 480 });
        assert_eq!(jobs[0].cursor, CaptureCursor::Painted);
    }

    #[test]
    fn a_queued_dmabuf_job_with_a_destroyed_buffer_fails() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        state.capture_dmabuf_override = Some(xrgb_constraints(&[0]));
        let buffer = insert_dmabuf_buffer(
            &mut client,
            &mut state,
            40,
            640,
            480,
            crate::drm::XRGB8888,
            crate::drm::Modifier::LINEAR,
        );
        let job = submit_output_capture(
            &mut state,
            &mut dispatcher,
            output_id,
            buffer,
            CaptureCursor::Hidden,
            None,
            true,
        )
        .unwrap();
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            WlBufferId::from(40),
            test_request(40, 0, 0),
        );
        assert!(output_dmabuf_jobs(&state.capture, &state.objects, output_id).is_empty());
        assert_eq!(state.capture.jobs[&job].status, CaptureJobStatus::Queued);
        apply_dmabuf_output_copies(
            &mut state.capture,
            output_id,
            640,
            480,
            crate::state::FractionalScale::ONE,
            0,
            &[],
            vec![],
            CaptureTimestamp { sec: 1, nsec: 0 },
        );
        assert_eq!(state.capture.jobs[&job].status, CaptureJobStatus::Failed);
    }

    #[test]
    fn gpu_copy_results_finish_wait_or_fail_their_jobs() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        state.capture_dmabuf_override = Some(xrgb_constraints(&[0]));
        let mut jobs = Vec::new();
        for id in [40, 41, 42, 43] {
            let buffer = insert_dmabuf_buffer(
                &mut client,
                &mut state,
                id,
                640,
                480,
                crate::drm::XRGB8888,
                crate::drm::Modifier::LINEAR,
            );
            jobs.push(
                submit_output_capture(
                    &mut state,
                    &mut dispatcher,
                    output_id,
                    buffer,
                    CaptureCursor::Hidden,
                    None,
                    true,
                )
                .unwrap(),
            );
        }
        let (a, b, c, d) = (jobs[0], jobs[1], jobs[2], jobs[3]);
        let (read, _write) = pipe_pair();
        let full = CapturePixelRect { x: 0, y: 0, width: 640, height: 480 };
        apply_dmabuf_output_copies(
            &mut state.capture,
            output_id,
            640,
            480,
            crate::state::FractionalScale::ONE,
            0,
            &[full],
            vec![
                DmabufCopyResult { job_id: a, result: Ok(None) },
                DmabufCopyResult { job_id: b, result: Ok(Some(read)) },
                DmabufCopyResult {
                    job_id: c,
                    result: Err(crate::render::RendererError::ImportFailed),
                },
            ],
            CaptureTimestamp { sec: 3, nsec: 4 },
        );
        assert_eq!(state.capture.jobs[&a].status, CaptureJobStatus::Written);
        let sample = &state.capture.samples[&a];
        assert_eq!(sample.damage, vec![full]);
        assert_eq!(sample.tv_sec_lo, 3);
        assert_eq!(state.capture.jobs[&b].status, CaptureJobStatus::Rendering);
        assert!(state.capture.jobs[&b].fence.is_some());
        assert!(state.capture.samples.contains_key(&b));
        assert_eq!(state.capture.jobs[&c].status, CaptureJobStatus::Failed);
        assert!(state.capture.jobs[&c].buffer_rejected);
        assert_eq!(state.capture.jobs[&d].status, CaptureJobStatus::Failed);
        assert!(!state.capture.jobs[&d].buffer_rejected);
        start_capture_fence_waiters(&mut state, &mut dispatcher);
        assert_eq!(
            dispatcher.test_count_queued_action::<crate::capture_dmabuf::CaptureFenceWaiterAction>(
                |action| matches!(action, crate::capture_dmabuf::CaptureFenceWaiterAction::Start)
            ),
            1
        );
    }

    #[test]
    fn dmabuf_jobs_pending_follows_the_device() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        let buffer = insert_dmabuf_buffer(
            &mut client,
            &mut state,
            40,
            640,
            480,
            crate::drm::XRGB8888,
            crate::drm::Modifier::LINEAR,
        );
        state.capture_dmabuf_override = Some(xrgb_constraints(&[0]));
        let job = submit_output_capture(
            &mut state,
            &mut dispatcher,
            output_id,
            buffer,
            CaptureCursor::Hidden,
            None,
            true,
        )
        .unwrap();
        assert!(dmabuf_jobs_pending(&state.capture, DrmId::from(1usize)));
        assert!(!dmabuf_jobs_pending(&state.capture, DrmId::from(2usize)));
        let full = CapturePixelRect { x: 0, y: 0, width: 640, height: 480 };
        apply_dmabuf_output_copies(
            &mut state.capture,
            output_id,
            640,
            480,
            crate::state::FractionalScale::ONE,
            0,
            &[full],
            vec![DmabufCopyResult { job_id: job, result: Ok(None) }],
            CaptureTimestamp { sec: 1, nsec: 0 },
        );
        assert!(!dmabuf_jobs_pending(&state.capture, DrmId::from(1usize)));
        assert!(!dmabuf_jobs_pending(&state.capture, DrmId::from(2usize)));
    }

    #[test]
    fn a_gpu_copy_for_a_resized_output_fails() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        let buffer = insert_dmabuf_buffer(
            &mut client,
            &mut state,
            40,
            640,
            480,
            crate::drm::XRGB8888,
            crate::drm::Modifier::LINEAR,
        );
        state.capture_dmabuf_override = Some(xrgb_constraints(&[0]));
        let job = submit_output_capture(
            &mut state,
            &mut dispatcher,
            output_id,
            buffer,
            CaptureCursor::Hidden,
            None,
            true,
        )
        .unwrap();
        let full = CapturePixelRect { x: 0, y: 0, width: 640, height: 480 };
        apply_dmabuf_output_copies(
            &mut state.capture,
            output_id,
            320,
            240,
            crate::state::FractionalScale::ONE,
            0,
            &[full],
            vec![DmabufCopyResult { job_id: job, result: Ok(None) }],
            CaptureTimestamp { sec: 1, nsec: 0 },
        );
        assert_eq!(state.capture.jobs[&job].status, CaptureJobStatus::Failed);
        assert!(!state.capture.samples.contains_key(&job));
    }

    #[test]
    fn a_capture_fence_waiter_polls_and_fails_its_job_on_error() {
        use crate::capture_dmabuf::{
            CaptureFenceWaiter, CaptureFenceWaiterAction, CaptureFenceWaiterId,
        };
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        let buffer = insert_dmabuf_buffer(
            &mut client,
            &mut state,
            40,
            640,
            480,
            crate::drm::XRGB8888,
            crate::drm::Modifier::LINEAR,
        );
        state.capture_dmabuf_override = Some(xrgb_constraints(&[0]));
        let request = CaptureJobRequest {
            target: CaptureTarget::Output(output_id),
            buffer,
            width: 640,
            height: 480,
            cursor: CaptureCursor::Hidden,
        };
        let job = submit_capture(&mut state, &mut dispatcher, request).unwrap();
        let (read, _write) = pipe_pair();
        state.capture.jobs.get_mut(&job).unwrap().status = CaptureJobStatus::Rendering;
        let id = CaptureFenceWaiterId::from(9u64);
        let mut waiter = CaptureFenceWaiter::new(id, job, read);
        waiter
            .process(&mut state, CaptureFenceWaiterAction::Start, &mut dispatcher)
            .unwrap();
        assert!(dispatcher.test_has_queued_action::<crate::io_uring::model::IoUringAction>(
            |action| matches!(action, crate::io_uring::model::IoUringAction::Poll { .. })
        ));
        waiter
            .process(&mut state, CaptureFenceWaiterAction::Failed, &mut dispatcher)
            .unwrap();
        assert_eq!(state.capture.jobs[&job].status, CaptureJobStatus::Failed);
        assert!(dispatcher.test_stop_queued(id));

        let second = submit_capture(&mut state, &mut dispatcher, request).unwrap();
        state.capture.jobs.get_mut(&second).unwrap().status = CaptureJobStatus::Rendering;
        let (read, _write) = pipe_pair();
        let second_id = CaptureFenceWaiterId::from(10u64);
        let mut waiter = CaptureFenceWaiter::new(second_id, second, read);
        waiter
            .process(&mut state, CaptureFenceWaiterAction::Start, &mut dispatcher)
            .unwrap();
        waiter
            .process(&mut state, CaptureFenceWaiterAction::Ready, &mut dispatcher)
            .unwrap();
        assert!(dispatcher.test_has_queued_action::<crate::io_uring::model::IoUringAction>(
            |action| matches!(action, crate::io_uring::model::IoUringAction::PollRemove { .. })
        ));
        assert_eq!(state.capture.jobs[&second].status, CaptureJobStatus::Written);
    }

    #[test]
    fn destroying_a_finished_frame_drops_its_job() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = state.insert_output(test_output_drm1(0, 0, 2, 2));
        client.insert_object(
            &mut state,
            WlOutput::new(WlOutputId::from(OUTPUT_OBJECT), output_id, 4),
        );
        client.insert_object(
            &mut state,
            ExtOutputImageCaptureSourceManagerV1::new(
                ExtOutputImageCaptureSourceManagerV1Id::from(30),
            ),
        );
        let mut event = test_request(30, 0, 2);
        event.id(ExtImageCaptureSourceV1Id::from(31));
        event.id(WlOutputId::from(OUTPUT_OBJECT));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtOutputImageCaptureSourceManagerV1Id::from(30),
            event,
        );
        insert_buffer(&mut client, &mut state);
        client.insert_object(
            &mut state,
            ExtImageCopyCaptureManagerV1::new(ExtImageCopyCaptureManagerV1Id::from(32)),
        );
        let mut event = test_request(32, 0, 3);
        event.id(ExtImageCopyCaptureSessionV1Id::from(33));
        event.id(ExtImageCaptureSourceV1Id::from(31));
        event.uint(1);
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureManagerV1Id::from(32),
            event,
        );
        let mut frame = test_request(33, 0, 1);
        frame.id(ExtImageCopyCaptureFrameV1Id::from(34));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureSessionV1Id::from(33),
            frame,
        );
        let attach = with_id(test_request(34, 1, 1), WlBufferId::from(BUFFER));
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureFrameV1Id::from(34),
            attach,
        );
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureFrameV1Id::from(34),
            test_request(34, 3, 0),
        );
        let specs = output_copy_specs(&state.capture, &state.objects, output_id);
        assert_eq!(specs.len(), 1);
        apply_rendered_output(
            &mut state.capture,
            &state.objects,
            output_id,
            2,
            2,
            crate::state::FractionalScale::ONE,
            0,
            &[CapturePixelRect { x: 0, y: 0, width: 2, height: 2 }],
            vec![RenderedOutputCopy {
                job_id: specs[0].job_id,
                bytes: vec![4, 5, 6, 7, 4, 5, 6, 7, 4, 5, 6, 7, 4, 5, 6, 7],
                stride: specs[0].stride,
                read_ok: true,
            }],
            CaptureTimestamp { sec: 9, nsec: 8 },
        );
        assert!(!state.capture.jobs.is_empty());
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureFrameV1Id::from(34),
            test_request(34, 0, 0),
        );
        assert!(state.capture.jobs.is_empty());
        assert!(state.capture.samples.is_empty());
    }

    #[test]
    fn a_rejected_dmabuf_reports_buffer_constraints() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        let buffer = insert_dmabuf_buffer(
            &mut client,
            &mut state,
            40,
            640,
            480,
            crate::drm::XRGB8888,
            crate::drm::Modifier::LINEAR,
        );
        state.capture_dmabuf_override = Some(xrgb_constraints(&[0]));
        let job = submit_capture(
            &mut state,
            &mut dispatcher,
            CaptureJobRequest {
                target: CaptureTarget::Output(output_id),
                buffer,
                width: 640,
                height: 480,
                cursor: CaptureCursor::Hidden,
            },
        )
        .unwrap();
        let entry = state.capture.jobs.get_mut(&job).unwrap();
        entry.status = CaptureJobStatus::Failed;
        entry.buffer_rejected = true;
        assert_eq!(
            ext_failure_reason(&state, job),
            crate::protocol_generated::ext_image_copy_capture_frame_v1::FailureReason::BufferConstraints
                as u32
        );
    }

    #[test]
    fn a_dmabuf_toplevel_job_renders_on_an_output_of_its_device() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        let key = announce_toplevel(&mut state, &mut dispatcher, "Terminal", "app");
        let buffer = insert_dmabuf_buffer(
            &mut client,
            &mut state,
            41,
            1,
            1,
            crate::drm::XRGB8888,
            crate::drm::Modifier::LINEAR,
        );
        let request = CaptureJobRequest {
            target: CaptureTarget::Toplevel(key),
            buffer,
            width: 1,
            height: 1,
            cursor: CaptureCursor::Hidden,
        };
        state.capture_dmabuf_override = Some(crate::capture_dmabuf::CaptureDmabufConstraints {
            drm_id: DrmId::from(2usize),
            ..xrgb_constraints(&[0])
        });
        assert_eq!(
            submit_capture(&mut state, &mut dispatcher, request),
            Err(CaptureQueueError::Dmabuf(crate::capture_dmabuf::CaptureDmabufError::NoDevice))
        );
        state.capture_dmabuf_override = Some(xrgb_constraints(&[0]));
        let job = submit_capture(&mut state, &mut dispatcher, request).unwrap();
        assert_eq!(state.capture.jobs[&job].outputs, vec![output_id]);
    }

    #[test]
    fn a_toplevel_dmabuf_copy_checks_its_size_and_records_the_sample() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let _output_id = insert_output(&mut client, &mut state);
        let key = announce_toplevel(&mut state, &mut dispatcher, "Terminal", "app");
        state.capture_dmabuf_override = Some(xrgb_constraints(&[0]));
        let mut jobs = Vec::new();
        for id in [41, 42, 43] {
            let buffer = insert_dmabuf_buffer(
                &mut client,
                &mut state,
                id,
                1,
                1,
                crate::drm::XRGB8888,
                crate::drm::Modifier::LINEAR,
            );
            let job = submit_capture(
                &mut state,
                &mut dispatcher,
                CaptureJobRequest {
                    target: CaptureTarget::Toplevel(key),
                    buffer,
                    width: 1,
                    height: 1,
                    cursor: CaptureCursor::Hidden,
                },
            )
            .unwrap();
            state.capture.jobs.get_mut(&job).unwrap().pixel_rect =
                Some(CapturePixelRect { x: 0, y: 0, width: 1, height: 1 });
            jobs.push(job);
        }
        let (a, b, c) = (jobs[0], jobs[1], jobs[2]);
        let timestamp = CaptureTimestamp { sec: 1, nsec: 0 };
        apply_dmabuf_toplevel(&mut state.capture, key, 2, 2, &[], a, Ok(None), timestamp);
        assert_eq!(state.capture.jobs[&a].status, CaptureJobStatus::Failed);
        apply_dmabuf_toplevel(&mut state.capture, key, 1, 1, &[], b, Ok(None), timestamp);
        assert_eq!(state.capture.jobs[&b].status, CaptureJobStatus::Written);
        assert!(state.capture.samples[&b].damage.is_empty());
        apply_dmabuf_toplevel(
            &mut state.capture,
            key,
            1,
            1,
            &[],
            c,
            Err(crate::render::RendererError::TargetFailed),
            timestamp,
        );
        assert_eq!(state.capture.jobs[&c].status, CaptureJobStatus::Failed);
        assert!(state.capture.jobs[&c].buffer_rejected);
    }

    #[test]
    fn job_dmabuf_content_is_only_for_dmabuf_jobs() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let _output_id = insert_output(&mut client, &mut state);
        let key = announce_toplevel(&mut state, &mut dispatcher, "Terminal", "app");
        let shm = shm_capture_buffer(
            &mut client,
            &mut state,
            44,
            1,
            1,
            4,
            vec![0; 4],
            crate::drm::ARGB8888,
        );
        let shm_job = submit_capture(
            &mut state,
            &mut dispatcher,
            CaptureJobRequest {
                target: CaptureTarget::Toplevel(key),
                buffer: shm,
                width: 1,
                height: 1,
                cursor: CaptureCursor::Hidden,
            },
        )
        .unwrap();
        assert!(job_dmabuf_content(&state, shm_job).is_none());

        state.capture_dmabuf_override = Some(xrgb_constraints(&[0]));
        let buffer = insert_dmabuf_buffer(
            &mut client,
            &mut state,
            45,
            1,
            1,
            crate::drm::XRGB8888,
            crate::drm::Modifier::LINEAR,
        );
        let dmabuf_job = submit_capture(
            &mut state,
            &mut dispatcher,
            CaptureJobRequest {
                target: CaptureTarget::Toplevel(key),
                buffer,
                width: 1,
                height: 1,
                cursor: CaptureCursor::Hidden,
            },
        )
        .unwrap();
        assert!(job_dmabuf_content(&state, dmabuf_job).is_some());
    }

    #[test]
    fn capture_shm_rejects_a_buffer_that_cannot_hold_the_image() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let tight = shm_capture_buffer(
            &mut client,
            &mut state,
            70,
            2,
            2,
            8,
            vec![0; 32],
            crate::drm::ARGB8888,
        );
        assert_eq!(
            tight
                .rref(&state)
                .content()
                .begin_capture_write(1, 2)
                .unwrap_err(),
            crate::wayland_objects::wl_buffer::CaptureBufferError::Size
        );
        let short_stride = shm_capture_buffer(
            &mut client,
            &mut state,
            71,
            2,
            1,
            4,
            vec![0; 4],
            crate::drm::ARGB8888,
        );
        assert_eq!(
            short_stride
                .rref(&state)
                .content()
                .begin_capture_write(2, 1)
                .unwrap_err(),
            crate::wayland_objects::wl_buffer::CaptureBufferError::Stride
        );
        let overflow = shm_capture_buffer(
            &mut client,
            &mut state,
            72,
            2,
            2,
            16,
            vec![0; 16],
            crate::drm::XRGB8888,
        );
        assert_eq!(
            overflow
                .rref(&state)
                .content()
                .begin_capture_write(2, 2)
                .unwrap_err(),
            crate::wayland_objects::wl_buffer::CaptureBufferError::Overflow
        );
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            client.delete_id(
                &crate::wayland_objects::wl_display::WlDisplay::default(),
                &mut state,
                &mut client_dispatcher,
                tight.wayland_id().into(),
            );
        }
        assert!(tight.try_ref(&state).is_none());
        let format = Box::leak(Box::new(crate::drm::Format {
            drm: crate::kms::DrmFourcc::Abgr8888,
            ..*crate::drm::ARGB8888
        }));
        let foreign = shm_capture_buffer(&mut client, &mut state, 73, 1, 1, 4, vec![0; 4], format);
        assert_eq!(
            foreign
                .rref(&state)
                .content()
                .begin_capture_write(1, 1)
                .unwrap_err(),
            crate::wayland_objects::wl_buffer::CaptureBufferError::Format
        );
    }

    #[test]
    fn a_queued_capture_writes_top_left_rows_once_and_stops_with_its_source() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        let buffer = shm_capture_buffer(
            &mut client,
            &mut state,
            80,
            2,
            1,
            16,
            vec![0xAB; 16],
            crate::drm::ARGB8888,
        );
        let other = shm_capture_buffer(
            &mut client,
            &mut state,
            81,
            2,
            1,
            8,
            vec![0xCD; 8],
            crate::drm::XRGB8888,
        );
        let hidden = submit_capture(
            &mut state,
            &mut dispatcher,
            CaptureJobRequest {
                target: CaptureTarget::Output(output_id),
                buffer,
                width: 2,
                height: 1,
                cursor: CaptureCursor::Hidden,
            },
        )
        .unwrap();
        let painted = submit_capture(
            &mut state,
            &mut dispatcher,
            CaptureJobRequest {
                target: CaptureTarget::Output(output_id),
                buffer: other,
                width: 2,
                height: 1,
                cursor: CaptureCursor::Painted,
            },
        )
        .unwrap();
        assert_eq!(
            submit_capture(
                &mut state,
                &mut dispatcher,
                CaptureJobRequest {
                    target: CaptureTarget::Output(output_id),
                    buffer,
                    width: 2,
                    height: 1,
                    cursor: CaptureCursor::Hidden,
                },
            ),
            Err(CaptureQueueError::BufferBusy)
        );
        assert_eq!(queued_jobs_for_output(&state, output_id), vec![hidden, painted]);
        assert_eq!(capture_job_cursor(&state, painted), Some(CaptureCursor::Painted));
        assert!(dispatcher
            .test_has_queued_action::<crate::scheduler::output_scheduler::OutputSchedulerAction>(
                |action| matches!(
                    action,
                    crate::scheduler::output_scheduler::OutputSchedulerAction::RequestFrame { .. }
                ),
            ));
        let pixels = [1, 2, 3, 4, 5, 6, 7, 8];
        assert_eq!(complete_capture(&mut state, hidden, &pixels, 8), CaptureFinish::Written);
        assert_eq!(
            buffer
                .rref(&state)
                .content()
                .begin_capture_write(2, 1)
                .unwrap()
                .as_slice(),
            &[1, 2, 3, 4, 5, 6, 7, 8, 0xAB, 0xAB, 0xAB, 0xAB, 0xAB, 0xAB, 0xAB, 0xAB]
        );
        assert_eq!(
            complete_capture(&mut state, hidden, &[9; 8], 8),
            CaptureFinish::AlreadyFinished
        );
        assert_eq!(
            buffer
                .rref(&state)
                .content()
                .begin_capture_write(2, 1)
                .unwrap()
                .as_slice()[0],
            1
        );
        assert_eq!(capture_job_cursor(&state, painted), Some(CaptureCursor::Painted));
        output_removed(&mut state, &mut dispatcher, output_id);
        assert_eq!(
            complete_capture(&mut state, painted, &[9; 8], 8),
            CaptureFinish::AlreadyFinished
        );
        assert_eq!(
            other
                .rref(&state)
                .content()
                .begin_capture_write(2, 1)
                .unwrap()
                .as_slice(),
            &[0xCD; 8]
        );

        let key = announce_toplevel(&mut state, &mut dispatcher, "Terminal", "app");
        let toplevel_buffer = shm_capture_buffer(
            &mut client,
            &mut state,
            82,
            1,
            1,
            4,
            vec![0; 4],
            crate::drm::ARGB8888,
        );
        let toplevel_job = submit_capture(
            &mut state,
            &mut dispatcher,
            CaptureJobRequest {
                target: CaptureTarget::Toplevel(key),
                buffer: toplevel_buffer,
                width: 1,
                height: 1,
                cursor: CaptureCursor::Hidden,
            },
        )
        .unwrap();
        close_toplevel(&mut state, &mut dispatcher, key);
        assert_eq!(fail_capture(&mut state, toplevel_job), CaptureFinish::AlreadyFinished);
        assert_eq!(
            submit_capture(
                &mut state,
                &mut dispatcher,
                CaptureJobRequest {
                    target: CaptureTarget::Toplevel(key),
                    buffer: toplevel_buffer,
                    width: 1,
                    height: 1,
                    cursor: CaptureCursor::Hidden,
                },
            ),
            Err(CaptureQueueError::SourceGone)
        );
    }

    #[test]
    fn an_output_region_becomes_buffer_pixels() {
        let scale = crate::state::FractionalScale::ONE;
        assert_eq!(
            output_capture_rect(200, 100, scale, 0, Some((10, 20, 30, 40))),
            Some(CapturePixelRect { x: 10, y: 20, width: 30, height: 40 })
        );
        assert_eq!(
            output_capture_rect(4, 2, scale, 0, Some((3, 1, 8, 8))),
            Some(CapturePixelRect { x: 3, y: 1, width: 1, height: 1 })
        );
        assert_eq!(output_capture_rect(4, 2, scale, 0, Some((10, 0, 1, 1))), None);
        assert_eq!(
            output_capture_rect(8, 4, crate::state::FractionalScale::TWO, 0, Some((1, 1, 2, 1))),
            Some(CapturePixelRect { x: 2, y: 2, width: 4, height: 2 })
        );
        assert_eq!(
            output_capture_rect(8, 4, scale, 1, None),
            Some(CapturePixelRect { x: 0, y: 0, width: 8, height: 4 })
        );
    }

    #[test]
    fn output_capture_records_damage_without_sharing_cursor_modes() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = state.insert_output(test_output_drm1(0, 0, 4, 2));
        let hidden = shm_capture_buffer(
            &mut client,
            &mut state,
            70,
            4,
            2,
            16,
            vec![0xAB; 32],
            crate::drm::ARGB8888,
        );
        let painted = shm_capture_buffer(
            &mut client,
            &mut state,
            71,
            4,
            2,
            16,
            vec![0xCD; 32],
            crate::drm::ARGB8888,
        );
        let too_small = shm_capture_buffer(
            &mut client,
            &mut state,
            72,
            2,
            2,
            8,
            vec![0; 16],
            crate::drm::ARGB8888,
        );
        assert!(matches!(
            submit_output_capture(
                &mut state,
                &mut dispatcher,
                output_id,
                too_small,
                CaptureCursor::Hidden,
                None,
                false,
            ),
            Err(CaptureQueueError::Buffer(_))
        ));
        assert_eq!(
            submit_output_capture(
                &mut state,
                &mut dispatcher,
                output_id,
                hidden,
                CaptureCursor::Hidden,
                Some((10, 0, 1, 1)),
                false,
            ),
            Err(CaptureQueueError::EmptyRegion)
        );
        let hidden_job = submit_output_capture(
            &mut state,
            &mut dispatcher,
            output_id,
            hidden,
            CaptureCursor::Hidden,
            None,
            true,
        )
        .unwrap();
        let painted_job = submit_output_capture(
            &mut state,
            &mut dispatcher,
            output_id,
            painted,
            CaptureCursor::Painted,
            None,
            true,
        )
        .unwrap();
        assert!(output_capture_pending(&state, output_id));
        let bytes = vec![0x11; 32];
        apply_rendered_output(
            &mut state.capture,
            &state.objects,
            output_id,
            4,
            2,
            crate::state::FractionalScale::ONE,
            0,
            &[CapturePixelRect { x: 1, y: 0, width: 2, height: 1 }],
            vec![
                RenderedOutputCopy {
                    job_id: hidden_job,
                    bytes: bytes.clone(),
                    stride: 16,
                    read_ok: true,
                },
                RenderedOutputCopy {
                    job_id: painted_job,
                    bytes: bytes.clone(),
                    stride: 16,
                    read_ok: true,
                },
            ],
            CaptureTimestamp { sec: 5, nsec: 7 },
        );
        let hidden_sample = capture_sample(&state, hidden_job).unwrap();
        assert_eq!(hidden_sample.flags, 0);
        assert_eq!(hidden_sample.tv_sec_lo, 5);
        assert_eq!(hidden_sample.tv_nsec, 7);
        assert_eq!(
            hidden_sample.damage,
            vec![CapturePixelRect { x: 0, y: 0, width: 4, height: 2 }]
        );
        assert_eq!(
            capture_sample(&state, painted_job).unwrap().damage,
            vec![CapturePixelRect { x: 0, y: 0, width: 4, height: 2 }]
        );
        assert_eq!(
            hidden
                .rref(&state)
                .content()
                .begin_capture_write(4, 2)
                .unwrap()
                .as_slice()[..4],
            [0x11, 0x11, 0x11, 0x11]
        );
        let again = shm_capture_buffer(
            &mut client,
            &mut state,
            73,
            4,
            2,
            16,
            vec![0; 32],
            crate::drm::ARGB8888,
        );
        let later = submit_output_capture(
            &mut state,
            &mut dispatcher,
            output_id,
            again,
            CaptureCursor::Hidden,
            None,
            true,
        )
        .unwrap();
        apply_rendered_output(
            &mut state.capture,
            &state.objects,
            output_id,
            4,
            2,
            crate::state::FractionalScale::ONE,
            0,
            &[CapturePixelRect { x: 1, y: 0, width: 2, height: 1 }],
            vec![RenderedOutputCopy { job_id: later, bytes, stride: 16, read_ok: true }],
            CaptureTimestamp { sec: 6, nsec: 0 },
        );
        assert_eq!(
            capture_sample(&state, later).unwrap().damage,
            vec![CapturePixelRect { x: 1, y: 0, width: 2, height: 1 }]
        );
        assert!(!output_capture_pending(&state, output_id));
    }

    fn mapped_window(
        client: &mut crate::clients::Client,
        state: &mut State,
        dispatcher: &mut crate::runner::Dispatcher,
    ) -> (Resolved<crate::protocol_generated::WlSurfaceId>, ToplevelKey) {
        let surface = client
            .insert_object(
                state,
                crate::wayland_objects::wl_surface::WlSurface::new(
                    crate::protocol_generated::WlSurfaceId::from(80),
                    client.client_id(),
                    6,
                ),
            )
            .0;
        state.register_root_surface(surface);
        surface
            .ref_mut(state)
            .test_map(crate::state::ObjectId::from(1usize), 10, 20, 30, 40);
        let child = client
            .insert_object(
                state,
                crate::wayland_objects::wl_surface::WlSurface::new(
                    crate::protocol_generated::WlSurfaceId::from(83),
                    client.client_id(),
                    6,
                ),
            )
            .0;
        child
            .ref_mut(state)
            .test_map(crate::state::ObjectId::from(2usize), 0, 0, 10, 4);
        child
            .ref_mut(state)
            .test_mark_subsurface_at(surface, (28, 0));
        surface.ref_mut(state).test_push_current_child(child);
        let xdg_surface = client
            .insert_object(
                state,
                crate::wayland_objects::xdg_surface::XdgSurface::new(
                    crate::protocol_generated::XdgSurfaceId::from(81),
                    Resolved::new(
                        client.client_id(),
                        crate::protocol_generated::XdgWmBaseId::from(1u32),
                        crate::state::ObjectId::from(1usize),
                    ),
                    surface,
                    7,
                ),
            )
            .0;
        surface.ref_mut(state).set_xdg_surface_impl(xdg_surface);
        let window = state.allocate_window_id();
        let toplevel = client
            .insert_object(
                state,
                crate::wayland_objects::xdg_toplevel::XdgToplevel::new(
                    crate::protocol_generated::XdgToplevelId::from(82),
                    xdg_surface,
                    7,
                    window,
                ),
            )
            .0;
        state.insert_window(window, surface, toplevel.object_id());
        toplevel.ref_mut(state).bind_object_id(toplevel.object_id());
        toplevel.ref_mut(state).test_set_identity("Terminal", "app");
        ExtForeignToplevelListV1::attach(
            client,
            state,
            dispatcher,
            ExtForeignToplevelListV1Id::from(84),
        );
        map_window(state, dispatcher, window);
        let key = state.capture.by_window[&window];
        (surface, key)
    }

    #[test]
    fn a_recreated_toplevel_gets_a_new_handle() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let (surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        let handle = state.capture.handles_for(key)[0];
        let first = handle.rref(&state).identifier().to_string();
        let window = window_for_key(&state, key);
        unmap_window(&mut state, &mut dispatcher, window);
        state.destroy_window(window);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert!(handle.rref(&state).is_closed());

        let xdg_surface = surface
            .ref_mut(&mut state)
            .xdg_surface()
            .expect("xdg surface");
        let replacement = state.allocate_window_id();
        let toplevel = client
            .insert_object(
                &mut state,
                crate::wayland_objects::xdg_toplevel::XdgToplevel::new(
                    crate::protocol_generated::XdgToplevelId::from(90),
                    xdg_surface,
                    7,
                    replacement,
                ),
            )
            .0;
        state.insert_window(replacement, surface, toplevel.object_id());
        toplevel
            .ref_mut(&mut state)
            .test_set_identity("Again", "app");
        map_window(&mut state, &mut dispatcher, replacement);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        let again = state.capture.by_window[&replacement];
        assert_ne!(again, key);
        assert_eq!(state.capture.handles_for(again)[0].rref(&state).title(), "Again");
        assert_ne!(
            state.capture.handles_for(again)[0]
                .rref(&state)
                .identifier(),
            first
        );
    }

    fn window_for_key(state: &State, key: ToplevelKey) -> WindowId {
        super::window_for_toplevel_key(state, key).expect("mapped window")
    }

    fn resolved_toplevel(
        state: &State,
        window: WindowId,
    ) -> Resolved<crate::protocol_generated::XdgToplevelId> {
        use crate::object::WaylandObject;
        let role = state.window_role_object(window).expect("role");
        let wayland_id = state
            .objects
            .try_ref_object::<crate::wayland_objects::xdg_toplevel::XdgToplevel>(role)
            .expect("xdg toplevel role object")
            .wayland_id();
        let client_id = state.window_root_surface(window).expect("root").client_id();
        Resolved::new(
            client_id,
            crate::protocol_generated::XdgToplevelId::from(u32::from(wayland_id)),
            role,
        )
    }

    #[test]
    fn a_toplevel_capture_uses_the_rendered_tree_without_consuming_it() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let (surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
        assert_eq!(
            toplevel_rendered_bounds(&state, key),
            crate::region::RectI::new(10, 20, 38, 40)
        );
        surface
            .ref_mut(&mut state)
            .test_push_frame_callback_and_feedback();
        let damage_before = surface.rref(&state).render_state().unwrap().damage.clone();
        let _ = peek_toplevel_snapshots(&state, key);
        assert_eq!(surface.rref(&state).test_frame_callback_count(), 1);
        assert_eq!(surface.rref(&state).test_presentation_feedback_count(), 1);
        assert_eq!(surface.rref(&state).render_state().unwrap().damage, damage_before);

        let too_small = shm_capture_buffer(
            &mut client,
            &mut state,
            85,
            2,
            2,
            8,
            vec![0; 16],
            crate::drm::ARGB8888,
        );
        assert!(matches!(
            submit_toplevel_capture(
                &mut state,
                &mut dispatcher,
                key,
                too_small,
                CaptureCursor::Hidden,
                true,
            ),
            Err(CaptureQueueError::Buffer(_))
        ));
        let hidden = shm_capture_buffer(
            &mut client,
            &mut state,
            86,
            38,
            40,
            152,
            vec![0xAB; 6080],
            crate::drm::ARGB8888,
        );
        let painted = shm_capture_buffer(
            &mut client,
            &mut state,
            87,
            38,
            40,
            152,
            vec![0xCD; 6080],
            crate::drm::ARGB8888,
        );
        let hidden_job = submit_toplevel_capture(
            &mut state,
            &mut dispatcher,
            key,
            hidden,
            CaptureCursor::Hidden,
            true,
        )
        .unwrap();
        let painted_job = submit_toplevel_capture(
            &mut state,
            &mut dispatcher,
            key,
            painted,
            CaptureCursor::Painted,
            true,
        )
        .unwrap();
        let bytes = vec![0x11; 6080];
        apply_rendered_toplevel(
            &mut state.capture,
            &state.objects,
            key,
            38,
            40,
            &[CapturePixelRect { x: 1, y: 0, width: 2, height: 1 }],
            RenderedOutputCopy {
                job_id: hidden_job,
                bytes: bytes.clone(),
                stride: 152,
                read_ok: true,
            },
            CaptureTimestamp { sec: 9, nsec: 3 },
        );
        apply_rendered_toplevel(
            &mut state.capture,
            &state.objects,
            key,
            38,
            40,
            &[CapturePixelRect { x: 1, y: 0, width: 2, height: 1 }],
            RenderedOutputCopy { job_id: painted_job, bytes, stride: 152, read_ok: true },
            CaptureTimestamp { sec: 9, nsec: 3 },
        );
        assert_eq!(capture_sample(&state, hidden_job).unwrap().flags, 0);
        assert_eq!(
            capture_sample(&state, hidden_job).unwrap().damage,
            vec![CapturePixelRect { x: 0, y: 0, width: 38, height: 40 }]
        );
        assert_eq!(
            capture_sample(&state, painted_job).unwrap().damage,
            vec![CapturePixelRect { x: 0, y: 0, width: 38, height: 40 }]
        );
        let again = shm_capture_buffer(
            &mut client,
            &mut state,
            88,
            38,
            40,
            152,
            vec![0; 6080],
            crate::drm::ARGB8888,
        );
        let later = submit_toplevel_capture(
            &mut state,
            &mut dispatcher,
            key,
            again,
            CaptureCursor::Hidden,
            true,
        )
        .unwrap();
        apply_rendered_toplevel(
            &mut state.capture,
            &state.objects,
            key,
            38,
            40,
            &[CapturePixelRect { x: 4, y: 5, width: 6, height: 7 }],
            RenderedOutputCopy {
                job_id: later,
                bytes: vec![0x22; 6080],
                stride: 152,
                read_ok: true,
            },
            CaptureTimestamp { sec: 10, nsec: 0 },
        );
        assert_eq!(
            capture_sample(&state, later).unwrap().damage,
            vec![CapturePixelRect { x: 4, y: 5, width: 6, height: 7 }]
        );
        assert_eq!(
            hidden
                .rref(&state)
                .content()
                .begin_capture_write(38, 40)
                .unwrap()
                .as_slice()[..4],
            [0x11, 0x11, 0x11, 0x11]
        );
    }

    #[test]
    fn a_protected_session_stops_toplevel_capture_and_keeps_the_handle() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let (_surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        let handle = state.capture.handles_for(key)[0];
        let buffer = shm_capture_buffer(
            &mut client,
            &mut state,
            89,
            38,
            40,
            152,
            vec![0; 6080],
            crate::drm::ARGB8888,
        );
        let job = submit_toplevel_capture(
            &mut state,
            &mut dispatcher,
            key,
            buffer,
            CaptureCursor::Hidden,
            false,
        )
        .unwrap();
        let session = client
            .insert_object(
                &mut state,
                ExtImageCopyCaptureSessionV1::new(
                    ExtImageCopyCaptureSessionV1Id::from(90),
                    CaptureTarget::Toplevel(key),
                    false,
                    None,
                ),
            )
            .0;
        state
            .capture
            .track_session(session, CaptureTarget::Toplevel(key), None);
        let lock = client
            .insert_object(
                &mut state,
                crate::wayland_objects::ext_session_lock_v1::ExtSessionLockV1::new(
                    crate::protocol_generated::ExtSessionLockV1Id::from(91),
                    client.client_id(),
                ),
            )
            .0;
        state.session_lock.install(
            client.client_id(),
            lock,
            false,
            crate::session_lock::PreLockFocus::default(),
            [],
        );
        stop_protected_toplevel_captures(&mut state, &mut dispatcher);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert_eq!(fail_capture(&mut state, job), CaptureFinish::AlreadyFinished);
        assert!(session.rref(&state).is_stopped());
        assert!(!handle.rref(&state).is_closed());
        assert_eq!(
            submit_toplevel_capture(
                &mut state,
                &mut dispatcher,
                key,
                buffer,
                CaptureCursor::Hidden,
                false,
            ),
            Err(CaptureQueueError::Protected)
        );
    }

    #[test]
    fn shell_output_and_parent_updates_stay_on_the_record() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let (surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
        let window = window_for_key(&state, key);
        note_window_state(&mut state, &mut dispatcher, window, true, false);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert!(state.capture.toplevels[&key].maximized);
        assert!(!state.capture.toplevels[&key].fullscreen);
        assert!(!state.capture.toplevels[&key].closed);
        assert_eq!(state.capture.toplevels[&key].title, "Terminal");
        note_window_state(&mut state, &mut dispatcher, window, false, true);
        assert!(!state.capture.toplevels[&key].maximized);
        assert!(state.capture.toplevels[&key].fullscreen);

        apply_activated(&mut state, &mut dispatcher, &[key]);
        assert!(state.capture.toplevels[&key].activated);
        apply_activated(&mut state, &mut dispatcher, &[]);
        assert!(!state.capture.toplevels[&key].activated);

        let parent = announce_toplevel(&mut state, &mut dispatcher, "Parent", "parent");
        let child = announce_toplevel(&mut state, &mut dispatcher, "Child", "child");
        note_parent(&mut state, &mut dispatcher, child, Some(parent));
        assert_eq!(state.capture.toplevels[&child].parent, Some(parent));
        close_toplevel(&mut state, &mut dispatcher, parent);
        assert_eq!(state.capture.toplevels[&child].parent, None);
        assert!(!state.capture.toplevels[&child].closed);

        let output = insert_output(&mut client, &mut state);
        surface
            .ref_mut(&mut state)
            .update_output_membership(vec![output]);
        sync_toplevel_outputs(&mut state, &mut dispatcher, window);
        assert_eq!(
            state.capture.toplevels[&key].outputs,
            std::collections::BTreeSet::from([output])
        );
        surface
            .ref_mut(&mut state)
            .update_output_membership(Vec::new());
        sync_toplevel_outputs(&mut state, &mut dispatcher, window);
        assert!(state.capture.toplevels[&key].outputs.is_empty());
        assert!(!state.capture.handles_for(key).is_empty());
    }

    #[test]
    fn wlr_manager_sends_the_initial_burst_from_the_current_record() {
        use crate::{
            protocol_generated::ZwlrForeignToplevelManagerV1Id,
            wayland_objects::zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1,
        };

        let (mut client, mut dispatcher, mut state) = client_state();
        let (surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
        let window = window_for_key(&state, key);
        note_window_state(&mut state, &mut dispatcher, window, true, false);
        let parent = announce_toplevel(&mut state, &mut dispatcher, "Parent", "parent");
        note_parent(&mut state, &mut dispatcher, key, Some(parent));
        let output = insert_output(&mut client, &mut state);
        surface
            .ref_mut(&mut state)
            .update_output_membership(vec![output]);
        sync_toplevel_outputs(&mut state, &mut dispatcher, window);
        ZwlrForeignToplevelManagerV1::attach(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrForeignToplevelManagerV1Id::from(90),
            3,
        );
        test_deliver(&mut client, &mut state, &mut dispatcher);

        assert!(test_sent(&dispatcher, 90, 0));
        let handle = state
            .capture
            .wlr_handles
            .iter()
            .find(|slot| slot.key == key)
            .expect("wlr handle")
            .handle;
        let handle_id: u32 = handle.wayland_id().into();
        let parent_id: u32 = state
            .capture
            .wlr_handles
            .iter()
            .find(|slot| slot.key == parent)
            .expect("parent handle")
            .handle
            .wayland_id()
            .into();
        assert_eq!(test_sent_opcodes(&dispatcher, handle_id), vec![0, 1, 2, 4, 7, 5]);
        assert!(test_sent_arg(&dispatcher, handle_id, 2, OUTPUT_OBJECT));
        assert!(test_sent_arg(&dispatcher, handle_id, 7, parent_id));
        assert_eq!(ZwlrForeignToplevelHandleV1::state_values(3, false, true, false), vec![0]);
        assert_eq!(ZwlrForeignToplevelHandleV1::state_values(1, true, true, true), vec![0, 2]);
        assert_eq!(ZwlrForeignToplevelHandleV1::state_values(3, true, true, true), vec![0, 2, 3]);
        let ext_id: u32 = state.capture.handles_for(key)[0].wayland_id().into();
        assert_ne!(ext_id, handle_id);

        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            handle.wayland_id(),
            test_request(handle_id, 0, 0),
        );
        assert!(!test_closed(&dispatcher, &client));

        close_toplevel(&mut state, &mut dispatcher, key);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert_eq!(test_sent_opcodes(&dispatcher, handle_id), vec![0, 1, 2, 4, 7, 5, 6]);
        assert!(state
            .capture
            .wlr_handles
            .iter()
            .any(|slot| slot.key == key && slot.closed));
    }

    #[test]
    fn wlr_version_one_omits_parent_and_stop_destroys_the_manager() {
        use crate::{
            protocol_generated::ZwlrForeignToplevelManagerV1Id,
            wayland_objects::zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1,
        };

        let (mut client, mut dispatcher, mut state) = client_state();
        let (_surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
        ZwlrForeignToplevelManagerV1::attach(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrForeignToplevelManagerV1Id::from(90),
            1,
        );
        test_deliver(&mut client, &mut state, &mut dispatcher);
        let handle = state
            .capture
            .wlr_handles
            .iter()
            .find(|slot| slot.key == key)
            .expect("wlr handle")
            .handle;
        let handle_id: u32 = handle.wayland_id().into();
        assert!(!test_sent(&dispatcher, handle_id, 7));

        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            handle.wayland_id(),
            test_request(handle_id, 7, 0),
        );
        assert!(state.capture.wlr_handles.iter().all(|slot| slot.key != key));
        let manager = client
            .resolve(ZwlrForeignToplevelManagerV1Id::from(90), &state)
            .expect("manager");
        sync_wlr_manager(&mut state, &mut dispatcher, manager);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert!(state.capture.wlr_handles.iter().all(|slot| slot.key != key));

        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrForeignToplevelManagerV1Id::from(90),
            test_request(90, 0, 0),
        );
        assert!(test_sent(&dispatcher, 90, 1));
        assert!(client
            .resolve(ZwlrForeignToplevelManagerV1Id::from(90), &state)
            .is_none());
    }

    #[test]
    fn wlr_output_enter_is_replayed_when_the_client_binds_wl_output() {
        use crate::{
            protocol_generated::ZwlrForeignToplevelManagerV1Id,
            wayland_objects::zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1,
        };

        let (mut client, mut dispatcher, mut state) = client_state();
        let (surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
        let window = window_for_key(&state, key);
        let output = state.insert_output(test_output_drm1(0, 0, 640, 480));
        surface
            .ref_mut(&mut state)
            .update_output_membership(vec![output]);
        sync_toplevel_outputs(&mut state, &mut dispatcher, window);
        ZwlrForeignToplevelManagerV1::attach(
            &mut client,
            &mut state,
            &mut dispatcher,
            ZwlrForeignToplevelManagerV1Id::from(90),
            3,
        );
        test_deliver(&mut client, &mut state, &mut dispatcher);
        let handle = state
            .capture
            .wlr_handles
            .iter()
            .find(|slot| slot.key == key)
            .expect("wlr handle")
            .handle;
        let handle_id: u32 = handle.wayland_id().into();
        assert!(!test_sent(&dispatcher, handle_id, 2));

        client.insert_object(&mut state, WlOutput::new(WlOutputId::from(OUTPUT_OBJECT), output, 4));
        let wl_output = client
            .resolve(WlOutputId::from(OUTPUT_OBJECT), &state)
            .expect("wl_output");
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            replay_wlr_toplevel_output(&client, &state, &mut client_dispatcher, output, wl_output);
        }
        let opcodes = test_sent_opcodes(&dispatcher, handle_id);
        assert_eq!(&opcodes[opcodes.len() - 2..], &[2, 5]);
        assert!(test_sent_arg(&dispatcher, handle_id, 2, OUTPUT_OBJECT));
    }

    #[test]
    fn wlr_updates_in_one_delivery_share_one_done() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let (key, handle_id) = {
            let (key, handle, handle_id) =
                attached_wlr_handle(&mut client, &mut state, &mut dispatcher);
            let _ = handle;
            (key, handle_id)
        };
        let window = window_for_key(&state, key);
        let before = test_sent_opcodes(&dispatcher, handle_id);
        retitle_window(&mut state, &mut dispatcher, window, "Renamed".to_string());
        note_window_state(&mut state, &mut dispatcher, window, true, false);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        let after = test_sent_opcodes(&dispatcher, handle_id);
        assert_eq!(&after[before.len()..], &[0, 4, 5]);
    }

    fn attached_wlr_handle(
        client: &mut crate::clients::Client,
        state: &mut State,
        dispatcher: &mut crate::runner::Dispatcher,
    ) -> (ToplevelKey, Resolved<ZwlrForeignToplevelHandleV1Id>, u32) {
        use crate::{
            protocol_generated::ZwlrForeignToplevelManagerV1Id,
            wayland_objects::zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1,
        };
        let (_surface, key) = mapped_window(client, state, dispatcher);
        ZwlrForeignToplevelManagerV1::attach(
            client,
            state,
            dispatcher,
            ZwlrForeignToplevelManagerV1Id::from(90),
            3,
        );
        test_deliver(client, state, dispatcher);
        let handle = state
            .capture
            .wlr_handles
            .iter()
            .find(|slot| slot.key == key)
            .expect("wlr handle")
            .handle;
        let handle_id: u32 = handle.wayland_id().into();
        (key, handle, handle_id)
    }

    #[test]
    fn wlr_handle_requests_focus_close_and_fullscreen() {
        use crate::{protocol_generated::WlSeatId, wayland_objects::wl_seat::WlSeat};
        let (mut client, mut dispatcher, mut state) = client_state();
        let (key, handle, handle_id) =
            attached_wlr_handle(&mut client, &mut state, &mut dispatcher);
        let toplevel = resolved_toplevel(&state, window_for_key(&state, key));
        client.insert_object(&mut state, WlSeat::new(WlSeatId::from(91)));

        let mut activate = test_request(handle_id, 4, 1);
        activate.id(WlSeatId::from(91));
        test_dispatch(&mut client, &mut state, &mut dispatcher, handle.wayland_id(), activate);
        assert_eq!(
            state
                .seats
                .seat0
                .keyboard_focus
                .map(|focus| u32::from(focus.surface.wayland_id())),
            Some(80)
        );
        assert!(!toplevel.rref(&state).is_maximized());

        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            handle.wayland_id(),
            test_request(handle_id, 0, 0),
        );
        assert!(!toplevel.rref(&state).is_maximized());

        let mut fullscreen = test_request(handle_id, 8, 1);
        fullscreen.id(0u32);
        test_dispatch(&mut client, &mut state, &mut dispatcher, handle.wayland_id(), fullscreen);
        assert!(toplevel.rref(&state).is_fullscreen());
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            handle.wayland_id(),
            test_request(handle_id, 9, 0),
        );
        assert!(!toplevel.rref(&state).is_fullscreen());

        let mut rectangle = test_request(handle_id, 6, 5);
        rectangle.id(crate::protocol_generated::WlSurfaceId::from(80));
        rectangle.int(1);
        rectangle.int(2);
        rectangle.int(0);
        rectangle.int(0);
        test_dispatch(&mut client, &mut state, &mut dispatcher, handle.wayland_id(), rectangle);
        assert!(!test_closed(&dispatcher, &client));

        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            handle.wayland_id(),
            test_request(handle_id, 5, 0),
        );
        assert!(dispatcher.test_has_queued_action::<ClientAction>(|action| {
            matches!(action, ClientAction::RequestToplevelClose { .. })
        }));
    }

    #[test]
    fn wlr_set_rectangle_rejects_a_negative_size() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let (_key, handle, handle_id) =
            attached_wlr_handle(&mut client, &mut state, &mut dispatcher);
        let mut rectangle = test_request(handle_id, 6, 5);
        rectangle.id(crate::protocol_generated::WlSurfaceId::from(80));
        rectangle.int(0);
        rectangle.int(0);
        rectangle.int(-1);
        rectangle.int(4);
        test_dispatch(&mut client, &mut state, &mut dispatcher, handle.wayland_id(), rectangle);
        assert!(test_closed(&dispatcher, &client));
    }

    #[test]
    fn wlr_closed_handle_ignores_close() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let (key, handle, handle_id) =
            attached_wlr_handle(&mut client, &mut state, &mut dispatcher);
        close_toplevel(&mut state, &mut dispatcher, key);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            handle.wayland_id(),
            test_request(handle_id, 5, 0),
        );
        assert!(!dispatcher.test_has_queued_action::<ClientAction>(|action| {
            matches!(action, ClientAction::RequestToplevelClose { .. })
        }));
    }

    #[test]
    fn a_removed_seat_has_no_cursor_snapshot() {
        let mut state = state_for_tests();
        let scale = crate::state::FractionalScale::from_v120(120);
        assert!(cursor_snapshot_for_seat(&mut state, SeatId::TOMBSTONE, scale).is_none());
        assert!(state.seats.tombstone_is_pristine());
    }

    #[test]
    fn complete_offscreen_toplevel_frame_callbacks_completes_only_inactive_workspace() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let backend = crate::state::BackendOutputRef::new(DrmId::from(0usize));
        let output = state.insert_output(crate::test_support::test_output_with_crtc_name(
            backend, 1, 0, 0, 200, 100,
        ));
        let group = state.workspace_group_for_output(output).unwrap();
        let ws1 = state.active_workspace_for_output(output).unwrap();
        let ws2 = state.create_workspace(Some(group), None);
        let (surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
        let _ = state.assign_root_surface_to_workspace(surface, ws1);

        // Active workspace: must leave pending frame callbacks for the normal output VBlank.
        surface
            .ref_mut(&mut state)
            .test_push_frame_callback_and_feedback();
        let mut dispatcher = Dispatcher::default();
        complete_offscreen_toplevel_frame_callbacks(&mut state, key, 1234, &mut dispatcher);
        assert_eq!(surface.rref(&state).test_frame_callback_count(), 1);
        assert!(!dispatcher.test_has_queued_action::<ClientAction>(|action| {
            matches!(action, ClientAction::CompleteFrameCallbacks { .. })
        }));

        // Move window to inactive workspace ws2: must drain and dispatch CompleteFrameCallbacks.
        let _ = state.assign_root_surface_to_workspace(surface, ws2);
        complete_offscreen_toplevel_frame_callbacks(&mut state, key, 5678, &mut dispatcher);
        assert_eq!(surface.rref(&state).test_frame_callback_count(), 0);
        assert!(dispatcher.test_has_queued_action::<ClientAction>(|action| {
            matches!(
                action,
                ClientAction::CompleteFrameCallbacks { callbacks, time_msec: 5678 }
                    if callbacks.len() == 1
            )
        }));
    }

    #[test]
    fn gated_toplevel_capture_parks_without_damage_and_wakes_on_surface_commit() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let output_id = insert_output(&mut client, &mut state);
        let (surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
        surface
            .ref_mut(&mut state)
            .update_output_membership(vec![output_id]);
        let buffer = shm_capture_buffer(
            &mut client,
            &mut state,
            89,
            38,
            40,
            152,
            vec![0; 6080],
            crate::drm::ARGB8888,
        );
        let session = client
            .insert_object(
                &mut state,
                ExtImageCopyCaptureSessionV1::new(
                    ExtImageCopyCaptureSessionV1Id::from(90),
                    CaptureTarget::Toplevel(key),
                    false,
                    None,
                ),
            )
            .0;
        let frame = client
            .insert_object(
                &mut state,
                ExtImageCopyCaptureFrameV1::new(ExtImageCopyCaptureFrameV1Id::from(91), session),
            )
            .0;
        state
            .capture
            .track_ext_frame(frame, CaptureTarget::Toplevel(key), None);

        let gen_before = toplevel_generation(&state.capture, key);
        let job = submit_toplevel_capture_gated(
            &mut state,
            &mut dispatcher,
            key,
            buffer,
            CaptureCursor::Hidden,
            true,
            true,
        )
        .unwrap();
        state.capture.bind_ext_frame_job(frame.wayland_id(), job);

        assert_eq!(state.capture.jobs[&job].status, CaptureJobStatus::WaitingForDamage);
        assert!(!toplevel_sample_pending(&state.capture, output_id));
        assert_eq!(state.capture.jobs[&job].captured_generation, None);

        publish_ext_frames(&mut state, &mut dispatcher);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert!(!test_sent(&dispatcher, 91, 3));
        assert!(!test_sent(&dispatcher, 91, 4));
        assert!(state.capture.jobs.contains_key(&job));

        note_surface_commit(&mut state, surface, &mut dispatcher);
        assert_eq!(toplevel_generation(&state.capture, key), gen_before + 1);
        assert_eq!(state.capture.jobs[&job].status, CaptureJobStatus::Queued);
        assert_eq!(state.capture.jobs[&job].captured_generation, Some(gen_before + 1));
        assert!(toplevel_sample_pending(&state.capture, output_id));
    }

    #[test]
    fn gated_toplevel_capture_fails_when_window_closes_or_session_locks() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let (_surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
        let buffer1 = shm_capture_buffer(
            &mut client,
            &mut state,
            89,
            38,
            40,
            152,
            vec![0; 6080],
            crate::drm::ARGB8888,
        );
        let job1 = submit_toplevel_capture_gated(
            &mut state,
            &mut dispatcher,
            key,
            buffer1,
            CaptureCursor::Hidden,
            true,
            true,
        )
        .unwrap();
        assert_eq!(state.capture.jobs[&job1].status, CaptureJobStatus::WaitingForDamage);
        fail_queued_jobs(&mut state, CaptureTarget::Toplevel(key));
        assert_eq!(state.capture.jobs[&job1].status, CaptureJobStatus::Failed);

        let buffer2 = shm_capture_buffer(
            &mut client,
            &mut state,
            90,
            38,
            40,
            152,
            vec![0; 6080],
            crate::drm::ARGB8888,
        );
        let job2 = submit_toplevel_capture_gated(
            &mut state,
            &mut dispatcher,
            key,
            buffer2,
            CaptureCursor::Hidden,
            true,
            true,
        )
        .unwrap();
        assert_eq!(state.capture.jobs[&job2].status, CaptureJobStatus::WaitingForDamage);
        let lock = client
            .insert_object(
                &mut state,
                crate::wayland_objects::ext_session_lock_v1::ExtSessionLockV1::new(
                    crate::protocol_generated::ExtSessionLockV1Id::from(91),
                    client.client_id(),
                ),
            )
            .0;
        state.session_lock.install(
            client.client_id(),
            lock,
            false,
            crate::session_lock::PreLockFocus::default(),
            [],
        );
        stop_protected_toplevel_captures(&mut state, &mut dispatcher);
        assert_eq!(state.capture.jobs[&job2].status, CaptureJobStatus::Failed);
    }

    #[test]
    fn forget_ext_frame_removes_waiting_for_damage_job() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let (_surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
        let buffer = shm_capture_buffer(
            &mut client,
            &mut state,
            89,
            38,
            40,
            152,
            vec![0; 6080],
            crate::drm::ARGB8888,
        );
        let session = client
            .insert_object(
                &mut state,
                ExtImageCopyCaptureSessionV1::new(
                    ExtImageCopyCaptureSessionV1Id::from(90),
                    CaptureTarget::Toplevel(key),
                    false,
                    None,
                ),
            )
            .0;
        let frame = client
            .insert_object(
                &mut state,
                ExtImageCopyCaptureFrameV1::new(ExtImageCopyCaptureFrameV1Id::from(91), session),
            )
            .0;
        state
            .capture
            .track_ext_frame(frame, CaptureTarget::Toplevel(key), None);
        let job = submit_toplevel_capture_gated(
            &mut state,
            &mut dispatcher,
            key,
            buffer,
            CaptureCursor::Hidden,
            true,
            true,
        )
        .unwrap();
        state.capture.bind_ext_frame_job(frame.wayland_id(), job);
        assert!(state.capture.jobs.contains_key(&job));

        state.capture.forget_ext_frame(frame);
        assert!(!state.capture.jobs.contains_key(&job));

        // Buffer is no longer BufferBusy after forgetting the parked frame.
        let job2 = submit_toplevel_capture_gated(
            &mut state,
            &mut dispatcher,
            key,
            buffer,
            CaptureCursor::Hidden,
            true,
            false,
        );
        assert!(job2.is_ok());
    }

    #[test]
    fn ext_frame_damage_gating_lifecycle_and_resize_resends_constraints() {
        let (mut client, mut dispatcher, mut state) = client_state();
        let (surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        let handle = state.capture.handles_for(key)[0];
        client.insert_object(
            &mut state,
            ExtForeignToplevelImageCaptureSourceManagerV1::new(
                ExtForeignToplevelImageCaptureSourceManagerV1Id::from(51),
            ),
        );
        let mut source_req = test_request(51, 0, 2);
        source_req.id(ExtImageCaptureSourceV1Id::from(52));
        source_req.id(handle.wayland_id());
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtForeignToplevelImageCaptureSourceManagerV1Id::from(51),
            source_req,
        );
        client.insert_object(
            &mut state,
            ExtImageCopyCaptureManagerV1::new(ExtImageCopyCaptureManagerV1Id::from(53)),
        );
        let session_id = ExtImageCopyCaptureSessionV1Id::from(54);
        let mut sess_req = test_request(53, 0, 3);
        sess_req.id(session_id);
        sess_req.id(ExtImageCaptureSourceV1Id::from(52));
        sess_req.uint(0);
        test_dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtImageCopyCaptureManagerV1Id::from(53),
            sess_req,
        );
        let session = client.resolve(session_id, &state).unwrap();
        let buffer = shm_capture_buffer(
            &mut client,
            &mut state,
            89,
            38,
            40,
            152,
            vec![0; 6080],
            crate::drm::ARGB8888,
        );

        // Frame 1 (no damage_buffer, but last_captured_generation is None -> immediate Queued).
        let f1_id = ExtImageCopyCaptureFrameV1Id::from(55);
        let mut f1_create = test_request(54, 0, 1);
        f1_create.id(f1_id);
        test_dispatch(&mut client, &mut state, &mut dispatcher, session_id, f1_create);
        let f1_attach = with_id(test_request(55, 1, 1), buffer.wayland_id());
        test_dispatch(&mut client, &mut state, &mut dispatcher, f1_id, f1_attach);
        test_dispatch(&mut client, &mut state, &mut dispatcher, f1_id, test_request(55, 3, 0));

        let job1 = state
            .capture
            .jobs
            .iter()
            .find(|(_, j)| j.status == CaptureJobStatus::Queued)
            .map(|(id, _)| *id)
            .expect("frame 1 queued");
        let expected_gen1 = toplevel_generation(&state.capture, key);
        assert_eq!(state.capture.jobs[&job1].captured_generation, Some(expected_gen1));

        apply_rendered_toplevel(
            &mut state.capture,
            &state.objects,
            key,
            38,
            40,
            &[],
            RenderedOutputCopy {
                job_id: job1,
                bytes: vec![0x11; 6080],
                stride: 152,
                read_ok: true,
            },
            CaptureTimestamp { sec: 1, nsec: 0 },
        );
        publish_ext_frames(&mut state, &mut dispatcher);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert!(test_sent(&dispatcher, 55, 3));
        assert_eq!(session.rref(&state).last_captured_generation(), Some(expected_gen1));
        test_dispatch(&mut client, &mut state, &mut dispatcher, f1_id, test_request(55, 0, 0));

        // Frame 2 without damage_buffer -> parks in WaitingForDamage, then wakes on commit.
        let f2_id = ExtImageCopyCaptureFrameV1Id::from(56);
        let mut f2_create = test_request(54, 0, 1);
        f2_create.id(f2_id);
        test_dispatch(&mut client, &mut state, &mut dispatcher, session_id, f2_create);
        let f2_attach = with_id(test_request(56, 1, 1), buffer.wayland_id());
        test_dispatch(&mut client, &mut state, &mut dispatcher, f2_id, f2_attach);
        test_dispatch(&mut client, &mut state, &mut dispatcher, f2_id, test_request(56, 3, 0));

        let job2 = state
            .capture
            .jobs
            .iter()
            .find(|(_, j)| j.status == CaptureJobStatus::WaitingForDamage)
            .map(|(id, _)| *id)
            .expect("frame 2 parked in WaitingForDamage");

        note_surface_commit(&mut state, surface, &mut dispatcher);
        assert_eq!(state.capture.jobs[&job2].status, CaptureJobStatus::Queued);
        let expected_gen2 = toplevel_generation(&state.capture, key);
        assert_eq!(expected_gen2, expected_gen1 + 1);
        assert_eq!(state.capture.jobs[&job2].captured_generation, Some(expected_gen2));

        apply_rendered_toplevel(
            &mut state.capture,
            &state.objects,
            key,
            38,
            40,
            &[],
            RenderedOutputCopy {
                job_id: job2,
                bytes: vec![0x22; 6080],
                stride: 152,
                read_ok: true,
            },
            CaptureTimestamp { sec: 2, nsec: 0 },
        );
        publish_ext_frames(&mut state, &mut dispatcher);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert!(test_sent(&dispatcher, 56, 3));
        assert_eq!(session.rref(&state).last_captured_generation(), Some(expected_gen2));
        test_dispatch(&mut client, &mut state, &mut dispatcher, f2_id, test_request(56, 0, 0));

        // Frame 3 *with* damage_buffer -> does not park even though generation has not changed.
        let f3_id = ExtImageCopyCaptureFrameV1Id::from(57);
        let mut f3_create = test_request(54, 0, 1);
        f3_create.id(f3_id);
        test_dispatch(&mut client, &mut state, &mut dispatcher, session_id, f3_create);
        let f3_attach = with_id(test_request(57, 1, 1), buffer.wayland_id());
        test_dispatch(&mut client, &mut state, &mut dispatcher, f3_id, f3_attach);
        let mut f3_damage = test_request(57, 2, 4);
        f3_damage.int(0);
        f3_damage.int(0);
        f3_damage.int(38);
        f3_damage.int(40);
        test_dispatch(&mut client, &mut state, &mut dispatcher, f3_id, f3_damage);
        test_dispatch(&mut client, &mut state, &mut dispatcher, f3_id, test_request(57, 3, 0));

        let job3 = state
            .capture
            .jobs
            .iter()
            .find(|(_, j)| j.status == CaptureJobStatus::Queued)
            .map(|(id, _)| *id)
            .expect("frame 3 queued immediately");

        apply_rendered_toplevel(
            &mut state.capture,
            &state.objects,
            key,
            38,
            40,
            &[],
            RenderedOutputCopy {
                job_id: job3,
                bytes: vec![0x33; 6080],
                stride: 152,
                read_ok: true,
            },
            CaptureTimestamp { sec: 3, nsec: 0 },
        );
        publish_ext_frames(&mut state, &mut dispatcher);
        test_deliver(&mut client, &mut state, &mut dispatcher);
        assert!(test_sent(&dispatcher, 57, 3));
        test_dispatch(&mut client, &mut state, &mut dispatcher, f3_id, test_request(57, 0, 0));

        // Frame 4 parks in WaitingForDamage, then the toplevel resizes before waking/rendering.
        let f4_id = ExtImageCopyCaptureFrameV1Id::from(58);
        let mut f4_create = test_request(54, 0, 1);
        f4_create.id(f4_id);
        test_dispatch(&mut client, &mut state, &mut dispatcher, session_id, f4_create);
        let f4_attach = with_id(test_request(58, 1, 1), buffer.wayland_id());
        test_dispatch(&mut client, &mut state, &mut dispatcher, f4_id, f4_attach);
        test_dispatch(&mut client, &mut state, &mut dispatcher, f4_id, test_request(58, 3, 0));

        let job4 = state
            .capture
            .jobs
            .iter()
            .find(|(_, j)| j.status == CaptureJobStatus::WaitingForDamage)
            .map(|(id, _)| *id)
            .expect("frame 4 parked");

        // Resize the toplevel from 38x40 to 50x60 on commit and wake the parked job.
        surface
            .ref_mut(&mut state)
            .test_map(crate::state::ObjectId::from(1usize), 10, 20, 50, 60);
        note_surface_commit(&mut state, surface, &mut dispatcher);
        assert_eq!(state.capture.jobs[&job4].status, CaptureJobStatus::Queued);

        let mut events_before = 0usize;
        dispatcher.test_for_each_sent_event(|_| events_before += 1);

        // Renderer sees new bounds (50x60) mismatching job4's 38x40 buffer -> marks job Failed.
        apply_rendered_toplevel(
            &mut state.capture,
            &state.objects,
            key,
            50,
            60,
            &[],
            RenderedOutputCopy { job_id: job4, bytes: vec![], stride: 0, read_ok: false },
            CaptureTimestamp { sec: 4, nsec: 0 },
        );
        publish_ext_frames(&mut state, &mut dispatcher);
        test_deliver(&mut client, &mut state, &mut dispatcher);

        let mut new_events = Vec::new();
        let mut idx = 0usize;
        dispatcher.test_for_each_sent_event(|event| {
            if idx >= events_before {
                let buf = &event.buffer;
                let obj = u32::from_ne_bytes(buf[0..4].try_into().unwrap());
                let opcode = u32::from_ne_bytes(buf[4..8].try_into().unwrap()) & 0xffff;
                let arg0 =
                    (buf.len() >= 12).then(|| u32::from_ne_bytes(buf[8..12].try_into().unwrap()));
                let arg1 =
                    (buf.len() >= 16).then(|| u32::from_ne_bytes(buf[12..16].try_into().unwrap()));
                new_events.push((obj, opcode, arg0, arg1));
            }
            idx += 1;
        });

        let buffer_size_pos = new_events
            .iter()
            .position(|&(obj, op, w, h)| obj == 54 && op == 0 && w == Some(50) && h == Some(60))
            .expect("BufferSize(50, 60) sent on session");
        let done_pos = new_events
            .iter()
            .position(|&(obj, op, _, _)| obj == 54 && op == 4)
            .expect("Done sent on session");
        let failed_pos = new_events
            .iter()
            .position(|&(obj, op, reason, _)| obj == 58 && op == 4 && reason == Some(1))
            .expect("Failed(BufferConstraints) sent on frame");
        assert!(buffer_size_pos < done_pos);
        assert!(done_pos < failed_pos);
        assert_eq!(session.rref(&state).advertised_size(), Some((50, 60)));
        assert_eq!(session.rref(&state).last_captured_generation(), None);
    }
}
