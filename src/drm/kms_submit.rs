use std::os::fd::{OwnedFd, RawFd};

use crate::{
    kms::{AtomicCommitFlags, AtomicReq, ConnectorId, CrtcId, FbId, PlaneId, PropId},
    region::DamageRegion,
    state::OutputId,
    sync::BufferReleaseToken,
};

use super::{
    CursorPlaneCandidate, DirectScanoutCandidate, Drm, Plane, RecordedEffectState, SceneItemState,
    SubmissionPresentationFeedback, SubmittedFrameRegistration, SurfaceKey,
};

/// CRTC and SRC rectangles for a primary plane. SRC is 16.16 fixed point.
/// wlroots and Weston send the same eight properties on the commit that carries
/// the rendered buffer (`backend/drm/atomic.c`, `libweston/backend-drm/kms.c`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PrimaryPlaneGeometry {
    pub(super) crtc_x: u64,
    pub(super) crtc_y: u64,
    pub(super) crtc_width: u64,
    pub(super) crtc_height: u64,
    pub(super) src_x: u64,
    pub(super) src_y: u64,
    pub(super) src_width: u64,
    pub(super) src_height: u64,
}

impl PrimaryPlaneGeometry {
    pub(super) fn values(self) -> [u64; 8] {
        [
            self.crtc_x,
            self.crtc_y,
            self.crtc_width,
            self.crtc_height,
            self.src_x,
            self.src_y,
            self.src_width,
            self.src_height,
        ]
    }
}

pub(super) fn primary_plane_geometry(width: u64, height: u64) -> PrimaryPlaneGeometry {
    PrimaryPlaneGeometry {
        crtc_x: 0,
        crtc_y: 0,
        crtc_width: width,
        crtc_height: height,
        src_x: 0,
        src_y: 0,
        src_width: width << 16,
        src_height: height << 16,
    }
}

/// Copyable primary-plane property handles used during atomic commit construction,
/// avoiding cloning `Plane.formats` and `Plane.size_hints` on every frame.
#[derive(Clone, Copy, Debug)]
pub(super) struct PrimaryPlaneProps {
    pub(super) handle: PlaneId,
    pub(super) fb_id: PropId,
    pub(super) crtc_id: PropId,
    pub(super) in_fence_fd: Option<PropId>,
    pub(super) fb_damage_clips: Option<PropId>,
    pub(super) hotspot_x: Option<PropId>,
    pub(super) hotspot_y: Option<PropId>,
    pub(super) geometry_props: [PropId; 8],
}

#[derive(Debug)]
pub(super) enum DirectScanoutSubmitError {
    /// Failed to export a sync file from a timeline acquire point (e.g. unmaterialized forced commit).
    ExportFence(std::io::Error),
    /// Atomic KMS commit (or pre-check) failed.
    Commit(std::io::Error),
}

pub(super) fn append_primary_plane_geometry(
    changes: &mut AtomicReq,
    plane: PrimaryPlaneProps,
    geometry: PrimaryPlaneGeometry,
) {
    for (property, value) in plane.geometry_props.into_iter().zip(geometry.values()) {
        changes.set(plane.handle, property, value);
    }
}

pub(super) fn render_buffer_commit_flags(pending_modeset: bool) -> AtomicCommitFlags {
    let mut flags = AtomicCommitFlags::PAGE_FLIP_EVENT | AtomicCommitFlags::NONBLOCK;
    if pending_modeset {
        flags |= AtomicCommitFlags::ALLOW_MODESET;
    }
    flags
}

/// `PAGE_FLIP_EVENT | NONBLOCK | PAGE_FLIP_ASYNC`. The sync retry uses
/// [`render_buffer_commit_flags`] and never sets `PAGE_FLIP_ASYNC`.
pub(super) fn async_page_flip_flags() -> AtomicCommitFlags {
    AtomicCommitFlags::PAGE_FLIP_EVENT
        | AtomicCommitFlags::NONBLOCK
        | AtomicCommitFlags::PAGE_FLIP_ASYNC
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct CommittedCursor {
    pub(super) slot: usize,
    pub(super) x: i32,
    pub(super) y: i32,
    pub(super) hotspot_x: i32,
    pub(super) hotspot_y: i32,
}

/// Cursor plane recorded after a successful commit. `None` on the output means
/// no commit has recorded it yet, which is different from a hidden cursor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RecordedCursor {
    Hidden,
    Shown(CommittedCursor),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CommittedFramebufferKind {
    RenderBuffer,
    DirectScanout,
}

impl CommittedFramebufferKind {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::RenderBuffer => "a composited buffer",
            Self::DirectScanout => "a client buffer",
        }
    }
}

/// Inputs for [`async_flip_is_allowed`]. Comparisons live here so tests can
/// flip one condition without a DRM device.
pub(super) struct AsyncFlipGate {
    pub(super) supports_async_flip: bool,
    pub(super) pending_modeset: bool,
    pub(super) committed_geometry: Option<PrimaryPlaneGeometry>,
    pub(super) geometry: PrimaryPlaneGeometry,
    pub(super) committed_cursor: Option<RecordedCursor>,
    pub(super) cursor: RecordedCursor,
    pub(super) cursor_newly_uploaded: bool,
    pub(super) gamma_dirty: bool,
    pub(super) degamma_dirty: bool,
    pub(super) ctm_dirty: bool,
    pub(super) hdr_dirty: bool,
    pub(super) content_type_dirty: bool,
    pub(super) committed_vrr_enabled: Option<bool>,
    pub(super) vrr_enabled: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AsyncFlipBlock {
    Capability,
    Modeset,
    Geometry,
    Cursor,
    Color,
    VariableRefresh,
}

pub(super) fn async_flip_block_reason(gate: &AsyncFlipGate) -> Option<AsyncFlipBlock> {
    if !gate.supports_async_flip {
        return Some(AsyncFlipBlock::Capability);
    }
    if gate.pending_modeset {
        return Some(AsyncFlipBlock::Modeset);
    }
    if gate.committed_geometry != Some(gate.geometry) {
        return Some(AsyncFlipBlock::Geometry);
    }
    if gate.cursor_newly_uploaded || gate.committed_cursor != Some(gate.cursor) {
        return Some(AsyncFlipBlock::Cursor);
    }
    if gate.gamma_dirty
        || gate.degamma_dirty
        || gate.ctm_dirty
        || gate.hdr_dirty
        || gate.content_type_dirty
    {
        return Some(AsyncFlipBlock::Color);
    }
    if gate.committed_vrr_enabled != Some(gate.vrr_enabled) {
        return Some(AsyncFlipBlock::VariableRefresh);
    }
    None
}

pub(super) fn async_flip_is_allowed(gate: &AsyncFlipGate) -> bool {
    async_flip_block_reason(gate).is_none()
}

pub(super) fn recorded_cursor(cursor: Option<&CursorPlaneCandidate>) -> RecordedCursor {
    match cursor {
        Some(cursor) => RecordedCursor::Shown(CommittedCursor {
            slot: cursor.slot,
            x: cursor.x,
            y: cursor.y,
            hotspot_x: cursor.hotspot_x,
            hotspot_y: cursor.hotspot_y,
        }),
        None => RecordedCursor::Hidden,
    }
}

/// Primary-plane properties an async commit is allowed to program. The request
/// builder applies this list and nothing else.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AsyncFlipStep {
    Framebuffer,
    InFence,
    DamageClips,
}

pub(super) fn async_flip_steps(include_in_fence: bool, include_damage: bool) -> Vec<AsyncFlipStep> {
    let mut steps = vec![AsyncFlipStep::Framebuffer];
    if include_in_fence {
        steps.push(AsyncFlipStep::InFence);
    }
    if include_damage {
        steps.push(AsyncFlipStep::DamageClips);
    }
    steps
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AsyncFencePlan {
    None,
    Program,
    CpuWait,
}

pub(super) fn async_fence_plan(fence_present: bool, can_program: bool) -> AsyncFencePlan {
    match (fence_present, can_program) {
        (false, _) => AsyncFencePlan::None,
        (true, true) => AsyncFencePlan::Program,
        (true, false) => AsyncFencePlan::CpuWait,
    }
}

pub(super) fn log_async_flip_rejection(count: u64) -> bool {
    count == 1 || count % 32 == 0
}

pub(super) fn build_async_flip_request(
    plane: PrimaryPlaneProps,
    fb: FbId,
    in_fence: Option<RawFd>,
    damage: Option<u64>,
) -> AtomicReq {
    let mut changes = AtomicReq::new();
    let include_fence = in_fence.is_some() && plane.in_fence_fd.is_some();
    let include_damage = damage.is_some() && plane.fb_damage_clips.is_some();
    for step in async_flip_steps(include_fence, include_damage) {
        match step {
            AsyncFlipStep::Framebuffer => {
                changes.set(plane.handle, plane.fb_id, Some(fb));
            }
            AsyncFlipStep::InFence => {
                changes.set(
                    plane.handle,
                    plane
                        .in_fence_fd
                        .expect("IN_FENCE_FD step requires the property"),
                    in_fence.expect("in-fence step requires a fence") as i64,
                );
            }
            AsyncFlipStep::DamageClips => {
                changes.set(
                    plane.handle,
                    plane
                        .fb_damage_clips
                        .expect("FB_DAMAGE_CLIPS step requires the property"),
                    damage.expect("damage step requires a value"),
                );
            }
        }
    }
    changes
}

pub(super) enum ScanoutAcquireFence<'a> {
    None,
    Borrowed(&'a OwnedFd),
    Owned(OwnedFd),
}

impl<'a> ScanoutAcquireFence<'a> {
    pub(super) fn as_fd(&self) -> Option<&OwnedFd> {
        match self {
            Self::None => None,
            Self::Borrowed(fd) => Some(fd),
            Self::Owned(fd) => Some(fd),
        }
    }
}

pub(super) fn resolve_scanout_acquire_fence<'a>(
    acquire: &'a crate::sync::AcquireSync,
    primary_allows_in_fence_fd: bool,
) -> std::io::Result<ScanoutAcquireFence<'a>> {
    match acquire {
        crate::sync::AcquireSync::None => Ok(ScanoutAcquireFence::None),
        crate::sync::AcquireSync::SyncFile(sync_file) => {
            if !primary_allows_in_fence_fd {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "scanout sync-file acquire requires IN_FENCE_FD support",
                ));
            }
            Ok(ScanoutAcquireFence::Borrowed(sync_file.as_ref()))
        }
        crate::sync::AcquireSync::TimelinePoint { .. } => {
            if !primary_allows_in_fence_fd {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "scanout timeline acquire requires IN_FENCE_FD support",
                ));
            }
            acquire.export_sync_file().map(ScanoutAcquireFence::Owned)
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct PendingCrtcCommit {
    pub(super) crtc: CrtcId,
    pub(super) active_prop: Option<PropId>,
    pub(super) mode_id_prop: Option<PropId>,
    pub(super) connector: ConnectorId,
    pub(super) connector_crtc_prop: Option<PropId>,
    pub(super) mode_blob_id: u64,
    pub(super) link_status_good: Option<(PropId, u64)>,
}

pub(super) fn append_pending_crtc_properties(changes: &mut AtomicReq, commit: PendingCrtcCommit) {
    if let Some(active_prop) = commit.active_prop {
        changes.set(commit.crtc, active_prop, 1u64);
    }
    if let Some(mode_id_prop) = commit.mode_id_prop {
        changes.set(commit.crtc, mode_id_prop, commit.mode_blob_id);
    }
    if let Some(connector_crtc_prop) = commit.connector_crtc_prop {
        changes.set(commit.connector, connector_crtc_prop, Some(commit.crtc));
    }
    if let Some((handle, good)) = commit.link_status_good {
        changes.set(commit.connector, handle, good);
    }
}

pub(super) fn detach_plane(
    changes: &mut AtomicReq,
    handle: PlaneId,
    fb_id: PropId,
    crtc_id: PropId,
) {
    changes.set(handle, fb_id, None::<FbId>);
    changes.set(handle, crtc_id, None::<CrtcId>);
}

pub(super) fn append_cursor_hotspot_properties(
    changes: &mut AtomicReq,
    plane: &Plane,
    hotspot: Option<(i32, i32)>,
) {
    let (hx, hy) = hotspot.unwrap_or((0, 0));
    if let Some(prop) = plane.hotspot_x {
        changes.set(plane.handle, prop, i64::from(hx));
    }
    if let Some(prop) = plane.hotspot_y {
        changes.set(plane.handle, prop, i64::from(hy));
    }
}

pub(super) fn submit_render_buffer(
    drm: &mut Drm,
    drm_crtc_id: u32,
    render_completion: &crate::render::RenderCompletion,
    damage: &DamageRegion,
    history_damage: &DamageRegion,
    output_id: Option<OutputId>,
    scene: Vec<SceneItemState>,
    in_frame_surfaces: Vec<SurfaceKey>,
    surface_revisions: Vec<(SurfaceKey, u64)>,
    presentation_feedbacks: Vec<SubmissionPresentationFeedback>,
    cursor_plane: Option<CursorPlaneCandidate>,
    release_tokens: Vec<BufferReleaseToken>,
    effects: Vec<RecordedEffectState>,
    scene_build_duration: std::time::Duration,
    render_started_at: std::time::Instant,
    protected: bool,
    async_flip: bool,
) -> std::io::Result<SubmittedFrameRegistration> {
    drm.submit_render_buffer(
        drm_crtc_id,
        render_completion,
        damage,
        history_damage,
        output_id,
        scene,
        in_frame_surfaces,
        surface_revisions,
        presentation_feedbacks,
        cursor_plane,
        release_tokens,
        effects,
        scene_build_duration,
        render_started_at,
        protected,
        async_flip,
    )
}

pub(super) fn submit_direct_scanout(
    drm: &mut Drm,
    drm_crtc_id: u32,
    candidate: DirectScanoutCandidate,
    output_id: Option<OutputId>,
    scene: Vec<SceneItemState>,
    in_frame_surfaces: Vec<SurfaceKey>,
    surface_revisions: Vec<(SurfaceKey, u64)>,
    presentation_feedbacks: Vec<SubmissionPresentationFeedback>,
    cursor_plane: &mut Option<CursorPlaneCandidate>,
    cursor_release_tokens: Vec<BufferReleaseToken>,
    scene_build_duration: std::time::Duration,
    render_started_at: std::time::Instant,
    async_flip: bool,
) -> Result<SubmittedFrameRegistration, DirectScanoutSubmitError> {
    drm.submit_direct_scanout(
        drm_crtc_id,
        candidate,
        output_id,
        scene,
        in_frame_surfaces,
        surface_revisions,
        presentation_feedbacks,
        cursor_plane,
        cursor_release_tokens,
        scene_build_duration,
        render_started_at,
        async_flip,
    )
}
