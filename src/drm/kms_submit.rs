use std::{
    os::fd::{AsRawFd, OwnedFd, RawFd},
    rc::Rc,
    time::{Duration, Instant},
};

use crate::{
    kms::{
        AtomicCommitFlags, AtomicReq, ColoropId, ConnectorId, CrtcId, DrmFourcc, FbId, ModeRect,
        PlaneId, PlaneType, PropId,
    },
    region::{DamageRegion, RectI},
    state::OutputId,
    sync::BufferReleaseToken,
    ENABLE_DAMAGE,
};

use super::{
    color_pipeline::{stage_color_pipeline, PlannedColorPipeline},
    cursor_in_fence_value, cursor_plane_commit_geometry, dropped_in_fence_wait,
    einval_counts_as_content_type_rejection,
    overlay_alloc::PlannedOverlay,
    pending_modeset_scope, rejected_explicit_kms_sync, render_commit_attempts, retired_mode_blob,
    stale_non_primary_planes, ConnectorInUse, CursorPlaneCandidate, DirectScanoutCandidate, Drm,
    DrmFrameBuffer, DrmOutput, ExternalScanoutFb, OptionalColorEinval, PendingModesetScope, Plane,
    ProgrammedHdr, PropertyBlobGuard, RecordedEffectState, RenderSyncMode, SceneItemState,
    SubmissionPresentationFeedback, SubmittedFrame, SubmittedFrameRegistration, SurfaceKey,
    UnderlayOverlayRedraw,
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

#[cfg(test)]
pub(super) fn primary_plane_geometry(width: u64, height: u64) -> PrimaryPlaneGeometry {
    primary_plane_geometry_scaled(width, height, width, height)
}

pub(super) fn primary_plane_geometry_scaled(
    src_width: u64,
    src_height: u64,
    crtc_width: u64,
    crtc_height: u64,
) -> PrimaryPlaneGeometry {
    PrimaryPlaneGeometry {
        crtc_x: 0,
        crtc_y: 0,
        crtc_width,
        crtc_height,
        src_x: 0,
        src_y: 0,
        src_width: src_width << 16,
        src_height: src_height << 16,
    }
}

pub(super) fn underlay_primary_geometry(
    bounds: RectI,
    buffer_size: (u32, u32),
    output_bounds: RectI,
    crtc_bounds: RectI,
) -> PrimaryPlaneGeometry {
    let (crtc_x, crtc_y, crtc_w, crtc_h) = if output_bounds == crtc_bounds
        || output_bounds.width <= 0
        || output_bounds.height <= 0
        || crtc_bounds.width <= 0
        || crtc_bounds.height <= 0
    {
        (
            bounds.x.max(0) as u64,
            bounds.y.max(0) as u64,
            bounds.width.max(1) as u64,
            bounds.height.max(1) as u64,
        )
    } else {
        let out_w = i64::from(output_bounds.width);
        let out_h = i64::from(output_bounds.height);
        let crtc_w = i64::from(crtc_bounds.width);
        let crtc_h = i64::from(crtc_bounds.height);
        let rel_x0 = i64::from(bounds.x.saturating_sub(output_bounds.x)).clamp(0, out_w - 1);
        let rel_y0 = i64::from(bounds.y.saturating_sub(output_bounds.y)).clamp(0, out_h - 1);
        let rel_x1 = i64::from(
            bounds
                .x
                .saturating_add(bounds.width)
                .saturating_sub(output_bounds.x),
        )
        .clamp(rel_x0.saturating_add(1), out_w);
        let rel_y1 = i64::from(
            bounds
                .y
                .saturating_add(bounds.height)
                .saturating_sub(output_bounds.y),
        )
        .clamp(rel_y0.saturating_add(1), out_h);
        // Outward rounding (floor origin, ceil far edge) ensures Primary always covers
        // the TransparentCutout hole in crtc_bounds with zero black-CRTC subpixel seam.
        let x0 = ((rel_x0 * crtc_w) / out_w).clamp(0, crtc_w - 1);
        let y0 = ((rel_y0 * crtc_h) / out_h).clamp(0, crtc_h - 1);
        let x1 = ((rel_x1 * crtc_w + out_w - 1) / out_w).clamp(x0 + 1, crtc_w);
        let y1 = ((rel_y1 * crtc_h + out_h - 1) / out_h).clamp(y0 + 1, crtc_h);
        (x0 as u64, y0 as u64, (x1 - x0) as u64, (y1 - y0) as u64)
    };
    PrimaryPlaneGeometry {
        crtc_x,
        crtc_y,
        crtc_width: crtc_w,
        crtc_height: crtc_h,
        src_x: 0,
        src_y: 0,
        src_width: u64::from(buffer_size.0) << 16,
        src_height: u64::from(buffer_size.1) << 16,
    }
}

fn underlay_overlay_geometry(output_bounds: RectI, crtc_bounds: RectI) -> PrimaryPlaneGeometry {
    primary_plane_geometry_scaled(
        u64::from(output_bounds.width.max(1) as u32),
        u64::from(output_bounds.height.max(1) as u32),
        u64::from(crtc_bounds.width.max(1) as u32),
        u64::from(crtc_bounds.height.max(1) as u32),
    )
}

/// Primary-plane geometry to stage for a composited `RenderBuffer` commit:
/// uses any pending modeset geometry, or restages `requested_geometry` when the
/// last committed geometry differs (for example, exiting scaled direct scanout).
pub(super) fn composited_primary_geometry_to_stage(
    pending_modeset: Option<PrimaryPlaneGeometry>,
    committed_geometry: Option<PrimaryPlaneGeometry>,
    requested_geometry: PrimaryPlaneGeometry,
) -> Option<PrimaryPlaneGeometry> {
    if let Some(modeset_geom) = pending_modeset {
        Some(modeset_geom)
    } else if committed_geometry != Some(requested_geometry) {
        Some(requested_geometry)
    } else {
        None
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
    pub(super) color_encoding: Option<PropId>,
    pub(super) color_range: Option<PropId>,
    pub(super) color_pipeline: Option<PropId>,
    pub(super) pixel_blend_mode: Option<PropId>,
    pub(super) pixel_blend_mode_premultiplied: Option<u64>,
    pub(super) geometry_props: [PropId; 8],
}

#[derive(Debug)]
pub(super) enum DirectScanoutSubmitError {
    /// Failed to export a sync file from a timeline acquire point (e.g. unmaterialized forced commit).
    ExportFence(std::io::Error),
    /// Atomic KMS commit (or pre-check) failed.
    Commit(std::io::Error),
}

#[derive(Debug)]
pub(super) enum UnderlaySubmitError {
    /// Failed to export a sync file from a timeline acquire point.
    ExportFence(std::io::Error),
    /// Atomic KMS commit (or pre-check) failed.
    Commit(std::io::Error),
}

pub(super) struct UnderlayPrimarySubmit {
    pub(super) surface_key: SurfaceKey,
    pub(super) bounds: RectI,
    pub(super) buffer_size: (u32, u32),
    pub(super) sync: crate::sync::SurfaceSyncState,
    pub(super) framebuffer: Rc<DrmFrameBuffer>,
    pub(super) release_token: Option<BufferReleaseToken>,
    pub(super) color_pipeline: Option<PlannedColorPipeline>,
    pub(super) buffer_damage: Option<DamageRegion>,
    pub(super) color_encoding: Option<u64>,
    pub(super) color_range: Option<u64>,
    pub(super) pixel_blend_mode: Option<u64>,
    pub(super) fourcc: DrmFourcc,
    pub(super) modifier: u64,
}

fn format_fourcc(fourcc: DrmFourcc) -> String {
    let bytes = fourcc.as_u32().to_le_bytes();
    std::str::from_utf8(&bytes)
        .unwrap_or("????")
        .trim_end()
        .to_string()
}

fn set_active_planes(
    output: &mut DrmOutput,
    primary: Option<(u32, DrmFourcc)>,
    overlays: &[(u32, DrmFourcc)],
    has_cursor: bool,
) {
    let mut planes = Vec::with_capacity(1 + overlays.len() + usize::from(has_cursor));
    if let Some((id, fourcc)) = primary {
        planes.push(tema_ipc::ActivePlaneInfo {
            role: "primary".to_string(),
            id,
            format: format_fourcc(fourcc),
        });
    }
    for &(id, fourcc) in overlays {
        planes.push(tema_ipc::ActivePlaneInfo {
            role: "overlay".to_string(),
            id,
            format: format_fourcc(fourcc),
        });
    }
    if has_cursor {
        if let Some(cursor_plane) = output.in_use.effective_cursor_plane() {
            planes.push(tema_ipc::ActivePlaneInfo {
                role: "cursor".to_string(),
                id: cursor_plane.handle.raw(),
                format: format_fourcc(DrmFourcc::Argb8888),
            });
        }
    }
    output.presentation_stats.active_planes = planes;
}

pub(super) struct UnderlayOverlaySubmit {
    pub(super) buffer_index: usize,
    pub(super) history_damage: DamageRegion,
    pub(super) render_damage: DamageRegion,
    pub(super) scene: Vec<SceneItemState>,
    pub(super) effects: Vec<RecordedEffectState>,
    pub(super) render_completion: crate::render::RenderCompletion,
    pub(super) render_started_at: Instant,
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
    Underlay,
}

impl CommittedFramebufferKind {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::RenderBuffer => "a composited buffer",
            Self::DirectScanout => "a client buffer",
            Self::Underlay => "an underlay buffer",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct UnderlayTestKey {
    pub(super) overlay_plane_id: PlaneId,
    pub(super) primary_geometry: PrimaryPlaneGeometry,
    pub(super) primary_fourcc: DrmFourcc,
    pub(super) primary_modifier: super::Modifier,
    pub(super) primary_blend_mode: Option<u64>,
    pub(super) primary_color_encoding: Option<u64>,
    pub(super) primary_color_range: Option<u64>,
    pub(super) primary_color_pipeline_head: Option<ColoropId>,
    pub(super) cursor_active: bool,
}

pub(super) fn underlay_needs_test_only(
    underlay_active: bool,
    committed_key: Option<UnderlayTestKey>,
    target_key: UnderlayTestKey,
) -> bool {
    !underlay_active || committed_key != Some(target_key)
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
    pub(super) plane_color_pipeline_active_or_changing: bool,
    pub(super) primary_yuv_active_or_changing: bool,
    pub(super) committed_primary_blend_mode: Option<u64>,
    pub(super) primary_blend_mode: Option<u64>,
    pub(super) committed_primary_format_modifier: Option<(DrmFourcc, u64)>,
    pub(super) primary_format_modifier: Option<(DrmFourcc, u64)>,
    pub(super) committed_vrr_enabled: Option<bool>,
    pub(super) vrr_enabled: bool,
    pub(super) overlays_active_or_detaching: bool,
    pub(super) drr_switch_pending: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AsyncFlipBlock {
    Capability,
    Modeset,
    Geometry,
    Cursor,
    Color,
    VariableRefresh,
    Overlay,
}

pub(super) fn async_flip_block_reason(gate: &AsyncFlipGate) -> Option<AsyncFlipBlock> {
    if !gate.supports_async_flip {
        return Some(AsyncFlipBlock::Capability);
    }
    if gate.pending_modeset || gate.drr_switch_pending {
        return Some(AsyncFlipBlock::Modeset);
    }
    if gate.committed_geometry != Some(gate.geometry)
        || gate.geometry.src_width != (gate.geometry.crtc_width << 16)
        || gate.geometry.src_height != (gate.geometry.crtc_height << 16)
    {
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
        || gate.plane_color_pipeline_active_or_changing
        || gate.primary_yuv_active_or_changing
        || (gate.primary_blend_mode.is_some()
            && gate.committed_primary_blend_mode != gate.primary_blend_mode)
        || (gate.primary_format_modifier.is_some()
            && gate.committed_primary_format_modifier != gate.primary_format_modifier)
    {
        return Some(AsyncFlipBlock::Color);
    }
    if gate.committed_vrr_enabled != Some(gate.vrr_enabled) {
        return Some(AsyncFlipBlock::VariableRefresh);
    }
    if gate.overlays_active_or_detaching {
        return Some(AsyncFlipBlock::Overlay);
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

#[derive(Clone, Copy, Debug)]
pub(super) enum PlaneCommit {
    /// Full plane state update (used for primary plane attach, cursor plane attach,
    /// and cursor plane hide/clear with `crtc: None, fb: None` + zeroed geometry,
    /// `in_fence_fd: Some(-1)`, `damage_clips: Some(0)`, `hotspot: Some((0, 0))`).
    Attach {
        props: PrimaryPlaneProps,
        crtc: Option<CrtcId>,
        fb: Option<FbId>,
        geometry: Option<PrimaryPlaneGeometry>,
        in_fence_fd: Option<i64>,
        damage_clips: Option<u64>,
        /// `Some((hx, hy))` writes `HOTSPOT_X = hx, HOTSPOT_Y = hy` when the plane
        /// exposes those properties; `None` omits hotspot properties (primary planes).
        hotspot: Option<(i32, i32)>,
        color_encoding: Option<u64>,
        color_range: Option<u64>,
        pixel_blend_mode: Option<u64>,
    },
    /// Minimal plane detach (`FB_ID = 0, CRTC_ID = 0`), used for `stale_non_primary_planes`.
    Detach { handle: PlaneId, fb_id: PropId, crtc_id: PropId },
}

pub(super) fn stage_plane_commit(req: &mut AtomicReq, commit: &PlaneCommit) {
    match *commit {
        PlaneCommit::Attach {
            props,
            crtc,
            fb,
            geometry,
            in_fence_fd,
            damage_clips,
            hotspot,
            color_encoding,
            color_range,
            pixel_blend_mode,
        } => {
            req.set(props.handle, props.fb_id, fb);
            req.set(props.handle, props.crtc_id, crtc);
            if let Some(geometry) = geometry {
                append_primary_plane_geometry(req, props, geometry);
            }
            if let (Some(prop), Some(fd)) = (props.in_fence_fd, in_fence_fd) {
                req.set(props.handle, prop, fd);
            }
            if let (Some(prop), Some(clips)) = (props.fb_damage_clips, damage_clips) {
                req.set(props.handle, prop, clips);
            }
            if let Some((hx, hy)) = hotspot {
                if let Some(prop) = props.hotspot_x {
                    req.set(props.handle, prop, i64::from(hx));
                }
                if let Some(prop) = props.hotspot_y {
                    req.set(props.handle, prop, i64::from(hy));
                }
            }
            if let (Some(prop), Some(val)) = (props.color_encoding, color_encoding) {
                req.set(props.handle, prop, val);
            }
            if let (Some(prop), Some(val)) = (props.color_range, color_range) {
                req.set(props.handle, prop, val);
            }
            if let (Some(prop), Some(val)) = (props.pixel_blend_mode, pixel_blend_mode) {
                req.set(props.handle, prop, val);
            }
        }
        PlaneCommit::Detach { handle, fb_id, crtc_id } => {
            detach_plane(req, handle, fb_id, crtc_id);
        }
    }
}

pub(super) fn overlay_planes_to_detach_for_in_use(
    in_use: &ConnectorInUse,
    committed_overlay_planes: &[PlaneId],
    active_overlay_handles: &[PlaneId],
    borrowed_cursor_plane: Option<PlaneId>,
) -> Vec<(PlaneId, PropId, PropId)> {
    committed_overlay_planes
        .iter()
        .filter(|handle| {
            Some(**handle) != borrowed_cursor_plane && !active_overlay_handles.contains(handle)
        })
        .filter_map(|handle| {
            in_use
                .overlay_planes()
                .find(|plane| plane.handle == *handle)
                .map(|plane| (plane.handle, plane.fb_id, plane.crtc_id))
        })
        .collect()
}

fn overlay_planes_to_detach(
    output: &DrmOutput,
    active_overlays: &[PlannedOverlay],
) -> Vec<(PlaneId, PropId, PropId)> {
    let active_handles: Vec<PlaneId> = active_overlays
        .iter()
        .map(|overlay| overlay.plane_props.handle)
        .collect();
    let borrowed_cursor_plane = output
        .in_use
        .borrowed_cursor_overlay_plane()
        .map(|plane| plane.handle);
    overlay_planes_to_detach_for_in_use(
        &output.in_use,
        &output.committed_overlay_planes,
        &active_handles,
        borrowed_cursor_plane,
    )
}

pub(super) fn fb_damage_clips_rects(
    damage: &DamageRegion,
    output_bounds: RectI,
    buf_size: (i32, i32),
) -> Vec<ModeRect> {
    let src_size = (output_bounds.width, output_bounds.height);
    damage
        .rects()
        .iter()
        .filter_map(|rect| {
            let mapped = if src_size != buf_size {
                super::scale_damage_rect_to_crtc(*rect, src_size, buf_size)?
            } else {
                *rect
            };
            Some(ModeRect { x1: mapped.x, y1: mapped.y, x2: mapped.x2(), y2: mapped.y2() })
        })
        .collect()
}

/// Convert optional buffer-space `DamageRegion` into clamped KMS `ModeRect`s `(0..buf_w, 0..buf_h)`.
/// Returns empty `Vec` when `damage` is `None` (full-buffer invalidation) or has no non-empty rects.
pub(super) fn buffer_damage_to_mode_rects(
    damage: Option<&DamageRegion>,
    buf_w: u32,
    buf_h: u32,
) -> Vec<ModeRect> {
    let Some(damage) = damage else {
        return Vec::new();
    };
    let (Ok(w), Ok(h)) = (i32::try_from(buf_w), i32::try_from(buf_h)) else {
        return Vec::new();
    };
    let Some(bounds) = RectI::new(0, 0, w, h).filter(|r| !r.is_empty()) else {
        return Vec::new();
    };
    damage
        .rects()
        .iter()
        .filter_map(|rect| rect.intersection(bounds))
        .map(|rect| ModeRect { x1: rect.x, y1: rect.y, x2: rect.x2(), y2: rect.y2() })
        .collect()
}

/// Whether a steady-state direct-scanout commit may send partial `FB_DAMAGE_CLIPS`
/// instead of forcing `FB_DAMAGE_CLIPS = 0`.
#[allow(clippy::too_many_arguments)]
pub(super) fn direct_scanout_can_send_damage_clips(
    allow_fb_damage_clips: bool,
    plane_has_prop: bool,
    async_flip: bool,
    color_pipeline_or_hdr_changing: bool,
    format_or_modifier_changing: bool,
    committed_fb_kind: Option<CommittedFramebufferKind>,
    committed_surface: Option<SurfaceKey>,
    committed_geometry: Option<PrimaryPlaneGeometry>,
    surface_key: SurfaceKey,
    geometry: PrimaryPlaneGeometry,
    rects_non_empty: bool,
) -> bool {
    ENABLE_DAMAGE
        && allow_fb_damage_clips
        && plane_has_prop
        && !async_flip
        && !color_pipeline_or_hdr_changing
        && !format_or_modifier_changing
        && committed_fb_kind == Some(CommittedFramebufferKind::DirectScanout)
        && committed_surface == Some(surface_key)
        && committed_geometry == Some(geometry)
        && rects_non_empty
}

/// Whether a steady-state hardware overlay commit may send partial `FB_DAMAGE_CLIPS`
/// instead of forcing `FB_DAMAGE_CLIPS = 0`.
pub(super) fn overlay_can_send_damage_clips(
    allow_fb_damage_clips: bool,
    plane_has_prop: bool,
    committed_overlay_states: &[(PlaneId, SurfaceKey, PrimaryPlaneGeometry)],
    plane_id: PlaneId,
    surface_key: SurfaceKey,
    geometry: PrimaryPlaneGeometry,
    rects_non_empty: bool,
) -> bool {
    ENABLE_DAMAGE
        && allow_fb_damage_clips
        && plane_has_prop
        && rects_non_empty
        && committed_overlay_states
            .iter()
            .any(|&(p, s, g)| p == plane_id && s == surface_key && g == geometry)
}

/// Whether a steady-state underlay primary plane commit may send partial `FB_DAMAGE_CLIPS`
/// instead of forcing `FB_DAMAGE_CLIPS = 0`.
#[allow(clippy::too_many_arguments)]
pub(super) fn underlay_can_send_damage_clips(
    allow_fb_damage_clips: bool,
    plane_has_prop: bool,
    color_pipeline_or_hdr_changing: bool,
    format_or_modifier_changing: bool,
    committed_fb_kind: Option<CommittedFramebufferKind>,
    committed_surface: Option<SurfaceKey>,
    committed_geometry: Option<PrimaryPlaneGeometry>,
    surface_key: SurfaceKey,
    geometry: PrimaryPlaneGeometry,
    rects_non_empty: bool,
) -> bool {
    ENABLE_DAMAGE
        && allow_fb_damage_clips
        && plane_has_prop
        && !color_pipeline_or_hdr_changing
        && !format_or_modifier_changing
        && committed_fb_kind == Some(CommittedFramebufferKind::Underlay)
        && committed_surface == Some(surface_key)
        && committed_geometry == Some(geometry)
        && rects_non_empty
}

pub(super) fn underlay_consumes_cursor_plane(
    in_use: &ConnectorInUse,
    overlay_plane_id: PlaneId,
) -> bool {
    in_use
        .effective_cursor_plane()
        .is_some_and(|plane| plane.handle == overlay_plane_id)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn test_underlay_commit(
    drm: &Drm,
    drm_crtc_id: u32,
    overlay_plane_id: PlaneId,
    underlay_fb: FbId,
    underlay_geometry: PrimaryPlaneGeometry,
    underlay_blend_mode: Option<u64>,
    underlay_color_encoding: Option<u64>,
    underlay_color_range: Option<u64>,
    underlay_color_pipeline: Option<&PlannedColorPipeline>,
    overlay_fb: FbId,
    cursor: Option<&CursorPlaneCandidate>,
) -> bool {
    let Some(output) = drm.output(drm_crtc_id) else {
        return false;
    };
    let primary_props = output.in_use.primary_plane().0.commit_props();
    let Some(overlay_plane) = output
        .in_use
        .overlay_planes()
        .find(|p| p.handle == overlay_plane_id)
    else {
        return false;
    };
    let overlay_props = overlay_plane.commit_props();
    let crtc = output.in_use.crtc.handle;
    let overlay_geometry = underlay_overlay_geometry(output.output_bounds(), output.crtc_bounds());

    let mut req = AtomicReq::new();
    let mut color_blob_guards = Vec::new();

    stage_plane_commit(
        &mut req,
        &PlaneCommit::Attach {
            props: primary_props,
            crtc: Some(crtc),
            fb: Some(underlay_fb),
            geometry: Some(underlay_geometry),
            in_fence_fd: None,
            damage_clips: Some(0),
            hotspot: None,
            color_encoding: underlay_color_encoding,
            color_range: underlay_color_range,
            pixel_blend_mode: underlay_blend_mode,
        },
    );
    match stage_color_pipeline(
        &drm.fd,
        &mut req,
        primary_props.handle,
        primary_props.color_pipeline,
        underlay_color_pipeline,
    ) {
        Ok(guards) => color_blob_guards.extend(guards),
        Err(_) => return false,
    }

    stage_plane_commit(
        &mut req,
        &PlaneCommit::Attach {
            props: overlay_props,
            crtc: Some(crtc),
            fb: Some(overlay_fb),
            geometry: Some(overlay_geometry),
            in_fence_fd: None,
            damage_clips: Some(0),
            hotspot: None,
            color_encoding: None,
            color_range: None,
            pixel_blend_mode: overlay_props.pixel_blend_mode_premultiplied,
        },
    );
    match stage_color_pipeline(
        &drm.fd,
        &mut req,
        overlay_props.handle,
        overlay_props.color_pipeline,
        None,
    ) {
        Ok(guards) => color_blob_guards.extend(guards),
        Err(_) => return false,
    }

    let consumes_cursor = underlay_consumes_cursor_plane(&output.in_use, overlay_plane_id);
    let borrowed_cursor_handle = output
        .in_use
        .borrowed_cursor_overlay_plane()
        .map(|p| p.handle);

    for plane in output.in_use.overlay_planes().filter(|plane| {
        plane.handle != overlay_plane_id && Some(plane.handle) != borrowed_cursor_handle
    }) {
        stage_plane_commit(
            &mut req,
            &PlaneCommit::Detach {
                handle: plane.handle,
                fb_id: plane.fb_id,
                crtc_id: plane.crtc_id,
            },
        );
    }

    if !consumes_cursor {
        drm.append_cursor_plane_changes_for_test(drm_crtc_id, &mut req, cursor);
    }

    let ok = drm
        .fd
        .kms()
        .atomic_commit(&req, AtomicCommitFlags::TEST_ONLY, 0)
        .is_ok();
    drop(color_blob_guards);
    ok
}

fn cursor_commit_in_fence_fd(
    for_test_only: bool,
    allow_in_fence: bool,
    output_allows_in_fence: bool,
    plane_has_in_fence_prop: bool,
    cursor_fence_value: Option<i64>,
) -> Option<i64> {
    if for_test_only {
        None
    } else if allow_in_fence && output_allows_in_fence {
        Some(cursor_fence_value.unwrap_or(-1))
    } else {
        plane_has_in_fence_prop.then_some(-1)
    }
}

#[allow(clippy::too_many_arguments)]
fn underlay_primary_color_changing(
    output_color_or_hdr_changing: bool,
    has_color_pipeline: bool,
    committed_primary_color_pipeline: bool,
    is_yuv: bool,
    committed_primary_is_yuv: bool,
    committed_test_key: Option<UnderlayTestKey>,
    color_encoding: Option<u64>,
    color_range: Option<u64>,
    color_pipeline_head: Option<ColoropId>,
) -> bool {
    output_color_or_hdr_changing
        || (has_color_pipeline != committed_primary_color_pipeline)
        || (is_yuv != committed_primary_is_yuv)
        || committed_test_key.is_some_and(|prev| {
            prev.primary_color_encoding != color_encoding
                || prev.primary_color_range != color_range
                || prev.primary_color_pipeline_head != color_pipeline_head
        })
}

impl Drm {
    fn append_cursor_plane_changes(
        &self,
        drm_crtc_id: u32,
        changes: &mut AtomicReq,
        cursor: Option<&CursorPlaneCandidate>,
    ) {
        self.append_cursor_plane_changes_with_in_fence(drm_crtc_id, changes, cursor, true);
    }

    fn append_cursor_plane_changes_with_in_fence(
        &self,
        drm_crtc_id: u32,
        changes: &mut AtomicReq,
        cursor: Option<&CursorPlaneCandidate>,
        allow_in_fence: bool,
    ) {
        self.append_cursor_plane_changes_inner(drm_crtc_id, changes, cursor, false, allow_in_fence);
    }

    pub(super) fn append_cursor_plane_changes_for_test(
        &self,
        drm_crtc_id: u32,
        changes: &mut AtomicReq,
        cursor: Option<&CursorPlaneCandidate>,
    ) {
        self.append_cursor_plane_changes_inner(drm_crtc_id, changes, cursor, true, false);
    }

    fn append_cursor_plane_changes_inner(
        &self,
        drm_crtc_id: u32,
        changes: &mut AtomicReq,
        cursor: Option<&CursorPlaneCandidate>,
        for_test_only: bool,
        allow_in_fence: bool,
    ) {
        let Some(output) = self.output(drm_crtc_id) else {
            return;
        };
        let Some(plane) = output.in_use.effective_cursor_plane() else {
            return;
        };
        let crtc = output.in_use.crtc.handle;
        let (fb, crtc_value, geometry) = match cursor {
            Some(cursor) => (
                Some(
                    output
                        .cursor_slot(cursor.slot)
                        .expect("cursor plane slot missing during atomic commit")
                        .buffer
                        .framebuffer
                        .id(),
                ),
                Some(crtc),
                cursor_plane_commit_geometry(
                    plane.kind,
                    cursor.x,
                    cursor.y,
                    self.cursor_plane_size_for_crtc(drm_crtc_id),
                    output.crtc_bounds(),
                ),
            ),
            None => (
                None,
                None,
                PrimaryPlaneGeometry {
                    crtc_x: 0,
                    crtc_y: 0,
                    crtc_width: 0,
                    crtc_height: 0,
                    src_x: 0,
                    src_y: 0,
                    src_width: 0,
                    src_height: 0,
                },
            ),
        };
        let in_fence_fd = cursor_commit_in_fence_fd(
            for_test_only,
            allow_in_fence,
            output.allow_in_fence_fd,
            plane.in_fence_fd.is_some(),
            cursor.map(|cursor| cursor_in_fence_value(&cursor.completion)),
        );
        let hotspot = if plane.kind == PlaneType::Cursor {
            Some(cursor.map(|c| (c.hotspot_x, c.hotspot_y)).unwrap_or((0, 0)))
        } else {
            None
        };
        let pixel_blend_mode = if plane.kind == PlaneType::Overlay && cursor.is_some() {
            plane.pixel_blend_mode.premultiplied_value()
        } else {
            None
        };
        stage_plane_commit(
            changes,
            &PlaneCommit::Attach {
                props: plane.commit_props(),
                crtc: crtc_value,
                fb,
                geometry: Some(geometry),
                in_fence_fd,
                damage_clips: Some(0),
                hotspot,
                color_encoding: None,
                color_range: None,
                pixel_blend_mode,
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn async_flip_gate(
        &self,
        drm_crtc_id: u32,
        geometry: PrimaryPlaneGeometry,
        cursor: Option<&CursorPlaneCandidate>,
        has_overlays: bool,
        has_primary_color_pipeline: bool,
        primary_is_yuv: bool,
        primary_blend_mode: Option<u64>,
        primary_format_modifier: Option<(DrmFourcc, u64)>,
        now: Instant,
    ) -> Option<AsyncFlipGate> {
        let output = self.output(drm_crtc_id)?;
        Some(AsyncFlipGate {
            supports_async_flip: self.supports_async_flip,
            pending_modeset: output.pending_modeset.is_some(),
            committed_geometry: output.committed_primary_geometry,
            geometry,
            committed_cursor: output.committed_cursor,
            cursor: recorded_cursor(cursor),
            cursor_newly_uploaded: cursor
                .is_some_and(|cursor| !cursor.completion.used_blocking_fallback),
            gamma_dirty: output.color_state.gamma_dirty,
            degamma_dirty: output.color_state.degamma_dirty,
            ctm_dirty: output.color_state.ctm_dirty,
            hdr_dirty: output.hdr_update().is_some(),
            content_type_dirty: output.content_type_update(now).is_some(),
            plane_color_pipeline_active_or_changing: has_primary_color_pipeline
                || output.committed_primary_color_pipeline,
            primary_yuv_active_or_changing: primary_is_yuv || output.committed_primary_is_yuv,
            committed_primary_blend_mode: output.committed_primary_blend_mode,
            primary_blend_mode,
            committed_primary_format_modifier: output.committed_primary_format_modifier,
            primary_format_modifier,
            committed_vrr_enabled: output.committed_vrr_enabled,
            vrr_enabled: output.in_use.crtc.vrr_enabled,
            overlays_active_or_detaching: has_overlays
                || !output.committed_overlay_planes.is_empty(),
            drr_switch_pending: output.drr.pending_step_down.is_some(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn async_flip_block(
        &self,
        drm_crtc_id: u32,
        geometry: PrimaryPlaneGeometry,
        cursor: Option<&CursorPlaneCandidate>,
        has_overlays: bool,
        has_primary_color_pipeline: bool,
        primary_is_yuv: bool,
        primary_blend_mode: Option<u64>,
        primary_format_modifier: Option<(DrmFourcc, u64)>,
        now: Instant,
    ) -> Option<AsyncFlipBlock> {
        let Some(gate) = self.async_flip_gate(
            drm_crtc_id,
            geometry,
            cursor,
            has_overlays,
            has_primary_color_pipeline,
            primary_is_yuv,
            primary_blend_mode,
            primary_format_modifier,
            now,
        ) else {
            return Some(AsyncFlipBlock::Capability);
        };
        async_flip_block_reason(&gate)
    }

    #[allow(clippy::too_many_arguments)]
    fn async_flip_allowed(
        &self,
        drm_crtc_id: u32,
        geometry: PrimaryPlaneGeometry,
        cursor: Option<&CursorPlaneCandidate>,
        has_overlays: bool,
        has_primary_color_pipeline: bool,
        primary_is_yuv: bool,
        primary_blend_mode: Option<u64>,
        primary_format_modifier: Option<(DrmFourcc, u64)>,
        now: Instant,
    ) -> bool {
        self.async_flip_block(
            drm_crtc_id,
            geometry,
            cursor,
            has_overlays,
            has_primary_color_pipeline,
            primary_is_yuv,
            primary_blend_mode,
            primary_format_modifier,
            now,
        )
        .is_none()
    }

    pub(super) fn requested_render_geometry(&self, drm_crtc_id: u32) -> PrimaryPlaneGeometry {
        let output = self
            .output(drm_crtc_id)
            .expect("missing DRM output pipeline for submit");
        if let Some(pending) = output.pending_modeset {
            return pending.geometry;
        }
        let buffer = output.render_buffer();
        let crtc = output.crtc_bounds();
        primary_plane_geometry_scaled(
            u64::from(buffer.width.max(0) as u32),
            u64::from(buffer.height.max(0) as u32),
            u64::from(crtc.width.max(0) as u32),
            u64::from(crtc.height.max(0) as u32),
        )
    }

    fn commit_async_primary_plane(
        &mut self,
        drm_crtc_id: u32,
        plane: PrimaryPlaneProps,
        fb: FbId,
        fence: Option<&OwnedFd>,
        damage_rects: Option<&Vec<ModeRect>>,
        submission_id: u64,
    ) -> std::io::Result<Option<u64>> {
        let can_program_fence = plane.in_fence_fd.is_some()
            && self
                .output(drm_crtc_id)
                .is_some_and(|output| output.allow_in_fence_fd);
        if async_fence_plan(fence.is_some(), can_program_fence) == AsyncFencePlan::CpuWait {
            if let Some(fence) = fence {
                self.wait_fence_dup(fence, "fence before an async page flip without IN_FENCE_FD");
            }
        }
        let programmed_fence = match async_fence_plan(fence.is_some(), can_program_fence) {
            AsyncFencePlan::Program => fence.map(|fence| fence.as_raw_fd()),
            AsyncFencePlan::None | AsyncFencePlan::CpuWait => None,
        };
        let (damage, mut damage_blob_guard) = match damage_rects {
            None => (None, None),
            Some(rects) if rects.is_empty() || plane.fb_damage_clips.is_none() => (Some(0), None),
            Some(rects) => {
                match self
                    .fd
                    .kms()
                    .create_blob_slice(rects)
                    .map(|id| u64::from(id.raw()))
                {
                    Ok(blob_id) => {
                        let guard = Some(PropertyBlobGuard::new(self.fd.clone(), blob_id));
                        (Some(blob_id), guard)
                    }
                    Err(error) => {
                        log::debug!("async page flip omitted FB_DAMAGE_CLIPS: {error}");
                        (None, None)
                    }
                }
            }
        };
        let changes = build_async_flip_request(plane, fb, programmed_fence, damage);
        self.fd
            .kms()
            .atomic_commit(&changes, async_page_flip_flags(), submission_id)?;
        Ok(damage_blob_guard
            .as_mut()
            .and_then(PropertyBlobGuard::disarm))
    }

    fn prepare_drr_step_up_blob(
        &self,
        drm_crtc_id: u32,
        pending_modeset: bool,
    ) -> Option<(PropId, PropertyBlobGuard)> {
        if pending_modeset {
            return None;
        }
        let output = self.output(drm_crtc_id)?;
        if output.drr.pending_step_down != Some(false) {
            return None;
        }
        let mode_id_prop = output.in_use.crtc.mode_id_prop?;
        match self
            .fd
            .kms()
            .create_blob_typed(output.drm_mode.raw())
            .map(|id| u64::from(id.raw()))
        {
            Ok(blob_id) => Some((mode_id_prop, PropertyBlobGuard::new(self.fd.clone(), blob_id))),
            Err(error) => {
                log::warn!("drm drr step-up: failed to create MODE_ID blob: {error}");
                None
            }
        }
    }

    fn commit_with_optional_drr_step_up(
        &mut self,
        drm_crtc_id: u32,
        mut changes: AtomicReq,
        flags: AtomicCommitFlags,
        submission_id: u64,
        pending_modeset: bool,
    ) -> (std::io::Result<()>, Option<PropertyBlobGuard>) {
        let mut drr_blob_guard = None;
        let base_changes = if let Some((mode_id_prop, guard)) =
            self.prepare_drr_step_up_blob(drm_crtc_id, pending_modeset)
        {
            let base = changes.clone();
            let crtc = self.output(drm_crtc_id).unwrap().in_use.crtc.handle;
            let blob_id = guard.id().expect("drr mode blob id");
            changes.set(crtc, mode_id_prop, blob_id);
            drr_blob_guard = Some(guard);
            Some(base)
        } else {
            None
        };
        let mut result = self.fd.kms().atomic_commit(&changes, flags, submission_id);
        if let Err(ref error) = result {
            if let Some(guard) = drr_blob_guard.take() {
                drop(guard);
                if matches!(error.raw_os_error(), Some(libc::EINVAL | libc::ERANGE)) {
                    if let Some(output) = self.output_mut(drm_crtc_id) {
                        output.drr.on_fastset_commit_failed(false);
                    }
                    if let Some(retry_changes) = base_changes {
                        result = self
                            .fd
                            .kms()
                            .atomic_commit(&retry_changes, flags, submission_id);
                    }
                }
            }
        }
        (result, drr_blob_guard)
    }

    fn finish_drr_step_up_blob(
        &mut self,
        drm_crtc_id: u32,
        drr_blob_guard: Option<PropertyBlobGuard>,
    ) {
        let Some(mut guard) = drr_blob_guard else {
            return;
        };
        let new_blob_id = guard.disarm().expect("drr mode blob id");
        let retired = {
            let output = self.output_mut(drm_crtc_id).unwrap();
            let previous = output.in_use.crtc.owned_mode_blob_id.replace(new_blob_id);
            output.drr.stepped_down = false;
            output.drr.pending_step_down = None;
            retired_mode_blob(previous, new_blob_id)
        };
        if let Some(blob) = retired {
            self.fd.destroy_blob_u64(blob);
        }
    }

    fn note_async_flip_rejected(&mut self, drm_crtc_id: u32, error: &std::io::Error) {
        let Some(output) = self.output_mut(drm_crtc_id) else {
            return;
        };
        output.async_flip_rejections = output.async_flip_rejections.saturating_add(1);
        let count = output.async_flip_rejections;
        if log_async_flip_rejection(count) {
            log::debug!(
                "async page flip rejected on {} (attempt {count}): {error}",
                output.output_name()
            );
        }
    }

    fn note_successful_commit(
        &mut self,
        drm_crtc_id: u32,
        geometry: Option<PrimaryPlaneGeometry>,
        cursor: Option<&CursorPlaneCandidate>,
        kind: CommittedFramebufferKind,
    ) {
        let Some(output) = self.output_mut(drm_crtc_id) else {
            return;
        };
        if geometry.is_some() {
            output.committed_primary_geometry = geometry;
        }
        output.committed_cursor = Some(recorded_cursor(cursor));
        output.committed_vrr_enabled = Some(output.in_use.crtc.vrr_enabled);
        if output.committed_fb_kind != Some(kind) {
            log::debug!("{}: primary plane now shows {}", output.output_name(), kind.label());
            output.committed_fb_kind = Some(kind);
        }
    }

    fn submit_render_buffer(
        &mut self,
        drm_crtc_id: u32,
        render_completion: &crate::render::gles::RenderCompletion,
        damage: &DamageRegion,
        physical_damage: Option<&DamageRegion>,
        history_damage: &DamageRegion,
        output_id: Option<OutputId>,
        scene: Vec<SceneItemState>,
        in_frame_surfaces: Vec<SurfaceKey>,
        surface_revisions: Vec<(SurfaceKey, u64)>,
        presentation_feedbacks: Vec<SubmissionPresentationFeedback>,
        mut cursor_plane: Option<CursorPlaneCandidate>,
        release_tokens: Vec<BufferReleaseToken>,
        effects: Vec<RecordedEffectState>,
        scene_build_duration: Duration,
        render_started_at: Instant,
        protected: bool,
        async_flip: bool,
        overlays: Vec<PlannedOverlay>,
    ) -> std::io::Result<SubmittedFrameRegistration> {
        // One clock read for every content-type decision of this submission: the async
        // gate, the attempt loop and the colour changes must agree on whether a write is due.
        let now = Instant::now();
        let (primary_plane, fb, crtc, output_bounds, crtc_bounds, buf_size) = {
            let output = self
                .output(drm_crtc_id)
                .expect("missing DRM output pipeline for submit");
            let (primary_plane, _) = output.in_use.primary_plane();
            let buf = output.render_buffer();
            (
                primary_plane.commit_props(),
                buf.drm_fb.id(),
                output.in_use.crtc.handle,
                output.output_bounds(),
                output.crtc_bounds(),
                (buf.width, buf.height),
            )
        };
        let rects = if let Some(phys) = physical_damage {
            fb_damage_clips_rects(phys, crtc_bounds, buf_size)
        } else {
            fb_damage_clips_rects(damage, output_bounds, buf_size)
        };
        let (
            primary_wants_damage_clips,
            overlay_wants,
            want_damage_clips,
            want_in_fence,
            pending_modeset,
            crtc_commit,
            detached_planes,
            detached_overlay_planes,
            committed_primary_blend_mode,
            committed_overlay_blend_modes,
            primary_format_modifier,
        ) = {
            let output = self.output(drm_crtc_id).unwrap();
            let pending_modeset = output.pending_modeset;
            let crtc_commit = pending_modeset
                .and_then(|pending| pending.crtc)
                .map(|crtc_state| PendingCrtcCommit {
                    crtc: output.in_use.crtc.handle,
                    active_prop: output.in_use.crtc.active_prop,
                    mode_id_prop: output.in_use.crtc.mode_id_prop,
                    connector: output.in_use.connector.handler,
                    connector_crtc_prop: output.in_use.connector.crtc_id_prop,
                    mode_blob_id: crtc_state.mode_blob_id,
                    link_status_good: output.in_use.connector.link_status_reset(),
                });
            let borrowed_cursor_handle = output
                .in_use
                .borrowed_cursor_overlay_plane()
                .map(|p| p.handle);
            let detached_planes = if pending_modeset.is_some() {
                stale_non_primary_planes(&output.in_use, crtc_commit.is_some())
                    .into_iter()
                    .filter(|(handle, _, _)| Some(*handle) != borrowed_cursor_handle)
                    .collect()
            } else {
                Vec::new()
            };
            let detached_overlay_planes = overlay_planes_to_detach(output, &overlays);
            let primary_wants_damage_clips = ENABLE_DAMAGE
                && output.allow_fb_damage_clips
                && primary_plane.fb_damage_clips.is_some()
                && !rects.is_empty();
            let overlay_wants: Vec<bool> = overlays
                .iter()
                .map(|overlay| {
                    overlay_can_send_damage_clips(
                        output.allow_fb_damage_clips,
                        overlay.plane_props.fb_damage_clips.is_some(),
                        &output.committed_overlay_states,
                        overlay.plane_props.handle,
                        overlay.surface_key,
                        overlay.geometry,
                        !overlay.damage_rects.is_empty(),
                    )
                })
                .collect();
            let want_damage_clips =
                primary_wants_damage_clips || overlay_wants.iter().any(|&wants| wants);
            let cursor_has_in_fence = cursor_plane.as_ref().is_some_and(|c| {
                !c.completion.used_blocking_fallback
                    && c.completion.in_fence_fd.is_some()
                    && output
                        .in_use
                        .effective_cursor_plane()
                        .is_some_and(|p| p.in_fence_fd.is_some())
            });
            (
                primary_wants_damage_clips,
                overlay_wants,
                want_damage_clips,
                output.allow_in_fence_fd
                    && ((primary_plane.in_fence_fd.is_some()
                        && render_completion.in_fence_fd.is_some())
                        || overlays.iter().any(|o| {
                            o.acquire_fence.is_some() && o.plane_props.in_fence_fd.is_some()
                        })
                        || cursor_has_in_fence),
                pending_modeset,
                crtc_commit,
                detached_planes,
                detached_overlay_planes,
                output.committed_primary_blend_mode,
                output.committed_overlay_blend_modes.clone(),
                output
                    .render_buffer()
                    .bo
                    .dmabuf()
                    .map(|d| (d.format.drm, d.modifier.0)),
            )
        };
        let desired_blend = primary_plane.pixel_blend_mode_premultiplied;
        let requested_geometry = self.requested_render_geometry(drm_crtc_id);
        let committed_primary_geometry = self
            .output(drm_crtc_id)
            .and_then(|o| o.committed_primary_geometry);
        if async_flip {
            if self.async_flip_allowed(
                drm_crtc_id,
                requested_geometry,
                cursor_plane.as_ref(),
                !overlays.is_empty(),
                false,
                false,
                desired_blend,
                primary_format_modifier,
                now,
            ) {
                let use_damage_rects = ENABLE_DAMAGE
                    && self
                        .output(drm_crtc_id)
                        .is_some_and(|output| output.allow_fb_damage_clips)
                    && !rects.is_empty();
                let empty_damage = Vec::new();
                let damage_rects = primary_plane
                    .fb_damage_clips
                    .is_some()
                    .then_some(if use_damage_rects { &rects } else { &empty_damage });
                let submission_id = self
                    .output_mut(drm_crtc_id)
                    .unwrap()
                    .allocate_submission_id();
                let commit_started_at = Instant::now();
                match self.commit_async_primary_plane(
                    drm_crtc_id,
                    primary_plane,
                    fb,
                    render_completion.in_fence_fd.as_ref(),
                    damage_rects,
                    submission_id,
                ) {
                    Ok(damage_blob) => {
                        self.note_successful_commit(
                            drm_crtc_id,
                            Some(requested_geometry),
                            cursor_plane.as_ref(),
                            CommittedFramebufferKind::RenderBuffer,
                        );
                        if let Some(output) = self.output_mut(drm_crtc_id) {
                            output.committed_direct_scanout_surface = None;
                            output.committed_underlay_test_key = None;
                            output.committed_underlay_primary_fourcc = None;
                            output.committed_overlay_states.clear();
                            output.committed_primary_blend_mode = desired_blend;
                            let primary_format_modifier = output
                                .render_buffer()
                                .bo
                                .dmabuf()
                                .map(|d| (d.format.drm, d.modifier.0));
                            output.committed_primary_format_modifier = primary_format_modifier;
                            let primary_fourcc = primary_format_modifier.map(|(f, _)| f);
                            set_active_planes(
                                output,
                                primary_fourcc.map(|f| (primary_plane.handle.raw(), f)),
                                &[],
                                cursor_plane.is_some(),
                            );
                        }
                        let submitted_at = Instant::now();
                        let render_submit_duration =
                            commit_started_at.saturating_duration_since(render_started_at);
                        let commit_duration =
                            submitted_at.saturating_duration_since(commit_started_at);
                        let buffer_index = self.output(drm_crtc_id).unwrap().render_buffer_index();
                        let submission = self.output(drm_crtc_id).unwrap().build_submission(
                            submission_id,
                            output_id,
                            scene,
                            in_frame_surfaces,
                            surface_revisions,
                            presentation_feedbacks.clone(),
                            false,
                            effects,
                            scene_build_duration,
                            render_submit_duration,
                            commit_duration,
                            submitted_at,
                            protected,
                            true,
                        );
                        let in_frame_surfaces = submission.in_frame_surfaces.clone();
                        self.output_mut(drm_crtc_id).unwrap().mark_frame_submitted(
                            SubmittedFrame::Composited {
                                buffer_index,
                                damage: history_damage.clone(),
                                submission,
                                damage_blobs: damage_blob.into_iter().collect(),
                                cursor_slot: cursor_plane.map(|cursor| cursor.slot),
                                release_tokens,
                                overlay_fbs: Vec::new(),
                            },
                        );
                        return Ok(SubmittedFrameRegistration {
                            in_frame_surfaces,
                            submission_id,
                            output_id,
                            zero_copy: false,
                            presentation_feedbacks,
                            async_flip: true,
                            is_modeset: false,
                            hdr_rejected: false,
                        });
                    }
                    Err(error) => self.note_async_flip_rejected(drm_crtc_id, &error),
                }
            }
        }
        let writes_content_type = self
            .output(drm_crtc_id)
            .is_some_and(|output| output.content_type_update(now).is_some());
        let pending_hdr_update = self
            .output(drm_crtc_id)
            .and_then(|output| output.hdr_update());
        let writes_hdr = pending_hdr_update.is_some();
        let mut color_einval = OptionalColorEinval::default();
        let mut last_error = None;

        let render_fence_present = render_completion.in_fence_fd.is_some();
        let cursor_fence_present = cursor_plane.as_ref().is_some_and(|cursor| {
            !cursor.completion.used_blocking_fallback && cursor.completion.in_fence_fd.is_some()
        });
        let mut waited_dropped_fence = false;
        let mut waited_cursor_fence = false;
        let mut waited_overlay_fences = vec![false; overlays.len()];
        for attempt in render_commit_attempts(
            want_damage_clips,
            want_in_fence,
            writes_content_type,
            writes_hdr,
        ) {
            let (wait_render, wait_cursor) =
                dropped_in_fence_wait(attempt.in_fence, render_fence_present, cursor_fence_present);
            if wait_render && !waited_dropped_fence {
                waited_dropped_fence = true;
                if let Some(fence) = render_completion.in_fence_fd.as_ref() {
                    self.wait_fence_dup(
                        fence,
                        "render fence before a KMS commit without IN_FENCE_FD",
                    );
                }
            }
            if wait_cursor && !waited_cursor_fence {
                waited_cursor_fence = true;
                if let Some(fence) = cursor_plane
                    .as_ref()
                    .and_then(|cursor| cursor.completion.in_fence_fd.as_ref())
                {
                    self.wait_fence_dup(
                        fence,
                        "cursor render fence before a KMS commit without IN_FENCE_FD",
                    );
                }
            }
            for (idx, overlay) in overlays.iter().enumerate() {
                if !waited_overlay_fences[idx]
                    && (!attempt.in_fence || overlay.plane_props.in_fence_fd.is_none())
                {
                    waited_overlay_fences[idx] = true;
                    if let Some(fence) = overlay.acquire_fence.as_ref() {
                        self.wait_fence_dup(
                            fence,
                            "overlay acquire fence before a KMS commit without IN_FENCE_FD",
                        );
                    }
                }
            }
            let mut changes = AtomicReq::new();
            let in_fence_fd = Some(if attempt.in_fence {
                render_completion
                    .in_fence_fd
                    .as_ref()
                    .map(|fd| fd.as_raw_fd() as i64)
                    .unwrap_or(-1)
            } else {
                -1
            });
            let mut damage_blob_guards: Vec<PropertyBlobGuard> = Vec::new();
            let damage_clips = if primary_wants_damage_clips && attempt.damage_clips {
                if let Ok(blob_id) = self
                    .fd
                    .kms()
                    .create_blob_slice(&rects)
                    .map(|id| u64::from(id.raw()))
                {
                    damage_blob_guards.push(PropertyBlobGuard::new(self.fd.clone(), blob_id));
                    Some(blob_id)
                } else {
                    log::warn!(
                        "drm submit_render_buffer: failed to create FB_DAMAGE_CLIPS blob, falling back to Blob(0)"
                    );
                    Some(0)
                }
            } else {
                Some(0)
            };
            stage_plane_commit(
                &mut changes,
                &PlaneCommit::Attach {
                    props: primary_plane,
                    crtc: Some(crtc),
                    fb: Some(fb),
                    geometry: composited_primary_geometry_to_stage(
                        pending_modeset.map(|p| p.geometry),
                        committed_primary_geometry,
                        requested_geometry,
                    ),
                    in_fence_fd,
                    damage_clips,
                    hotspot: None,
                    color_encoding: None,
                    color_range: None,
                    pixel_blend_mode: if pending_modeset.is_some()
                        || committed_primary_blend_mode != desired_blend
                    {
                        desired_blend
                    } else {
                        None
                    },
                },
            );
            let mut plane_color_blobs = match stage_color_pipeline(
                &self.fd,
                &mut changes,
                primary_plane.handle,
                primary_plane.color_pipeline,
                None,
            ) {
                Ok(blobs) => blobs,
                Err(error) => {
                    self.wait_cursor_render_from(cursor_plane.take());
                    return Err(error);
                }
            };
            if let Some(pending) = pending_modeset {
                if let Some(setting) = self
                    .output(drm_crtc_id)
                    .and_then(|output| output.scanout_max_bpc)
                {
                    changes.set(setting.connector, setting.property, setting.bits);
                }
                if pending_modeset_scope(pending.crtc.is_some())
                    == PendingModesetScope::PlaneCrtcConnector
                {
                    if let Some(commit) = crtc_commit {
                        append_pending_crtc_properties(&mut changes, commit);
                    }
                }
                for &(handle, fb_id, crtc_id) in &detached_planes {
                    if !overlays.iter().any(|o| o.plane_props.handle == handle) {
                        stage_plane_commit(
                            &mut changes,
                            &PlaneCommit::Detach { handle, fb_id, crtc_id },
                        );
                    }
                }
            }
            for (idx, overlay) in overlays.iter().enumerate() {
                let overlay_in_fence_fd = if attempt.in_fence {
                    overlay
                        .acquire_fence
                        .as_ref()
                        .map(|fd| fd.as_raw_fd() as i64)
                        .or(Some(-1))
                } else {
                    Some(-1)
                };
                let overlay_damage_clips = if overlay_wants[idx] && attempt.damage_clips {
                    if let Ok(blob_id) = self
                        .fd
                        .kms()
                        .create_blob_slice(&overlay.damage_rects)
                        .map(|id| u64::from(id.raw()))
                    {
                        damage_blob_guards.push(PropertyBlobGuard::new(self.fd.clone(), blob_id));
                        Some(blob_id)
                    } else {
                        log::warn!(
                            "drm submit_render_buffer: failed to create overlay FB_DAMAGE_CLIPS blob, falling back to Blob(0)"
                        );
                        Some(0)
                    }
                } else {
                    Some(0)
                };
                let desired_overlay_blend = overlay.pixel_blend_mode;
                stage_plane_commit(
                    &mut changes,
                    &PlaneCommit::Attach {
                        props: overlay.plane_props,
                        crtc: Some(crtc),
                        fb: Some(overlay.framebuffer.id()),
                        geometry: Some(overlay.geometry),
                        in_fence_fd: overlay_in_fence_fd,
                        damage_clips: overlay_damage_clips,
                        hotspot: None,
                        color_encoding: overlay.color_encoding,
                        color_range: overlay.color_range,
                        pixel_blend_mode: if pending_modeset.is_some()
                            || committed_overlay_blend_modes
                                .get(&overlay.plane_props.handle)
                                .copied()
                                != desired_overlay_blend
                        {
                            desired_overlay_blend
                        } else {
                            None
                        },
                    },
                );
                match stage_color_pipeline(
                    &self.fd,
                    &mut changes,
                    overlay.plane_props.handle,
                    overlay.plane_props.color_pipeline,
                    overlay.color_pipeline.as_ref(),
                ) {
                    Ok(blobs) => plane_color_blobs.extend(blobs),
                    Err(error) => {
                        self.wait_cursor_render_from(cursor_plane.take());
                        return Err(error);
                    }
                }
            }
            for &(handle, fb_id, crtc_id) in &detached_overlay_planes {
                stage_plane_commit(&mut changes, &PlaneCommit::Detach { handle, fb_id, crtc_id });
            }
            self.append_cursor_plane_changes_with_in_fence(
                drm_crtc_id,
                &mut changes,
                cursor_plane.as_ref(),
                attempt.in_fence,
            );

            let color_blobs = match self.append_output_color_changes(
                drm_crtc_id,
                &mut changes,
                attempt.hdr,
                attempt.content_type,
                now,
            ) {
                Ok(blobs) => blobs,
                Err(error) => {
                    self.wait_cursor_render_from(cursor_plane.take());
                    return Err(error);
                }
            };
            if let Err(error) = self.append_output_vrr_change(drm_crtc_id, &mut changes) {
                self.wait_cursor_render_from(cursor_plane.take());
                return Err(error);
            }

            let commit_flags = render_buffer_commit_flags(
                pending_modeset.is_some()
                    || color_blobs.hdr_applied.is_some()
                    || color_blobs.content_type_applied.is_some(),
            );
            let submission_id = self
                .output_mut(drm_crtc_id)
                .unwrap()
                .allocate_submission_id();
            let commit_started_at = Instant::now();
            let (commit_result, drr_blob_guard) = self.commit_with_optional_drr_step_up(
                drm_crtc_id,
                changes,
                commit_flags,
                submission_id,
                pending_modeset.is_some(),
            );
            match commit_result {
                Ok(()) => {
                    self.finish_drr_step_up_blob(drm_crtc_id, drr_blob_guard);
                    let damage_blobs: Vec<u64> = damage_blob_guards
                        .iter_mut()
                        .filter_map(PropertyBlobGuard::disarm)
                        .collect();
                    let submitted_at = Instant::now();
                    let render_submit_duration =
                        commit_started_at.saturating_duration_since(render_started_at);
                    let commit_duration = submitted_at.saturating_duration_since(commit_started_at);
                    let content_type_landed = color_einval.content_type_rejected(attempt);
                    let hdr_landed = color_einval.hdr_rejected(attempt);
                    self.finish_output_color_commit(drm_crtc_id, color_blobs);
                    if einval_counts_as_content_type_rejection(content_type_landed, commit_flags) {
                        self.note_content_type_rejected(drm_crtc_id);
                    }
                    let mut hdr_rejected = false;
                    if hdr_landed {
                        match pending_hdr_update {
                            Some(ProgrammedHdr::On(_)) => {
                                self.note_hdr_rejected(
                                    drm_crtc_id,
                                    "atomic commit rejected HDR properties with EINVAL",
                                );
                                hdr_rejected = true;
                            }
                            Some(ProgrammedHdr::Off) => {
                                let blob_to_destroy =
                                    self.output_mut(drm_crtc_id).and_then(|output| {
                                        output.programmed_hdr = Some(ProgrammedHdr::Off);
                                        output.hdr_kms_rejected = true;
                                        output.held_hdr_blob.take().map(|b| b.id)
                                    });
                                if let Some(blob_id) = blob_to_destroy {
                                    self.fd.destroy_blob_u64(blob_id);
                                }
                            }
                            None => {}
                        }
                    }
                    if want_damage_clips && !attempt.damage_clips {
                        log::warn!(
                            "drm submit_render_buffer: driver rejected FB_DAMAGE_CLIPS on {}, disabling output damage clips",
                            self.driver.name
                        );
                        self.output_mut(drm_crtc_id).unwrap().allow_fb_damage_clips = false;
                    }
                    if rejected_explicit_kms_sync(want_in_fence, attempt.in_fence) {
                        log::warn!(
                            "drm submit_render_buffer: driver rejected IN_FENCE_FD on {}, disabling explicit KMS in-fences",
                            self.driver.name
                        );
                        let output = self.output_mut(drm_crtc_id).unwrap();
                        output.allow_in_fence_fd = false;
                        output.render_sync_mode = RenderSyncMode::BlockingFinishFallback;
                    }
                    if let Some(pending) = pending_modeset {
                        let retired = pending.crtc.and_then(|crtc_state| {
                            let output = self.output_mut(drm_crtc_id).unwrap();
                            let previous = output
                                .in_use
                                .crtc
                                .owned_mode_blob_id
                                .replace(crtc_state.mode_blob_id);
                            output.in_use.crtc.active = true;
                            if let Some(ls) = output.in_use.connector.link_status.as_mut() {
                                ls.is_bad = false;
                            }
                            retired_mode_blob(previous, crtc_state.mode_blob_id)
                        });
                        let prior_retiring = {
                            let output = self.output_mut(drm_crtc_id).unwrap();
                            output.pending_modeset = None;
                            output.scanout_backoff.clear();
                            output.underlay_backoff.clear();
                            output.committed_drm_mode = output.drm_mode;
                            output.committed_configured_mode = output.configured_mode.clone();
                            output.committed_scanout_max_bpc = output.scanout_max_bpc;
                            if let Some(retired) = output.retired_mode.take() {
                                output.retiring_mode_buffers.replace(retired.buffers)
                            } else {
                                None
                            }
                        };
                        if prior_retiring.is_some() {
                            self.renderer.make_current();
                        }
                        drop(prior_retiring);
                        self.scanout_feedback_dirty = true;
                        if let Some(blob) = retired {
                            self.fd.destroy_blob_u64(blob);
                        }
                    }
                    self.note_successful_commit(
                        drm_crtc_id,
                        Some(
                            pending_modeset
                                .map(|p| p.geometry)
                                .unwrap_or(requested_geometry),
                        ),
                        cursor_plane.as_ref(),
                        CommittedFramebufferKind::RenderBuffer,
                    );
                    let committed_overlay_planes: Vec<PlaneId> = overlays
                        .iter()
                        .map(|overlay| overlay.plane_props.handle)
                        .collect();
                    let last_overlay_surface_keys: Vec<SurfaceKey> =
                        overlays.iter().map(|overlay| overlay.surface_key).collect();
                    let committed_overlay_states: Vec<(PlaneId, SurfaceKey, PrimaryPlaneGeometry)> =
                        overlays
                            .iter()
                            .map(|overlay| {
                                (overlay.plane_props.handle, overlay.surface_key, overlay.geometry)
                            })
                            .collect();
                    let committed_overlay_blend_updates: Vec<(PlaneId, u64)> = overlays
                        .iter()
                        .filter_map(|overlay| {
                            overlay
                                .pixel_blend_mode
                                .map(|blend| (overlay.plane_props.handle, blend))
                        })
                        .collect();
                    let active_overlay_planes: Vec<(u32, DrmFourcc)> = overlays
                        .iter()
                        .map(|overlay| (overlay.plane_props.handle.raw(), overlay.fourcc))
                        .collect();
                    let overlay_fbs: Vec<ExternalScanoutFb> = overlays
                        .into_iter()
                        .map(|overlay| ExternalScanoutFb {
                            framebuffer: overlay.framebuffer,
                            release_token: overlay.release_token,
                        })
                        .collect();
                    {
                        let output = self.output_mut(drm_crtc_id).unwrap();
                        output.committed_overlay_planes = committed_overlay_planes;
                        output.last_overlay_surface_keys = last_overlay_surface_keys;
                        output.committed_overlay_states = committed_overlay_states;
                        for (handle, blend) in committed_overlay_blend_updates {
                            output.committed_overlay_blend_modes.insert(handle, blend);
                        }
                        output.committed_direct_scanout_surface = None;
                        output.committed_underlay_test_key = None;
                        output.committed_underlay_primary_fourcc = None;
                        output.committed_primary_color_pipeline = false;
                        output.committed_primary_is_yuv = false;
                        output.committed_primary_blend_mode = desired_blend;
                        let primary_format_modifier = output
                            .render_buffer()
                            .bo
                            .dmabuf()
                            .map(|d| (d.format.drm, d.modifier.0));
                        output.committed_primary_format_modifier = primary_format_modifier;
                        let primary_fourcc = primary_format_modifier.map(|(f, _)| f);
                        set_active_planes(
                            output,
                            primary_fourcc.map(|f| (primary_plane.handle.raw(), f)),
                            &active_overlay_planes,
                            cursor_plane.is_some(),
                        );
                    }
                    let buffer_index = self.output(drm_crtc_id).unwrap().render_buffer_index();
                    let submission = self.output(drm_crtc_id).unwrap().build_submission(
                        submission_id,
                        output_id,
                        scene,
                        in_frame_surfaces,
                        surface_revisions,
                        presentation_feedbacks.clone(),
                        false,
                        effects,
                        scene_build_duration,
                        render_submit_duration,
                        commit_duration,
                        submitted_at,
                        protected,
                        false,
                    );
                    let in_frame_surfaces = submission.in_frame_surfaces.clone();
                    self.output_mut(drm_crtc_id).unwrap().mark_frame_submitted(
                        SubmittedFrame::Composited {
                            buffer_index,
                            damage: history_damage.clone(),
                            submission,
                            damage_blobs,
                            cursor_slot: cursor_plane.map(|cursor| cursor.slot),
                            release_tokens,
                            overlay_fbs,
                        },
                    );
                    return Ok(SubmittedFrameRegistration {
                        in_frame_surfaces,
                        submission_id,
                        output_id,
                        zero_copy: false,
                        presentation_feedbacks,
                        async_flip: false,
                        is_modeset: commit_flags.contains(AtomicCommitFlags::ALLOW_MODESET),
                        hdr_rejected,
                    });
                }
                Err(error) => {
                    let content_type_written = color_blobs.content_type_applied.is_some();
                    let hdr_written = color_blobs.hdr_applied.is_some();
                    drop(plane_color_blobs);
                    drop(color_blobs);
                    drop(damage_blob_guards);
                    let einval = error.raw_os_error() == Some(libc::EINVAL);
                    if einval {
                        color_einval.record(attempt, content_type_written, hdr_written);
                    }
                    let retryable = einval
                        && (content_type_written
                            || hdr_written
                            || (want_damage_clips && attempt.damage_clips)
                            || (want_in_fence && attempt.in_fence));
                    if retryable {
                        log::warn!(
                            "drm submit_render_buffer: atomic commit rejected optional props (damage_clips={}, in_fence={}, content_type={}, hdr={}) on {}: {:?}",
                            attempt.damage_clips,
                            attempt.in_fence,
                            content_type_written,
                            hdr_written,
                            self.driver.name,
                            error
                        );
                        last_error = Some(error);
                        continue;
                    }
                    self.wait_cursor_render_from(cursor_plane.take());
                    return Err(error);
                }
            }
        }

        let Some(error) = last_error else {
            self.wait_cursor_render_from(cursor_plane.take());
            return Err(std::io::Error::other("no atomic commit attempt executed"));
        };
        self.wait_cursor_render_from(cursor_plane.take());
        Err(error)
    }

    fn submit_direct_scanout(
        &mut self,
        drm_crtc_id: u32,
        candidate: DirectScanoutCandidate,
        output_id: Option<OutputId>,
        scene: Vec<SceneItemState>,
        in_frame_surfaces: Vec<SurfaceKey>,
        surface_revisions: Vec<(SurfaceKey, u64)>,
        presentation_feedbacks: Vec<SubmissionPresentationFeedback>,
        cursor_plane: &mut Option<CursorPlaneCandidate>,
        cursor_release_tokens: Vec<BufferReleaseToken>,
        scene_build_duration: Duration,
        _render_started_at: Instant,
        async_flip: bool,
    ) -> Result<SubmittedFrameRegistration, DirectScanoutSubmitError> {
        // One clock read for this scanout submission, shared by its async gate and colour changes.
        let now = Instant::now();
        let (primary_plane, crtc) = {
            let output = self
                .output(drm_crtc_id)
                .expect("missing DRM output pipeline for scanout");
            let (primary_plane, _) = output.in_use.primary_plane();
            (primary_plane.commit_props(), output.in_use.crtc.handle)
        };
        let primary_allows_in_fence_fd = primary_plane.in_fence_fd.is_some()
            && self
                .output(drm_crtc_id)
                .is_some_and(|output| output.allow_in_fence_fd);
        let scanout_geometry = primary_plane_geometry_scaled(
            u64::from(candidate.buffer_size.0),
            u64::from(candidate.buffer_size.1),
            candidate.bounds.width as u64,
            candidate.bounds.height as u64,
        );
        let acquire_fence =
            resolve_scanout_acquire_fence(&candidate.sync.acquire, primary_allows_in_fence_fd)
                .map_err(DirectScanoutSubmitError::ExportFence)?;
        let mut cursor_plane = cursor_plane.take();
        let desired_blend = candidate.pixel_blend_mode;
        if async_flip
            && self.async_flip_allowed(
                drm_crtc_id,
                scanout_geometry,
                cursor_plane.as_ref(),
                false,
                candidate.color_pipeline.is_some(),
                candidate.color_encoding.is_some(),
                desired_blend,
                Some((candidate.fourcc, candidate.modifier)),
                now,
            )
        {
            let empty_damage = Vec::new();
            let damage_rects = primary_plane
                .fb_damage_clips
                .is_some()
                .then_some(&empty_damage);
            let submission_id = self
                .output_mut(drm_crtc_id)
                .unwrap()
                .allocate_submission_id();
            let commit_started_at = Instant::now();
            match self.commit_async_primary_plane(
                drm_crtc_id,
                primary_plane,
                candidate.framebuffer.id(),
                acquire_fence.as_fd(),
                damage_rects,
                submission_id,
            ) {
                Ok(_) => {
                    self.note_successful_commit(
                        drm_crtc_id,
                        Some(scanout_geometry),
                        cursor_plane.as_ref(),
                        CommittedFramebufferKind::DirectScanout,
                    );
                    if let Some(output) = self.output_mut(drm_crtc_id) {
                        output.committed_direct_scanout_surface = Some(candidate.surface_key);
                        output.committed_underlay_test_key = None;
                        output.committed_underlay_primary_fourcc = None;
                        output.committed_overlay_states.clear();
                        output.committed_primary_blend_mode = desired_blend;
                        output.committed_primary_format_modifier =
                            Some((candidate.fourcc, candidate.modifier));
                        set_active_planes(
                            output,
                            Some((primary_plane.handle.raw(), candidate.fourcc)),
                            &[],
                            cursor_plane.is_some(),
                        );
                    }
                    let submitted_at = Instant::now();
                    let render_submit_duration = Duration::ZERO;
                    let commit_duration = submitted_at.saturating_duration_since(commit_started_at);
                    let submission = self.output(drm_crtc_id).unwrap().build_submission(
                        submission_id,
                        output_id,
                        scene,
                        in_frame_surfaces,
                        surface_revisions,
                        presentation_feedbacks.clone(),
                        true,
                        Vec::new(),
                        scene_build_duration,
                        render_submit_duration,
                        commit_duration,
                        submitted_at,
                        false,
                        true,
                    );
                    let in_frame_surfaces = submission.in_frame_surfaces.clone();
                    self.output_mut(drm_crtc_id).unwrap().mark_frame_submitted(
                        SubmittedFrame::DirectScanout {
                            submission,
                            scanout: ExternalScanoutFb {
                                framebuffer: candidate.framebuffer,
                                release_token: candidate.release_token,
                            },
                            damage_blobs: Vec::new(),
                            cursor_slot: cursor_plane.map(|cursor| cursor.slot),
                            cursor_release_tokens,
                        },
                    );
                    return Ok(SubmittedFrameRegistration {
                        in_frame_surfaces,
                        submission_id,
                        output_id,
                        zero_copy: true,
                        presentation_feedbacks,
                        async_flip: true,
                        is_modeset: false,
                        hdr_rejected: false,
                    });
                }
                Err(error) => self.note_async_flip_rejected(drm_crtc_id, &error),
            }
        }

        let rects = buffer_damage_to_mode_rects(
            candidate.buffer_damage.as_ref(),
            candidate.buffer_size.0,
            candidate.buffer_size.1,
        );
        let has_primary_color_pipeline = candidate.color_pipeline.is_some();
        let want_damage_clips = self.output(drm_crtc_id).is_some_and(|output| {
            let color_pipeline_or_hdr_changing = has_primary_color_pipeline
                != output.committed_primary_color_pipeline
                || (candidate.color_encoding.is_some() != output.committed_primary_is_yuv)
                || output.hdr_update().is_some()
                || output.color_state.gamma_dirty
                || output.color_state.degamma_dirty
                || output.color_state.ctm_dirty;
            direct_scanout_can_send_damage_clips(
                output.allow_fb_damage_clips,
                primary_plane.fb_damage_clips.is_some(),
                false,
                color_pipeline_or_hdr_changing,
                output.committed_primary_format_modifier
                    != Some((candidate.fourcc, candidate.modifier)),
                output.committed_fb_kind,
                output.committed_direct_scanout_surface,
                output.committed_primary_geometry,
                candidate.surface_key,
                scanout_geometry,
                !rects.is_empty(),
            )
        });
        let mut damage_blob_guard: Option<PropertyBlobGuard> = None;
        let damage_clips = if want_damage_clips {
            if let Ok(blob_id) = self
                .fd
                .kms()
                .create_blob_slice(&rects)
                .map(|id| u64::from(id.raw()))
            {
                damage_blob_guard = Some(PropertyBlobGuard::new(self.fd.clone(), blob_id));
                Some(blob_id)
            } else {
                log::warn!(
                    "drm submit_direct_scanout: failed to create FB_DAMAGE_CLIPS blob, falling back to Blob(0)"
                );
                Some(0)
            }
        } else {
            Some(0)
        };

        let mut changes = AtomicReq::new();
        let committed_primary_blend_mode = self
            .output(drm_crtc_id)
            .and_then(|output| output.committed_primary_blend_mode);
        let in_fence_fd = acquire_fence
            .as_fd()
            .map(|fd| fd.as_raw_fd() as i64)
            .or_else(|| primary_allows_in_fence_fd.then_some(-1));
        stage_plane_commit(
            &mut changes,
            &PlaneCommit::Attach {
                props: primary_plane,
                crtc: Some(crtc),
                fb: Some(candidate.framebuffer.id()),
                geometry: Some(scanout_geometry),
                in_fence_fd,
                damage_clips,
                hotspot: None,
                color_encoding: candidate.color_encoding,
                color_range: candidate.color_range,
                pixel_blend_mode: if committed_primary_blend_mode != desired_blend {
                    desired_blend
                } else {
                    None
                },
            },
        );
        let plane_color_blobs = match stage_color_pipeline(
            &self.fd,
            &mut changes,
            primary_plane.handle,
            primary_plane.color_pipeline,
            candidate.color_pipeline.as_ref(),
        ) {
            Ok(blobs) => blobs,
            Err(error) => {
                self.wait_cursor_render_from(cursor_plane.take());
                return Err(DirectScanoutSubmitError::Commit(error));
            }
        };
        let detached_overlay_planes =
            overlay_planes_to_detach(self.output(drm_crtc_id).unwrap(), &[]);
        for &(handle, fb_id, crtc_id) in &detached_overlay_planes {
            stage_plane_commit(&mut changes, &PlaneCommit::Detach { handle, fb_id, crtc_id });
        }
        self.append_cursor_plane_changes(drm_crtc_id, &mut changes, cursor_plane.as_ref());

        let color_blobs =
            match self.append_output_color_changes(drm_crtc_id, &mut changes, true, true, now) {
                Ok(blobs) => blobs,
                Err(error) => {
                    self.wait_cursor_render_from(cursor_plane.take());
                    return Err(DirectScanoutSubmitError::Commit(error));
                }
            };
        if let Err(error) = self.append_output_vrr_change(drm_crtc_id, &mut changes) {
            self.wait_cursor_render_from(cursor_plane.take());
            return Err(DirectScanoutSubmitError::Commit(error));
        }
        let mut scanout_flags = AtomicCommitFlags::PAGE_FLIP_EVENT | AtomicCommitFlags::NONBLOCK;
        if color_blobs.hdr_applied.is_some() || color_blobs.content_type_applied.is_some() {
            scanout_flags |= AtomicCommitFlags::ALLOW_MODESET;
        }
        let pending_modeset = self
            .output(drm_crtc_id)
            .is_some_and(|output| output.pending_modeset.is_some());
        let submission_id = self
            .output_mut(drm_crtc_id)
            .unwrap()
            .allocate_submission_id();
        let retry_changes = damage_blob_guard.is_some().then(|| changes.clone());
        let commit_started_at = Instant::now();
        let (mut commit_result, mut drr_blob_guard) = self.commit_with_optional_drr_step_up(
            drm_crtc_id,
            changes,
            scanout_flags,
            submission_id,
            pending_modeset,
        );
        if let Err(ref error) = commit_result {
            if error.raw_os_error() == Some(libc::EINVAL) {
                if let (Some(guard), Some(mut retry_changes), Some(prop)) =
                    (damage_blob_guard.take(), retry_changes, primary_plane.fb_damage_clips)
                {
                    drop(guard);
                    retry_changes.set(primary_plane.handle, prop, 0u64);
                    let (retry_result, retry_drr_guard) = self.commit_with_optional_drr_step_up(
                        drm_crtc_id,
                        retry_changes,
                        scanout_flags,
                        submission_id,
                        pending_modeset,
                    );
                    commit_result = retry_result;
                    drr_blob_guard = retry_drr_guard;
                    if commit_result.is_ok() {
                        log::warn!(
                            "drm submit_direct_scanout: driver rejected FB_DAMAGE_CLIPS on {}, disabling output damage clips",
                            self.driver.name
                        );
                        self.output_mut(drm_crtc_id).unwrap().allow_fb_damage_clips = false;
                    }
                }
            }
        }
        drop(acquire_fence);
        if let Err(error) = commit_result {
            drop(damage_blob_guard);
            drop(plane_color_blobs);
            drop(color_blobs);
            self.wait_cursor_render_from(cursor_plane.take());
            return Err(DirectScanoutSubmitError::Commit(error));
        }
        self.finish_drr_step_up_blob(drm_crtc_id, drr_blob_guard);
        let damage_blobs: Vec<u64> = damage_blob_guard
            .as_mut()
            .and_then(PropertyBlobGuard::disarm)
            .into_iter()
            .collect();
        drop(plane_color_blobs);
        self.finish_output_color_commit(drm_crtc_id, color_blobs);
        self.note_successful_commit(
            drm_crtc_id,
            Some(scanout_geometry),
            cursor_plane.as_ref(),
            CommittedFramebufferKind::DirectScanout,
        );
        {
            let output = self.output_mut(drm_crtc_id).unwrap();
            output.committed_overlay_planes.clear();
            output.last_overlay_surface_keys.clear();
            output.committed_overlay_states.clear();
            output.committed_direct_scanout_surface = Some(candidate.surface_key);
            output.committed_underlay_test_key = None;
            output.committed_underlay_primary_fourcc = None;
            output.committed_primary_color_pipeline = has_primary_color_pipeline;
            output.committed_primary_is_yuv = candidate.color_encoding.is_some();
            output.committed_primary_blend_mode = desired_blend;
            output.committed_primary_format_modifier = Some((candidate.fourcc, candidate.modifier));
            set_active_planes(
                output,
                Some((primary_plane.handle.raw(), candidate.fourcc)),
                &[],
                cursor_plane.is_some(),
            );
        }
        let submitted_at = Instant::now();
        let render_submit_duration = Duration::ZERO;
        let commit_duration = submitted_at.saturating_duration_since(commit_started_at);
        let submission = self.output(drm_crtc_id).unwrap().build_submission(
            submission_id,
            output_id,
            scene,
            in_frame_surfaces,
            surface_revisions,
            presentation_feedbacks.clone(),
            true,
            Vec::new(),
            scene_build_duration,
            render_submit_duration,
            commit_duration,
            submitted_at,
            false,
            false,
        );
        let in_frame_surfaces = submission.in_frame_surfaces.clone();
        self.output_mut(drm_crtc_id)
            .unwrap()
            .mark_frame_submitted(SubmittedFrame::DirectScanout {
                submission,
                scanout: ExternalScanoutFb {
                    framebuffer: candidate.framebuffer,
                    release_token: candidate.release_token,
                },
                damage_blobs,
                cursor_slot: cursor_plane.map(|cursor| cursor.slot),
                cursor_release_tokens,
            });
        Ok(SubmittedFrameRegistration {
            in_frame_surfaces,
            submission_id,
            output_id,
            zero_copy: true,
            presentation_feedbacks,
            async_flip: false,
            is_modeset: scanout_flags.contains(AtomicCommitFlags::ALLOW_MODESET),
            hdr_rejected: false,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_underlay(
        &mut self,
        drm_crtc_id: u32,
        overlay_plane_id: PlaneId,
        underlay_identity: (SurfaceKey, RectI),
        test_key: UnderlayTestKey,
        primary: Option<UnderlayPrimarySubmit>,
        overlay: Option<UnderlayOverlaySubmit>,
        output_id: Option<OutputId>,
        scene: Vec<SceneItemState>,
        effects: Vec<RecordedEffectState>,
        in_frame_surfaces: Vec<SurfaceKey>,
        surface_revisions: Vec<(SurfaceKey, u64)>,
        presentation_feedbacks: Vec<SubmissionPresentationFeedback>,
        cursor_plane: &mut Option<CursorPlaneCandidate>,
        release_tokens: Vec<BufferReleaseToken>,
        scene_build_duration: Duration,
    ) -> Result<SubmittedFrameRegistration, UnderlaySubmitError> {
        let now = Instant::now();
        let wait_overlay_fence = |drm: &mut Drm,
                                  overlay: Option<&UnderlayOverlaySubmit>,
                                  what: &str| {
            if let Some(fence) = overlay.and_then(|ov| ov.render_completion.in_fence_fd.as_ref()) {
                drm.wait_fence_dup(fence, what);
            }
        };

        let Some(output) = self.output(drm_crtc_id) else {
            wait_overlay_fence(
                self,
                overlay.as_ref(),
                "underlay overlay render fence after missing DRM output",
            );
            self.wait_cursor_render_from(cursor_plane.take());
            return Err(UnderlaySubmitError::Commit(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "missing DRM output pipeline for underlay",
            )));
        };

        let primary_plane = output.in_use.primary_plane().0.commit_props();
        let Some(overlay_plane) = output
            .in_use
            .overlay_planes()
            .find(|p| p.handle == overlay_plane_id)
            .map(Plane::commit_props)
        else {
            wait_overlay_fence(
                self,
                overlay.as_ref(),
                "underlay overlay render fence after missing overlay plane",
            );
            self.wait_cursor_render_from(cursor_plane.take());
            return Err(UnderlaySubmitError::Commit(std::io::Error::other(
                "missing underlay overlay plane",
            )));
        };

        let crtc = output.in_use.crtc.handle;
        let output_bounds = output.output_bounds();
        let crtc_bounds = output.crtc_bounds();
        let overlay_geometry = underlay_overlay_geometry(output_bounds, crtc_bounds);
        let overlay_desired_blend = overlay_plane.pixel_blend_mode_premultiplied;
        let overlay_buffer = output
            .pipeline
            .underlay_overlay_render_buffer()
            .map(|b| (b.drm_fb.id(), (b.width, b.height)));
        let allow_in_fence_fd = output.allow_in_fence_fd;
        let allow_fb_damage_clips = output.allow_fb_damage_clips;
        let primary_allows_in_fence_fd = primary_plane.in_fence_fd.is_some() && allow_in_fence_fd;
        let overlay_allows_in_fence_fd = overlay_plane.in_fence_fd.is_some() && allow_in_fence_fd;
        let pending_modeset = output.pending_modeset.is_some();

        let already_committed_on_this_overlay_plane = output.pipeline.is_underlay_active()
            && output.committed_fb_kind == Some(CommittedFramebufferKind::Underlay)
            && output.committed_overlay_planes.as_slice() == [overlay_plane_id];

        if primary.is_none() && overlay.is_none() {
            self.wait_cursor_render_from(cursor_plane.take());
            return Err(UnderlaySubmitError::Commit(std::io::Error::other(
                "underlay commit requires primary or overlay update",
            )));
        }
        if primary.is_none()
            && !(output.pipeline.is_underlay_active()
                && output.pipeline.displayed_external_fb_id().is_some())
        {
            wait_overlay_fence(
                self,
                overlay.as_ref(),
                "underlay overlay render fence after missing active primary underlay fb",
            );
            self.wait_cursor_render_from(cursor_plane.take());
            return Err(UnderlaySubmitError::Commit(std::io::Error::other(
                "overlay-only underlay requires active primary underlay fb",
            )));
        }
        if overlay.is_none() && !already_committed_on_this_overlay_plane {
            self.wait_cursor_render_from(cursor_plane.take());
            return Err(UnderlaySubmitError::Commit(std::io::Error::other(
                "underlay-only commit requires already-committed overlay plane",
            )));
        }

        let overlay_target = if overlay.is_some() {
            let Some(target) = overlay_buffer else {
                wait_overlay_fence(
                    self,
                    overlay.as_ref(),
                    "underlay overlay render fence after missing overlay render buffer",
                );
                self.wait_cursor_render_from(cursor_plane.take());
                return Err(UnderlaySubmitError::Commit(std::io::Error::other(
                    "missing underlay overlay render buffer",
                )));
            };
            Some(target)
        } else {
            None
        };

        let detached_overlay_planes = overlay_planes_to_detach_for_in_use(
            &output.in_use,
            &output.committed_overlay_planes,
            &[overlay_plane_id],
            output
                .in_use
                .borrowed_cursor_overlay_plane()
                .map(|p| p.handle),
        );

        let output_color_or_hdr_changing = output.hdr_update().is_some()
            || output.color_state.gamma_dirty
            || output.color_state.degamma_dirty
            || output.color_state.ctm_dirty;
        let committed_fb_kind = output.committed_fb_kind;
        let committed_direct_scanout_surface = output.committed_direct_scanout_surface;
        let committed_primary_geometry = output.committed_primary_geometry;
        let committed_primary_color_pipeline = output.committed_primary_color_pipeline;
        let committed_primary_is_yuv = output.committed_primary_is_yuv;
        let committed_underlay_test_key = output.committed_underlay_test_key;
        let committed_primary_blend_mode = output.committed_primary_blend_mode;
        let committed_primary_format_modifier = output.committed_primary_format_modifier;
        let committed_overlay_blend_modes = output.committed_overlay_blend_modes.clone();
        let writes_content_type = output.content_type_update(now).is_some();
        let pending_hdr_update = output.hdr_update();
        let writes_hdr = pending_hdr_update.is_some();

        let acquire_fence = if let Some(ref p) = primary {
            match resolve_scanout_acquire_fence(&p.sync.acquire, primary_allows_in_fence_fd) {
                Ok(fence) => fence,
                Err(error) => {
                    wait_overlay_fence(
                        self,
                        overlay.as_ref(),
                        "underlay overlay render fence after primary acquire export error",
                    );
                    return Err(UnderlaySubmitError::ExportFence(error));
                }
            }
        } else {
            ScanoutAcquireFence::None
        };
        let mut cursor_plane = cursor_plane.take();
        let consumes_cursor = self
            .output(drm_crtc_id)
            .is_some_and(|o| underlay_consumes_cursor_plane(&o.in_use, overlay_plane_id));
        if consumes_cursor {
            self.wait_cursor_render_from(cursor_plane.take());
        }

        let (primary_geometry, primary_rects, want_primary_damage_clips) =
            if let Some(ref p) = primary {
                let geom =
                    underlay_primary_geometry(p.bounds, p.buffer_size, output_bounds, crtc_bounds);
                let primary_color_or_hdr_changing = underlay_primary_color_changing(
                    output_color_or_hdr_changing,
                    p.color_pipeline.is_some(),
                    committed_primary_color_pipeline,
                    p.color_encoding.is_some(),
                    committed_primary_is_yuv,
                    committed_underlay_test_key,
                    p.color_encoding,
                    p.color_range,
                    p.color_pipeline.as_ref().map(|cp| cp.head),
                );
                let rects = buffer_damage_to_mode_rects(
                    p.buffer_damage.as_ref(),
                    p.buffer_size.0,
                    p.buffer_size.1,
                );
                let want_clips = underlay_can_send_damage_clips(
                    allow_fb_damage_clips,
                    primary_plane.fb_damage_clips.is_some(),
                    primary_color_or_hdr_changing,
                    committed_primary_format_modifier != Some((p.fourcc, p.modifier)),
                    committed_fb_kind,
                    committed_direct_scanout_surface,
                    committed_primary_geometry,
                    p.surface_key,
                    geom,
                    !rects.is_empty(),
                );
                (Some(geom), rects, want_clips)
            } else {
                (None, Vec::new(), false)
            };

        let (overlay_rects, want_overlay_damage_clips) = if let Some(ref ov) = overlay {
            let (_, overlay_buf_size) = overlay_target.expect("overlay target validated");
            let rects = fb_damage_clips_rects(&ov.render_damage, output_bounds, overlay_buf_size);
            let want_clips = ENABLE_DAMAGE
                && allow_fb_damage_clips
                && overlay_plane.fb_damage_clips.is_some()
                && !rects.is_empty()
                && already_committed_on_this_overlay_plane
                && !output_color_or_hdr_changing;
            (rects, want_clips)
        } else {
            (Vec::new(), false)
        };

        let want_damage_clips = want_primary_damage_clips || want_overlay_damage_clips;
        let cursor_has_in_fence = cursor_plane.as_ref().is_some_and(|c| {
            !c.completion.used_blocking_fallback
                && c.completion.in_fence_fd.is_some()
                && self
                    .output(drm_crtc_id)
                    .and_then(|o| o.in_use.effective_cursor_plane())
                    .is_some_and(|p| p.in_fence_fd.is_some())
        });
        let want_in_fence = allow_in_fence_fd
            && ((primary_plane.in_fence_fd.is_some() && acquire_fence.as_fd().is_some())
                || (overlay_plane.in_fence_fd.is_some()
                    && overlay
                        .as_ref()
                        .is_some_and(|ov| ov.render_completion.in_fence_fd.is_some()))
                || cursor_has_in_fence);

        let mut color_einval = OptionalColorEinval::default();
        let mut last_error = None;
        let mut waited_primary_fence = false;
        let mut waited_overlay_fence = false;
        let mut waited_cursor_fence = false;

        for attempt in render_commit_attempts(
            want_damage_clips,
            want_in_fence,
            writes_content_type,
            writes_hdr,
        ) {
            if !waited_primary_fence && !attempt.in_fence {
                waited_primary_fence = true;
                if let Some(fence) = acquire_fence.as_fd() {
                    self.wait_fence_dup(
                        fence,
                        "underlay primary acquire fence before a KMS commit without IN_FENCE_FD",
                    );
                }
            }
            if !waited_overlay_fence && (!attempt.in_fence || overlay_plane.in_fence_fd.is_none()) {
                waited_overlay_fence = true;
                wait_overlay_fence(
                    self,
                    overlay.as_ref(),
                    "underlay overlay render fence before a KMS commit without IN_FENCE_FD",
                );
            }
            if !waited_cursor_fence && !attempt.in_fence {
                waited_cursor_fence = true;
                if let Some(fence) = cursor_plane
                    .as_ref()
                    .filter(|c| !c.completion.used_blocking_fallback)
                    .and_then(|c| c.completion.in_fence_fd.as_ref())
                {
                    self.wait_fence_dup(
                        fence,
                        "cursor render fence before a KMS commit without IN_FENCE_FD",
                    );
                }
            }

            let mut changes = AtomicReq::new();
            let mut damage_blob_guards: Vec<PropertyBlobGuard> = Vec::new();
            let mut plane_color_blobs: Vec<PropertyBlobGuard> = Vec::new();

            if let Some(ref p) = primary {
                let primary_damage_clips = if want_primary_damage_clips && attempt.damage_clips {
                    if let Ok(blob_id) = self
                        .fd
                        .kms()
                        .create_blob_slice(&primary_rects)
                        .map(|id| u64::from(id.raw()))
                    {
                        damage_blob_guards.push(PropertyBlobGuard::new(self.fd.clone(), blob_id));
                        Some(blob_id)
                    } else {
                        log::warn!(
                            "drm submit_underlay: failed to create primary FB_DAMAGE_CLIPS blob, falling back to Blob(0)"
                        );
                        Some(0)
                    }
                } else {
                    Some(0)
                };
                let primary_in_fence_fd = attempt
                    .in_fence
                    .then(|| acquire_fence.as_fd().map(|fd| fd.as_raw_fd() as i64))
                    .flatten()
                    .or_else(|| primary_allows_in_fence_fd.then_some(-1));
                stage_plane_commit(
                    &mut changes,
                    &PlaneCommit::Attach {
                        props: primary_plane,
                        crtc: Some(crtc),
                        fb: Some(p.framebuffer.id()),
                        geometry: primary_geometry,
                        in_fence_fd: primary_in_fence_fd,
                        damage_clips: primary_damage_clips,
                        hotspot: None,
                        color_encoding: p.color_encoding,
                        color_range: p.color_range,
                        pixel_blend_mode: if committed_primary_blend_mode != p.pixel_blend_mode {
                            p.pixel_blend_mode
                        } else {
                            None
                        },
                    },
                );
                match stage_color_pipeline(
                    &self.fd,
                    &mut changes,
                    primary_plane.handle,
                    primary_plane.color_pipeline,
                    p.color_pipeline.as_ref(),
                ) {
                    Ok(blobs) => plane_color_blobs.extend(blobs),
                    Err(error) => {
                        if !waited_overlay_fence {
                            wait_overlay_fence(
                                self,
                                overlay.as_ref(),
                                "underlay overlay render fence after primary color pipeline staging error",
                            );
                        }
                        self.wait_cursor_render_from(cursor_plane.take());
                        return Err(UnderlaySubmitError::Commit(error));
                    }
                }
            }

            if let Some(ref ov) = overlay {
                let (overlay_fb_id, _) = overlay_target.expect("overlay target validated");
                let overlay_damage_clips = if want_overlay_damage_clips && attempt.damage_clips {
                    if let Ok(blob_id) = self
                        .fd
                        .kms()
                        .create_blob_slice(&overlay_rects)
                        .map(|id| u64::from(id.raw()))
                    {
                        damage_blob_guards.push(PropertyBlobGuard::new(self.fd.clone(), blob_id));
                        Some(blob_id)
                    } else {
                        log::warn!(
                            "drm submit_underlay: failed to create overlay FB_DAMAGE_CLIPS blob, falling back to Blob(0)"
                        );
                        Some(0)
                    }
                } else {
                    Some(0)
                };
                let overlay_in_fence_fd = (attempt.in_fence && overlay_plane.in_fence_fd.is_some())
                    .then(|| {
                        ov.render_completion
                            .in_fence_fd
                            .as_ref()
                            .map(|fd| fd.as_raw_fd() as i64)
                    })
                    .flatten()
                    .or_else(|| overlay_allows_in_fence_fd.then_some(-1));
                stage_plane_commit(
                    &mut changes,
                    &PlaneCommit::Attach {
                        props: overlay_plane,
                        crtc: Some(crtc),
                        fb: Some(overlay_fb_id),
                        geometry: (!already_committed_on_this_overlay_plane)
                            .then_some(overlay_geometry),
                        in_fence_fd: overlay_in_fence_fd,
                        damage_clips: overlay_damage_clips,
                        hotspot: None,
                        color_encoding: None,
                        color_range: None,
                        pixel_blend_mode: if !already_committed_on_this_overlay_plane
                            || committed_overlay_blend_modes
                                .get(&overlay_plane_id)
                                .copied()
                                != overlay_desired_blend
                        {
                            overlay_desired_blend
                        } else {
                            None
                        },
                    },
                );
                match stage_color_pipeline(
                    &self.fd,
                    &mut changes,
                    overlay_plane.handle,
                    overlay_plane.color_pipeline,
                    None,
                ) {
                    Ok(blobs) => plane_color_blobs.extend(blobs),
                    Err(error) => {
                        if !waited_overlay_fence {
                            wait_overlay_fence(
                                self,
                                overlay.as_ref(),
                                "underlay overlay render fence after overlay color pipeline staging error",
                            );
                        }
                        self.wait_cursor_render_from(cursor_plane.take());
                        return Err(UnderlaySubmitError::Commit(error));
                    }
                }
            }

            for &(handle, fb_id, crtc_id) in &detached_overlay_planes {
                stage_plane_commit(&mut changes, &PlaneCommit::Detach { handle, fb_id, crtc_id });
            }
            if !consumes_cursor {
                self.append_cursor_plane_changes_with_in_fence(
                    drm_crtc_id,
                    &mut changes,
                    cursor_plane.as_ref(),
                    attempt.in_fence,
                );
            }

            let color_blobs = match self.append_output_color_changes(
                drm_crtc_id,
                &mut changes,
                attempt.hdr,
                attempt.content_type,
                now,
            ) {
                Ok(blobs) => blobs,
                Err(error) => {
                    if !waited_overlay_fence {
                        wait_overlay_fence(
                            self,
                            overlay.as_ref(),
                            "underlay overlay render fence after output color staging error",
                        );
                    }
                    self.wait_cursor_render_from(cursor_plane.take());
                    return Err(UnderlaySubmitError::Commit(error));
                }
            };
            if let Err(error) = self.append_output_vrr_change(drm_crtc_id, &mut changes) {
                if !waited_overlay_fence {
                    wait_overlay_fence(
                        self,
                        overlay.as_ref(),
                        "underlay overlay render fence after VRR staging error",
                    );
                }
                self.wait_cursor_render_from(cursor_plane.take());
                return Err(UnderlaySubmitError::Commit(error));
            }

            let commit_flags = render_buffer_commit_flags(
                color_blobs.hdr_applied.is_some() || color_blobs.content_type_applied.is_some(),
            );
            let submission_id = self
                .output_mut(drm_crtc_id)
                .unwrap()
                .allocate_submission_id();
            let commit_started_at = Instant::now();
            let (commit_result, drr_blob_guard) = self.commit_with_optional_drr_step_up(
                drm_crtc_id,
                changes,
                commit_flags,
                submission_id,
                pending_modeset,
            );
            match commit_result {
                Ok(()) => {
                    drop(acquire_fence);
                    self.finish_drr_step_up_blob(drm_crtc_id, drr_blob_guard);
                    let damage_blobs: Vec<u64> = damage_blob_guards
                        .iter_mut()
                        .filter_map(PropertyBlobGuard::disarm)
                        .collect();
                    drop(plane_color_blobs);
                    let submitted_at = Instant::now();
                    let render_submit_duration = overlay.as_ref().map_or(Duration::ZERO, |ov| {
                        commit_started_at.saturating_duration_since(ov.render_started_at)
                    });
                    let commit_duration = submitted_at.saturating_duration_since(commit_started_at);
                    let content_type_landed = color_einval.content_type_rejected(attempt);
                    let hdr_landed = color_einval.hdr_rejected(attempt);
                    self.finish_output_color_commit(drm_crtc_id, color_blobs);
                    if einval_counts_as_content_type_rejection(content_type_landed, commit_flags) {
                        self.note_content_type_rejected(drm_crtc_id);
                    }
                    let mut hdr_rejected = false;
                    if hdr_landed {
                        match pending_hdr_update {
                            Some(ProgrammedHdr::On(_)) => {
                                self.note_hdr_rejected(
                                    drm_crtc_id,
                                    "atomic commit rejected HDR properties with EINVAL",
                                );
                                hdr_rejected = true;
                            }
                            Some(ProgrammedHdr::Off) => {
                                let blob_to_destroy =
                                    self.output_mut(drm_crtc_id).and_then(|output| {
                                        output.programmed_hdr = Some(ProgrammedHdr::Off);
                                        output.hdr_kms_rejected = true;
                                        output.held_hdr_blob.take().map(|b| b.id)
                                    });
                                if let Some(blob_id) = blob_to_destroy {
                                    self.fd.destroy_blob_u64(blob_id);
                                }
                            }
                            None => {}
                        }
                    }
                    if want_damage_clips && !attempt.damage_clips {
                        log::warn!(
                            "drm submit_underlay: driver rejected FB_DAMAGE_CLIPS on {}, disabling output damage clips",
                            self.driver.name
                        );
                        self.output_mut(drm_crtc_id).unwrap().allow_fb_damage_clips = false;
                    }
                    if rejected_explicit_kms_sync(want_in_fence, attempt.in_fence) {
                        log::warn!(
                            "drm submit_underlay: driver rejected IN_FENCE_FD on {}, disabling explicit KMS in-fences",
                            self.driver.name
                        );
                        let output = self.output_mut(drm_crtc_id).unwrap();
                        output.allow_in_fence_fd = false;
                        output.render_sync_mode = RenderSyncMode::BlockingFinishFallback;
                    }

                    self.note_successful_commit(
                        drm_crtc_id,
                        primary_geometry,
                        cursor_plane.as_ref(),
                        CommittedFramebufferKind::Underlay,
                    );
                    let primary_state_update = primary.as_ref().map(|p| {
                        (p.color_pipeline.is_some(), p.color_encoding.is_some(), p.pixel_blend_mode)
                    });
                    let primary_fourcc_update = primary.as_ref().map(|p| p.fourcc);
                    let primary_format_modifier_update =
                        primary.as_ref().map(|p| (p.fourcc, p.modifier));
                    {
                        let output = self.output_mut(drm_crtc_id).unwrap();
                        output.committed_overlay_planes = vec![overlay_plane_id];
                        output.last_overlay_surface_keys.clear();
                        output.committed_overlay_states.clear();
                        if let Some(blend) = overlay_desired_blend {
                            output
                                .committed_overlay_blend_modes
                                .insert(overlay_plane_id, blend);
                        }
                        output.committed_direct_scanout_surface = Some(underlay_identity.0);
                        if let Some((has_pipeline, is_yuv, blend_mode)) = primary_state_update {
                            output.committed_primary_color_pipeline = has_pipeline;
                            output.committed_primary_is_yuv = is_yuv;
                            output.committed_primary_blend_mode = blend_mode;
                        }
                        output.committed_underlay_test_key = Some(test_key);
                        if let Some(fourcc) = primary_fourcc_update {
                            output.committed_underlay_primary_fourcc = Some(fourcc);
                        }
                        if let Some(fm) = primary_format_modifier_update {
                            output.committed_primary_format_modifier = Some(fm);
                        }
                        let primary_fourcc =
                            primary_fourcc_update.or(output.committed_underlay_primary_fourcc);
                        let overlay_fourcc = output
                            .pipeline
                            .underlay_overlay_render_buffer()
                            .and_then(|b| b.bo.dmabuf())
                            .map(|d| d.format.drm)
                            .unwrap_or(DrmFourcc::Argb8888);
                        set_active_planes(
                            output,
                            primary_fourcc.map(|f| (primary_plane.handle.raw(), f)),
                            &[(overlay_plane_id.raw(), overlay_fourcc)],
                            cursor_plane.is_some(),
                        );
                    }
                    let overlay_was_none = overlay.is_none();
                    let submission = self.output(drm_crtc_id).unwrap().build_submission(
                        submission_id,
                        output_id,
                        scene,
                        in_frame_surfaces,
                        surface_revisions,
                        presentation_feedbacks.clone(),
                        overlay_was_none,
                        effects,
                        scene_build_duration,
                        render_submit_duration,
                        commit_duration,
                        submitted_at,
                        false,
                        false,
                    );
                    let in_frame_surfaces = submission.in_frame_surfaces.clone();
                    self.output_mut(drm_crtc_id).unwrap().mark_frame_submitted(
                        SubmittedFrame::Underlay {
                            submission,
                            underlay_identity,
                            underlay_scanout: primary.map(|p| ExternalScanoutFb {
                                framebuffer: p.framebuffer,
                                release_token: p.release_token,
                            }),
                            overlay_redraw: overlay.map(|ov| UnderlayOverlayRedraw {
                                buffer_index: ov.buffer_index,
                                damage: ov.history_damage,
                                scene: ov.scene,
                                effects: ov.effects,
                            }),
                            damage_blobs,
                            cursor_slot: cursor_plane.map(|c| c.slot),
                            release_tokens,
                        },
                    );
                    return Ok(SubmittedFrameRegistration {
                        in_frame_surfaces,
                        submission_id,
                        output_id,
                        zero_copy: overlay_was_none,
                        presentation_feedbacks,
                        async_flip: false,
                        is_modeset: commit_flags.contains(AtomicCommitFlags::ALLOW_MODESET),
                        hdr_rejected,
                    });
                }
                Err(error) => {
                    let content_type_written = color_blobs.content_type_applied.is_some();
                    let hdr_written = color_blobs.hdr_applied.is_some();
                    drop(plane_color_blobs);
                    drop(color_blobs);
                    drop(damage_blob_guards);
                    let einval = error.raw_os_error() == Some(libc::EINVAL);
                    if einval {
                        color_einval.record(attempt, content_type_written, hdr_written);
                    }
                    let retryable = einval
                        && (content_type_written
                            || hdr_written
                            || (want_damage_clips && attempt.damage_clips)
                            || (want_in_fence && attempt.in_fence));
                    if retryable {
                        log::warn!(
                            "drm submit_underlay: atomic commit rejected optional props (damage_clips={}, in_fence={}, content_type={}, hdr={}) on {}: {:?}",
                            attempt.damage_clips,
                            attempt.in_fence,
                            content_type_written,
                            hdr_written,
                            self.driver.name,
                            error
                        );
                        last_error = Some(error);
                        continue;
                    }
                    drop(acquire_fence);
                    if !waited_overlay_fence {
                        wait_overlay_fence(
                            self,
                            overlay.as_ref(),
                            "underlay overlay render fence after atomic rejection",
                        );
                    }
                    self.wait_cursor_render_from(cursor_plane.take());
                    return Err(UnderlaySubmitError::Commit(error));
                }
            }
        }

        drop(acquire_fence);
        let error = last_error
            .unwrap_or_else(|| std::io::Error::other("no atomic commit attempt executed"));
        if !waited_overlay_fence {
            wait_overlay_fence(
                self,
                overlay.as_ref(),
                "underlay overlay render fence after atomic rejection",
            );
        }
        self.wait_cursor_render_from(cursor_plane.take());
        Err(UnderlaySubmitError::Commit(error))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CursorOnlyDecision {
    /// Scene damage is empty, KMS state is clean, and cursor state is unchanged.
    NoOp,
    /// Scene damage is empty, KMS state is clean, and only the hardware cursor changed.
    CursorOnly,
    /// Must run normal direct-scanout / composited render path.
    FullPath,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct CursorOnlyGate {
    pub history_damage_empty: bool,
    pub has_committed_primary: bool,
    pub pending_modeset: bool,
    pub force_full_redraw: bool,
    pub color_dirty: bool,
    pub hdr_update_pending: bool,
    pub content_type_update_pending: bool,
    pub vrr_changed: bool,
    pub capture_or_mirror_active: bool,
    pub presentation_feedbacks_empty: bool,
    pub live_workspace_transition: bool,
    pub protected_matches: bool,
    pub cursor_changed: bool,
    pub has_cursor_plane: bool,
    pub drr_switch_pending: bool,
    pub underlay_collapse_pending: bool,
}

impl CursorOnlyGate {
    pub(super) fn decide(self) -> CursorOnlyDecision {
        if !self.history_damage_empty
            || !self.has_committed_primary
            || self.pending_modeset
            || self.force_full_redraw
            || self.color_dirty
            || self.hdr_update_pending
            || self.content_type_update_pending
            || self.vrr_changed
            || self.capture_or_mirror_active
            || !self.presentation_feedbacks_empty
            || self.live_workspace_transition
            || !self.protected_matches
            || self.drr_switch_pending
            || self.underlay_collapse_pending
        {
            return CursorOnlyDecision::FullPath;
        }
        if !self.cursor_changed {
            return CursorOnlyDecision::NoOp;
        }
        if self.has_cursor_plane {
            CursorOnlyDecision::CursorOnly
        } else {
            CursorOnlyDecision::FullPath
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct EarlyCursorOnlyGate {
    pub scene_gen_matches: bool,
    pub pending_damage_empty: bool,
    pub has_committed_primary: bool,
    pub primary_fb_valid: bool,
    pub pending_modeset: bool,
    pub color_dirty: bool,
    pub hdr_update_pending: bool,
    pub content_type_update_pending: bool,
    pub vrr_changed: bool,
    pub capture_or_mirror_active: bool,
    pub lock_needs_full_damage: bool,
    pub live_workspace_transition: bool,
    pub protected_matches: bool,
    pub drr_switch_pending: bool,
    pub underlay_collapse_pending: bool,
    pub last_presented_has_software_cursor: bool,
    pub secondary_cursor_or_dnd_icon: bool,
    pub cursor_plane_ready: bool,
    pub cursor_needs_compositing: bool,
    pub cursor_changed: bool,
}

impl EarlyCursorOnlyGate {
    pub(super) fn decide(self) -> CursorOnlyDecision {
        if !self.scene_gen_matches
            || !self.pending_damage_empty
            || !self.has_committed_primary
            || !self.primary_fb_valid
            || self.pending_modeset
            || self.color_dirty
            || self.hdr_update_pending
            || self.content_type_update_pending
            || self.vrr_changed
            || self.capture_or_mirror_active
            || self.lock_needs_full_damage
            || self.live_workspace_transition
            || !self.protected_matches
            || self.drr_switch_pending
            || self.underlay_collapse_pending
            || self.last_presented_has_software_cursor
            || self.secondary_cursor_or_dnd_icon
            || !self.cursor_plane_ready
            || self.cursor_needs_compositing
        {
            return CursorOnlyDecision::FullPath;
        }
        if self.cursor_changed {
            CursorOnlyDecision::CursorOnly
        } else {
            CursorOnlyDecision::NoOp
        }
    }
}

pub(super) fn submit_render_buffer(
    drm: &mut Drm,
    drm_crtc_id: u32,
    render_completion: &crate::render::RenderCompletion,
    damage: &DamageRegion,
    physical_damage: Option<&DamageRegion>,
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
    overlays: Vec<PlannedOverlay>,
) -> std::io::Result<SubmittedFrameRegistration> {
    drm.submit_render_buffer(
        drm_crtc_id,
        render_completion,
        damage,
        physical_damage,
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
        overlays,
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

#[allow(clippy::too_many_arguments)]
pub(super) fn submit_underlay(
    drm: &mut Drm,
    drm_crtc_id: u32,
    overlay_plane_id: PlaneId,
    underlay_identity: (SurfaceKey, RectI),
    test_key: UnderlayTestKey,
    primary: Option<UnderlayPrimarySubmit>,
    overlay: Option<UnderlayOverlaySubmit>,
    output_id: Option<OutputId>,
    scene: Vec<SceneItemState>,
    effects: Vec<RecordedEffectState>,
    in_frame_surfaces: Vec<SurfaceKey>,
    surface_revisions: Vec<(SurfaceKey, u64)>,
    presentation_feedbacks: Vec<SubmissionPresentationFeedback>,
    cursor_plane: &mut Option<CursorPlaneCandidate>,
    release_tokens: Vec<BufferReleaseToken>,
    scene_build_duration: Duration,
) -> Result<SubmittedFrameRegistration, UnderlaySubmitError> {
    drm.submit_underlay(
        drm_crtc_id,
        overlay_plane_id,
        underlay_identity,
        test_key,
        primary,
        overlay,
        output_id,
        scene,
        effects,
        in_frame_surfaces,
        surface_revisions,
        presentation_feedbacks,
        cursor_plane,
        release_tokens,
        scene_build_duration,
    )
}

pub(super) fn submit_cursor_only(
    drm: &mut Drm,
    drm_crtc_id: u32,
    output_id: Option<OutputId>,
    in_frame_surfaces: Vec<SurfaceKey>,
    cursor_plane: &mut Option<CursorPlaneCandidate>,
    cursor_release_tokens: Vec<BufferReleaseToken>,
    scene_build_duration: Duration,
    protected: bool,
) -> std::io::Result<SubmittedFrameRegistration> {
    if !drm.output(drm_crtc_id).is_some_and(|output| {
        output.in_use.effective_cursor_plane().is_some()
            && !(output.in_use.cursor_plane_is_borrowed_overlay()
                && output.pipeline.is_underlay_active())
    }) {
        return Err(std::io::ErrorKind::Unsupported.into());
    }
    let mut changes = AtomicReq::new();
    drm.append_cursor_plane_changes(drm_crtc_id, &mut changes, cursor_plane.as_ref());
    let submission_id = drm
        .output_mut(drm_crtc_id)
        .unwrap()
        .allocate_submission_id();
    let commit_start = Instant::now();
    if let Err(error) = drm.fd.kms().atomic_commit(
        &changes,
        AtomicCommitFlags::PAGE_FLIP_EVENT | AtomicCommitFlags::NONBLOCK,
        submission_id,
    ) {
        log::debug!(
            "cursor-only atomic commit rejected on {}: {error}",
            drm.output(drm_crtc_id).unwrap().output_name()
        );
        return Err(error);
    }
    let submitted_at = Instant::now();
    let commit_duration = submitted_at.saturating_duration_since(commit_start);
    let cursor_plane = cursor_plane.take();
    let committed = recorded_cursor(cursor_plane.as_ref());
    let output = drm.output_mut(drm_crtc_id).unwrap();
    output.committed_cursor = Some(committed);
    output
        .presentation_stats
        .active_planes
        .retain(|p| p.role != "cursor");
    if cursor_plane.is_some() {
        if let Some(cp) = output.in_use.effective_cursor_plane() {
            output
                .presentation_stats
                .active_planes
                .push(tema_ipc::ActivePlaneInfo {
                    role: "cursor".to_string(),
                    id: cp.handle.raw(),
                    format: format_fourcc(DrmFourcc::Argb8888),
                });
        }
    }
    let submission = output.build_submission(
        submission_id,
        output_id,
        Vec::new(),
        in_frame_surfaces.clone(),
        Vec::new(),
        Vec::new(),
        false,
        Vec::new(),
        scene_build_duration,
        Duration::ZERO,
        commit_duration,
        submitted_at,
        protected,
        false,
    );
    output.mark_frame_submitted(SubmittedFrame::CursorOnly {
        submission,
        cursor_slot: cursor_plane.map(|c| c.slot),
        cursor_release_tokens,
    });
    Ok(SubmittedFrameRegistration {
        in_frame_surfaces,
        submission_id,
        output_id,
        zero_copy: false,
        presentation_feedbacks: Vec::new(),
        async_flip: false,
        is_modeset: false,
        hdr_rejected: false,
    })
}

pub(super) fn build_drr_mode_fastset_req(
    crtc: CrtcId,
    mode_id_prop: PropId,
    blob_id: u64,
) -> AtomicReq {
    let mut changes = AtomicReq::new();
    changes.set(crtc, mode_id_prop, blob_id);
    changes
}

pub(super) fn submit_drr_mode_fastset(
    drm: &mut Drm,
    drm_crtc_id: u32,
    output_id: Option<OutputId>,
    step_down: bool,
) -> std::io::Result<SubmittedFrameRegistration> {
    let (crtc_handle, mode_id_prop, target_mode) = {
        let Some(output) = drm.output(drm_crtc_id) else {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing DRM output"));
        };
        let Some(mode_id_prop) = output.in_use.crtc.mode_id_prop else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "CRTC has no MODE_ID property",
            ));
        };
        let target_mode = if step_down {
            let Some((low_mode, _)) = output.drr.low_mode() else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "no DRR low-refresh mode cached",
                ));
            };
            low_mode
        } else {
            output.drm_mode
        };
        (output.in_use.crtc.handle, mode_id_prop, target_mode)
    };
    let blob_id = drm
        .fd
        .kms()
        .create_blob_typed(target_mode.raw())
        .map(|id| u64::from(id.raw()))?;
    let mut blob_guard = PropertyBlobGuard::new(drm.fd.clone(), blob_id);
    let changes = build_drr_mode_fastset_req(crtc_handle, mode_id_prop, blob_id);
    let submission_id = drm
        .output_mut(drm_crtc_id)
        .unwrap()
        .allocate_submission_id();
    let commit_start = Instant::now();
    if let Err(error) = drm.fd.kms().atomic_commit(
        &changes,
        AtomicCommitFlags::PAGE_FLIP_EVENT | AtomicCommitFlags::NONBLOCK,
        submission_id,
    ) {
        drop(blob_guard);
        if let Some(output) = drm.output_mut(drm_crtc_id) {
            output.drr.on_fastset_commit_failed(step_down);
        }
        return Err(error);
    }
    let new_blob_id = blob_guard.disarm().expect("drr mode blob id");
    let submitted_at = Instant::now();
    let commit_duration = submitted_at.saturating_duration_since(commit_start);
    let retired = {
        let output = drm.output_mut(drm_crtc_id).unwrap();
        let previous = output.in_use.crtc.owned_mode_blob_id.replace(new_blob_id);
        output.drr.stepped_down = step_down;
        output.drr.pending_step_down = None;
        retired_mode_blob(previous, new_blob_id)
    };
    if let Some(blob) = retired {
        drm.fd.destroy_blob_u64(blob);
    }
    let output = drm.output_mut(drm_crtc_id).unwrap();
    let submission = output.build_submission(
        submission_id,
        output_id,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        false,
        Vec::new(),
        Duration::ZERO,
        Duration::ZERO,
        commit_duration,
        submitted_at,
        false,
        false,
    );
    output.mark_frame_submitted(SubmittedFrame::ModeFastset { submission });
    Ok(SubmittedFrameRegistration {
        in_frame_surfaces: Vec::new(),
        submission_id,
        output_id,
        zero_copy: false,
        presentation_feedbacks: Vec::new(),
        async_flip: false,
        is_modeset: false,
        hdr_rejected: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_prop(id: u32) -> PropId {
        PropId::new(id).unwrap()
    }

    fn test_plane_props(
        handle: u32,
        with_optional_props: bool,
        with_hotspot: bool,
    ) -> PrimaryPlaneProps {
        PrimaryPlaneProps {
            handle: PlaneId::new(handle).unwrap(),
            fb_id: test_prop(10),
            crtc_id: test_prop(11),
            in_fence_fd: with_optional_props.then(|| test_prop(12)),
            fb_damage_clips: with_optional_props.then(|| test_prop(13)),
            hotspot_x: with_hotspot.then(|| test_prop(14)),
            hotspot_y: with_hotspot.then(|| test_prop(15)),
            color_encoding: with_optional_props.then(|| test_prop(16)),
            color_range: with_optional_props.then(|| test_prop(17)),
            color_pipeline: None,
            pixel_blend_mode: with_optional_props.then(|| test_prop(18)),
            pixel_blend_mode_premultiplied: with_optional_props.then_some(1),
            geometry_props: [
                test_prop(20),
                test_prop(21),
                test_prop(22),
                test_prop(23),
                test_prop(24),
                test_prop(25),
                test_prop(26),
                test_prop(27),
            ],
        }
    }

    fn assert_reqs_equal(actual: &AtomicReq, expected: &AtomicReq) {
        assert_eq!(actual.objects(), expected.objects());
        assert_eq!(actual.count_props_per_object(), expected.count_props_per_object());
        assert_eq!(actual.props(), expected.props());
        assert_eq!(actual.values(), expected.values());
    }

    #[test]
    fn stage_plane_commit_attach_and_detach_stage_expected_properties() {
        let crtc = CrtcId::new(40).unwrap();
        let fb = FbId::new(50).unwrap();
        let geom = primary_plane_geometry(1920, 1080);

        // 1. Primary plane attach with geometry, fence, damage clips, no hotspot.
        let primary_props = test_plane_props(100, true, false);
        let mut staged_primary = AtomicReq::new();
        stage_plane_commit(
            &mut staged_primary,
            &PlaneCommit::Attach {
                props: primary_props,
                crtc: Some(crtc),
                fb: Some(fb),
                geometry: Some(geom),
                in_fence_fd: Some(19),
                damage_clips: Some(88),
                hotspot: None,
                color_encoding: None,
                color_range: None,
                pixel_blend_mode: None,
            },
        );
        let mut expected_primary = AtomicReq::new();
        expected_primary.set(primary_props.handle, primary_props.fb_id, Some(fb));
        expected_primary.set(primary_props.handle, primary_props.crtc_id, Some(crtc));
        append_primary_plane_geometry(&mut expected_primary, primary_props, geom);
        expected_primary.set(primary_props.handle, primary_props.in_fence_fd.unwrap(), 19i64);
        expected_primary.set(primary_props.handle, primary_props.fb_damage_clips.unwrap(), 88u64);
        assert_reqs_equal(&staged_primary, &expected_primary);

        // 2. Primary plane attach without geometry, fence, damage clips, or hotspot;
        //    also verifies optional property guards when values are Some vs None.
        let bare_props = test_plane_props(101, false, false);
        let mut staged_bare = AtomicReq::new();
        stage_plane_commit(
            &mut staged_bare,
            &PlaneCommit::Attach {
                props: bare_props,
                crtc: Some(crtc),
                fb: Some(fb),
                geometry: None,
                in_fence_fd: Some(-1),
                damage_clips: Some(0),
                hotspot: Some((-3, 7)),
                color_encoding: Some(2),
                color_range: Some(1),
                pixel_blend_mode: None,
            },
        );
        let mut expected_bare = AtomicReq::new();
        expected_bare.set(bare_props.handle, bare_props.fb_id, Some(fb));
        expected_bare.set(bare_props.handle, bare_props.crtc_id, Some(crtc));
        assert_reqs_equal(&staged_bare, &expected_bare);

        let mut staged_omitted = AtomicReq::new();
        stage_plane_commit(
            &mut staged_omitted,
            &PlaneCommit::Attach {
                props: primary_props,
                crtc: Some(crtc),
                fb: Some(fb),
                geometry: None,
                in_fence_fd: None,
                damage_clips: None,
                hotspot: None,
                color_encoding: None,
                color_range: None,
                pixel_blend_mode: None,
            },
        );
        let mut expected_omitted = AtomicReq::new();
        expected_omitted.set(primary_props.handle, primary_props.fb_id, Some(fb));
        expected_omitted.set(primary_props.handle, primary_props.crtc_id, Some(crtc));
        assert_reqs_equal(&staged_omitted, &expected_omitted);

        // 3. Cursor plane attach with signed negative hotspot and hidden cursor zeroing.
        let cursor_props = test_plane_props(200, true, true);
        let mut staged_cursor = AtomicReq::new();
        stage_plane_commit(
            &mut staged_cursor,
            &PlaneCommit::Attach {
                props: cursor_props,
                crtc: Some(crtc),
                fb: Some(fb),
                geometry: Some(geom),
                in_fence_fd: Some(25),
                damage_clips: Some(0),
                hotspot: Some((-3, 7)),
                color_encoding: None,
                color_range: None,
                pixel_blend_mode: None,
            },
        );
        let mut expected_cursor = AtomicReq::new();
        expected_cursor.set(cursor_props.handle, cursor_props.fb_id, Some(fb));
        expected_cursor.set(cursor_props.handle, cursor_props.crtc_id, Some(crtc));
        append_primary_plane_geometry(&mut expected_cursor, cursor_props, geom);
        expected_cursor.set(cursor_props.handle, cursor_props.in_fence_fd.unwrap(), 25i64);
        expected_cursor.set(cursor_props.handle, cursor_props.fb_damage_clips.unwrap(), 0u64);
        expected_cursor.set(cursor_props.handle, cursor_props.hotspot_x.unwrap(), -3i64);
        expected_cursor.set(cursor_props.handle, cursor_props.hotspot_y.unwrap(), 7i64);
        assert_reqs_equal(&staged_cursor, &expected_cursor);

        let zero_geom = primary_plane_geometry(0, 0);
        let mut staged_hidden = AtomicReq::new();
        stage_plane_commit(
            &mut staged_hidden,
            &PlaneCommit::Attach {
                props: cursor_props,
                crtc: None,
                fb: None,
                geometry: Some(zero_geom),
                in_fence_fd: Some(-1),
                damage_clips: Some(0),
                hotspot: Some((0, 0)),
                color_encoding: None,
                color_range: None,
                pixel_blend_mode: None,
            },
        );
        let mut expected_hidden = AtomicReq::new();
        expected_hidden.set(cursor_props.handle, cursor_props.fb_id, None::<FbId>);
        expected_hidden.set(cursor_props.handle, cursor_props.crtc_id, None::<CrtcId>);
        append_primary_plane_geometry(&mut expected_hidden, cursor_props, zero_geom);
        expected_hidden.set(cursor_props.handle, cursor_props.in_fence_fd.unwrap(), -1i64);
        expected_hidden.set(cursor_props.handle, cursor_props.fb_damage_clips.unwrap(), 0u64);
        expected_hidden.set(cursor_props.handle, cursor_props.hotspot_x.unwrap(), 0i64);
        expected_hidden.set(cursor_props.handle, cursor_props.hotspot_y.unwrap(), 0i64);
        assert_reqs_equal(&staged_hidden, &expected_hidden);

        // 4. Plane detach matches detach_plane.
        let detach_handle = PlaneId::new(300).unwrap();
        let detach_fb = test_prop(30);
        let detach_crtc = test_prop(31);
        let mut staged_detach = AtomicReq::new();
        stage_plane_commit(
            &mut staged_detach,
            &PlaneCommit::Detach {
                handle: detach_handle,
                fb_id: detach_fb,
                crtc_id: detach_crtc,
            },
        );
        let mut expected_detach = AtomicReq::new();
        detach_plane(&mut expected_detach, detach_handle, detach_fb, detach_crtc);
        assert_reqs_equal(&staged_detach, &expected_detach);

        // 5. Overlay plane attach stages COLOR_ENCODING and COLOR_RANGE when Some and omits when None.
        let mut staged_yuv = AtomicReq::new();
        stage_plane_commit(
            &mut staged_yuv,
            &PlaneCommit::Attach {
                props: primary_props,
                crtc: Some(crtc),
                fb: Some(fb),
                geometry: Some(geom),
                in_fence_fd: Some(-1),
                damage_clips: Some(0),
                hotspot: None,
                color_encoding: Some(2),
                color_range: Some(1),
                pixel_blend_mode: None,
            },
        );
        let mut expected_yuv = AtomicReq::new();
        expected_yuv.set(primary_props.handle, primary_props.fb_id, Some(fb));
        expected_yuv.set(primary_props.handle, primary_props.crtc_id, Some(crtc));
        append_primary_plane_geometry(&mut expected_yuv, primary_props, geom);
        expected_yuv.set(primary_props.handle, primary_props.in_fence_fd.unwrap(), -1i64);
        expected_yuv.set(primary_props.handle, primary_props.fb_damage_clips.unwrap(), 0u64);
        expected_yuv.set(primary_props.handle, primary_props.color_encoding.unwrap(), 2u64);
        expected_yuv.set(primary_props.handle, primary_props.color_range.unwrap(), 1u64);
        assert_reqs_equal(&staged_yuv, &expected_yuv);
    }

    #[test]
    fn stage_plane_commit_stages_pixel_blend_mode_when_supported() {
        let crtc = CrtcId::new(40).unwrap();
        let fb = FbId::new(50).unwrap();
        let geom = primary_plane_geometry(1920, 1080);

        let supported_props = test_plane_props(100, true, false);
        let mut staged = AtomicReq::new();
        stage_plane_commit(
            &mut staged,
            &PlaneCommit::Attach {
                props: supported_props,
                crtc: Some(crtc),
                fb: Some(fb),
                geometry: Some(geom),
                in_fence_fd: None,
                damage_clips: None,
                hotspot: None,
                color_encoding: None,
                color_range: None,
                pixel_blend_mode: supported_props.pixel_blend_mode_premultiplied,
            },
        );
        let mut expected = AtomicReq::new();
        expected.set(supported_props.handle, supported_props.fb_id, Some(fb));
        expected.set(supported_props.handle, supported_props.crtc_id, Some(crtc));
        append_primary_plane_geometry(&mut expected, supported_props, geom);
        expected.set(supported_props.handle, supported_props.pixel_blend_mode.unwrap(), 1u64);
        assert_reqs_equal(&staged, &expected);

        let mut omitted = AtomicReq::new();
        stage_plane_commit(
            &mut omitted,
            &PlaneCommit::Attach {
                props: supported_props,
                crtc: Some(crtc),
                fb: Some(fb),
                geometry: Some(geom),
                in_fence_fd: None,
                damage_clips: None,
                hotspot: None,
                color_encoding: None,
                color_range: None,
                pixel_blend_mode: None,
            },
        );
        let mut expected_omitted = AtomicReq::new();
        expected_omitted.set(supported_props.handle, supported_props.fb_id, Some(fb));
        expected_omitted.set(supported_props.handle, supported_props.crtc_id, Some(crtc));
        append_primary_plane_geometry(&mut expected_omitted, supported_props, geom);
        assert_reqs_equal(&omitted, &expected_omitted);

        let bare_props = test_plane_props(101, false, false);
        let mut unsupported = AtomicReq::new();
        stage_plane_commit(
            &mut unsupported,
            &PlaneCommit::Attach {
                props: bare_props,
                crtc: Some(crtc),
                fb: Some(fb),
                geometry: Some(geom),
                in_fence_fd: None,
                damage_clips: None,
                hotspot: None,
                color_encoding: None,
                color_range: None,
                pixel_blend_mode: Some(1),
            },
        );
        let mut expected_unsupported = AtomicReq::new();
        expected_unsupported.set(bare_props.handle, bare_props.fb_id, Some(fb));
        expected_unsupported.set(bare_props.handle, bare_props.crtc_id, Some(crtc));
        append_primary_plane_geometry(&mut expected_unsupported, bare_props, geom);
        assert_reqs_equal(&unsupported, &expected_unsupported);
    }

    #[test]
    fn async_flip_gate_blocks_on_pixel_blend_mode_transition() {
        let geometry = primary_plane_geometry(1920, 1080);
        let cursor = RecordedCursor::Shown(CommittedCursor {
            slot: 0,
            x: 10,
            y: 20,
            hotspot_x: 0,
            hotspot_y: 0,
        });
        let mut gate = AsyncFlipGate {
            supports_async_flip: true,
            pending_modeset: false,
            committed_geometry: Some(geometry),
            geometry,
            committed_cursor: Some(cursor),
            cursor,
            cursor_newly_uploaded: false,
            gamma_dirty: false,
            degamma_dirty: false,
            ctm_dirty: false,
            hdr_dirty: false,
            content_type_dirty: false,
            plane_color_pipeline_active_or_changing: false,
            primary_yuv_active_or_changing: false,
            committed_primary_blend_mode: Some(1),
            primary_blend_mode: Some(1),
            committed_primary_format_modifier: None,
            primary_format_modifier: None,
            committed_vrr_enabled: Some(false),
            vrr_enabled: false,
            overlays_active_or_detaching: false,
            drr_switch_pending: false,
        };
        assert_eq!(async_flip_block_reason(&gate), None);
        assert!(async_flip_is_allowed(&gate));

        gate.primary_blend_mode = Some(0);
        assert_eq!(async_flip_block_reason(&gate), Some(AsyncFlipBlock::Color));
        assert!(!async_flip_is_allowed(&gate));

        gate.committed_primary_blend_mode = None;
        gate.primary_blend_mode = Some(1);
        assert_eq!(async_flip_block_reason(&gate), Some(AsyncFlipBlock::Color));
        assert!(!async_flip_is_allowed(&gate));

        gate.committed_primary_blend_mode = Some(1);
        gate.primary_blend_mode = None;
        assert_eq!(async_flip_block_reason(&gate), None);
        assert!(async_flip_is_allowed(&gate));
    }

    #[test]
    fn async_flip_gate_blocks_primary_yuv_direct_scanout() {
        let geometry = primary_plane_geometry(1920, 1080);
        let cursor = RecordedCursor::Shown(CommittedCursor {
            slot: 0,
            x: 10,
            y: 20,
            hotspot_x: 0,
            hotspot_y: 0,
        });
        let mut gate = AsyncFlipGate {
            supports_async_flip: true,
            pending_modeset: false,
            committed_geometry: Some(geometry),
            geometry,
            committed_cursor: Some(cursor),
            cursor,
            cursor_newly_uploaded: false,
            gamma_dirty: false,
            degamma_dirty: false,
            ctm_dirty: false,
            hdr_dirty: false,
            content_type_dirty: false,
            plane_color_pipeline_active_or_changing: false,
            primary_yuv_active_or_changing: false,
            committed_primary_blend_mode: None,
            primary_blend_mode: None,
            committed_primary_format_modifier: None,
            primary_format_modifier: None,
            committed_vrr_enabled: Some(false),
            vrr_enabled: false,
            overlays_active_or_detaching: false,
            drr_switch_pending: false,
        };
        assert_eq!(async_flip_block_reason(&gate), None);
        assert!(async_flip_is_allowed(&gate));

        gate.primary_yuv_active_or_changing = true;
        assert_eq!(async_flip_block_reason(&gate), Some(AsyncFlipBlock::Color));
        assert!(!async_flip_is_allowed(&gate));
    }

    #[test]
    fn async_flip_gate_blocks_when_overlays_are_active_or_detaching() {
        let geometry = primary_plane_geometry(1920, 1080);
        let cursor = RecordedCursor::Shown(CommittedCursor {
            slot: 0,
            x: 10,
            y: 20,
            hotspot_x: 0,
            hotspot_y: 0,
        });
        let mut gate = AsyncFlipGate {
            supports_async_flip: true,
            pending_modeset: false,
            committed_geometry: Some(geometry),
            geometry,
            committed_cursor: Some(cursor),
            cursor,
            cursor_newly_uploaded: false,
            gamma_dirty: false,
            degamma_dirty: false,
            ctm_dirty: false,
            hdr_dirty: false,
            content_type_dirty: false,
            plane_color_pipeline_active_or_changing: false,
            primary_yuv_active_or_changing: false,
            committed_primary_blend_mode: Some(1),
            primary_blend_mode: Some(1),
            committed_primary_format_modifier: None,
            primary_format_modifier: None,
            committed_vrr_enabled: Some(false),
            vrr_enabled: false,
            overlays_active_or_detaching: false,
            drr_switch_pending: false,
        };
        assert_eq!(async_flip_block_reason(&gate), None);
        assert!(async_flip_is_allowed(&gate));

        gate.overlays_active_or_detaching = true;
        assert_eq!(async_flip_block_reason(&gate), Some(AsyncFlipBlock::Overlay));
        assert!(!async_flip_is_allowed(&gate));

        gate.overlays_active_or_detaching = false;
        gate.plane_color_pipeline_active_or_changing = true;
        assert_eq!(async_flip_block_reason(&gate), Some(AsyncFlipBlock::Color));
        assert!(!async_flip_is_allowed(&gate));
    }

    #[test]
    fn primary_plane_geometry_scaled_sets_16_16_src_distinct_from_crtc() {
        let geom = primary_plane_geometry_scaled(5120, 2880, 3840, 2160);
        assert_eq!(geom.crtc_x, 0);
        assert_eq!(geom.crtc_y, 0);
        assert_eq!(geom.crtc_width, 3840);
        assert_eq!(geom.crtc_height, 2160);
        assert_eq!(geom.src_x, 0);
        assert_eq!(geom.src_y, 0);
        assert_eq!(geom.src_width, 5120 << 16);
        assert_eq!(geom.src_height, 2880 << 16);
        assert_eq!(geom.values(), [0, 0, 3840, 2160, 0, 0, 5120 << 16, 2880 << 16]);
    }

    fn clean_cursor_only_gate() -> CursorOnlyGate {
        CursorOnlyGate {
            history_damage_empty: true,
            has_committed_primary: true,
            pending_modeset: false,
            force_full_redraw: false,
            color_dirty: false,
            hdr_update_pending: false,
            content_type_update_pending: false,
            vrr_changed: false,
            capture_or_mirror_active: false,
            presentation_feedbacks_empty: true,
            live_workspace_transition: false,
            protected_matches: true,
            cursor_changed: false,
            has_cursor_plane: true,
            drr_switch_pending: false,
            underlay_collapse_pending: false,
        }
    }

    #[test]
    fn cursor_only_gate_returns_noop_when_clean_and_cursor_unchanged() {
        let gate = clean_cursor_only_gate();
        assert_eq!(gate.decide(), CursorOnlyDecision::NoOp);

        let no_plane_gate = CursorOnlyGate { has_cursor_plane: false, ..gate };
        assert_eq!(no_plane_gate.decide(), CursorOnlyDecision::NoOp);
    }

    #[test]
    fn cursor_only_gate_returns_cursor_only_when_only_cursor_changed() {
        let gate = CursorOnlyGate { cursor_changed: true, ..clean_cursor_only_gate() };
        assert_eq!(gate.decide(), CursorOnlyDecision::CursorOnly);

        let no_plane_gate = CursorOnlyGate { has_cursor_plane: false, ..gate };
        assert_eq!(no_plane_gate.decide(), CursorOnlyDecision::FullPath);
    }

    #[test]
    fn cursor_only_gate_falls_back_on_any_dirty_kms_flag() {
        let base = CursorOnlyGate { cursor_changed: true, ..clean_cursor_only_gate() };
        assert_eq!(base.decide(), CursorOnlyDecision::CursorOnly);

        let dirty_cases = [
            CursorOnlyGate { history_damage_empty: false, ..base },
            CursorOnlyGate { has_committed_primary: false, ..base },
            CursorOnlyGate { pending_modeset: true, ..base },
            CursorOnlyGate { force_full_redraw: true, ..base },
            CursorOnlyGate { color_dirty: true, ..base },
            CursorOnlyGate { hdr_update_pending: true, ..base },
            CursorOnlyGate { content_type_update_pending: true, ..base },
            CursorOnlyGate { vrr_changed: true, ..base },
            CursorOnlyGate { capture_or_mirror_active: true, ..base },
            CursorOnlyGate { presentation_feedbacks_empty: false, ..base },
            CursorOnlyGate { live_workspace_transition: true, ..base },
            CursorOnlyGate { protected_matches: false, ..base },
        ];
        for gate in dirty_cases {
            assert_eq!(gate.decide(), CursorOnlyDecision::FullPath);
        }
    }

    #[test]
    fn cursor_only_and_async_gates_block_when_drr_switch_pending() {
        let geometry = primary_plane_geometry(1920, 1080);
        let cursor = RecordedCursor::Shown(CommittedCursor {
            slot: 0,
            x: 10,
            y: 20,
            hotspot_x: 0,
            hotspot_y: 0,
        });
        let async_gate = AsyncFlipGate {
            supports_async_flip: true,
            pending_modeset: false,
            committed_geometry: Some(geometry),
            geometry,
            committed_cursor: Some(cursor),
            cursor,
            cursor_newly_uploaded: false,
            gamma_dirty: false,
            degamma_dirty: false,
            ctm_dirty: false,
            hdr_dirty: false,
            content_type_dirty: false,
            plane_color_pipeline_active_or_changing: false,
            primary_yuv_active_or_changing: false,
            committed_primary_blend_mode: None,
            primary_blend_mode: None,
            committed_primary_format_modifier: None,
            primary_format_modifier: None,
            committed_vrr_enabled: Some(false),
            vrr_enabled: false,
            overlays_active_or_detaching: false,
            drr_switch_pending: true,
        };
        assert_eq!(async_flip_block_reason(&async_gate), Some(AsyncFlipBlock::Modeset));
        assert!(!async_flip_is_allowed(&async_gate));

        let cursor_only_gate = CursorOnlyGate {
            cursor_changed: true,
            drr_switch_pending: true,
            ..clean_cursor_only_gate()
        };
        assert_eq!(cursor_only_gate.decide(), CursorOnlyDecision::FullPath);

        let noop_gate = CursorOnlyGate {
            cursor_changed: false,
            drr_switch_pending: true,
            ..clean_cursor_only_gate()
        };
        assert_eq!(noop_gate.decide(), CursorOnlyDecision::FullPath);
    }

    fn clean_early_cursor_only_gate() -> EarlyCursorOnlyGate {
        EarlyCursorOnlyGate {
            scene_gen_matches: true,
            pending_damage_empty: true,
            has_committed_primary: true,
            primary_fb_valid: true,
            pending_modeset: false,
            color_dirty: false,
            hdr_update_pending: false,
            content_type_update_pending: false,
            vrr_changed: false,
            capture_or_mirror_active: false,
            lock_needs_full_damage: false,
            live_workspace_transition: false,
            protected_matches: true,
            drr_switch_pending: false,
            underlay_collapse_pending: false,
            last_presented_has_software_cursor: false,
            secondary_cursor_or_dnd_icon: false,
            cursor_plane_ready: true,
            cursor_needs_compositing: false,
            cursor_changed: false,
        }
    }

    #[test]
    fn early_cursor_only_gate_allows_cursor_only_over_valid_primary_and_blocks_each_guard() {
        let clean = clean_early_cursor_only_gate();
        assert_eq!(clean.decide(), CursorOnlyDecision::NoOp);

        let base = EarlyCursorOnlyGate { cursor_changed: true, ..clean };
        assert_eq!(base.decide(), CursorOnlyDecision::CursorOnly);

        let blocking_cases = [
            EarlyCursorOnlyGate { scene_gen_matches: false, ..base },
            EarlyCursorOnlyGate { pending_damage_empty: false, ..base },
            EarlyCursorOnlyGate { has_committed_primary: false, ..base },
            EarlyCursorOnlyGate { primary_fb_valid: false, ..base },
            EarlyCursorOnlyGate { pending_modeset: true, ..base },
            EarlyCursorOnlyGate { color_dirty: true, ..base },
            EarlyCursorOnlyGate { hdr_update_pending: true, ..base },
            EarlyCursorOnlyGate { content_type_update_pending: true, ..base },
            EarlyCursorOnlyGate { vrr_changed: true, ..base },
            EarlyCursorOnlyGate { capture_or_mirror_active: true, ..base },
            EarlyCursorOnlyGate { lock_needs_full_damage: true, ..base },
            EarlyCursorOnlyGate { live_workspace_transition: true, ..base },
            EarlyCursorOnlyGate { protected_matches: false, ..base },
            EarlyCursorOnlyGate { drr_switch_pending: true, ..base },
            EarlyCursorOnlyGate { last_presented_has_software_cursor: true, ..base },
            EarlyCursorOnlyGate { secondary_cursor_or_dnd_icon: true, ..base },
            EarlyCursorOnlyGate { cursor_plane_ready: false, ..base },
            EarlyCursorOnlyGate { cursor_needs_compositing: true, ..base },
            // cursor_plane_ready == false must also force FullPath when cursor_changed == false
            // so backoff frame counters can advance.
            EarlyCursorOnlyGate { cursor_plane_ready: false, ..clean },
        ];
        for gate in blocking_cases {
            assert_eq!(gate.decide(), CursorOnlyDecision::FullPath);
        }
    }

    #[test]
    fn cursor_only_and_early_gates_return_full_path_when_underlay_collapse_pending() {
        let cursor_changed_gate = CursorOnlyGate {
            cursor_changed: true,
            underlay_collapse_pending: true,
            ..clean_cursor_only_gate()
        };
        assert_eq!(cursor_changed_gate.decide(), CursorOnlyDecision::FullPath);

        let cursor_unchanged_gate = CursorOnlyGate {
            cursor_changed: false,
            underlay_collapse_pending: true,
            ..clean_cursor_only_gate()
        };
        assert_eq!(cursor_unchanged_gate.decide(), CursorOnlyDecision::FullPath);

        let early_cursor_changed_gate = EarlyCursorOnlyGate {
            cursor_changed: true,
            underlay_collapse_pending: true,
            ..clean_early_cursor_only_gate()
        };
        assert_eq!(early_cursor_changed_gate.decide(), CursorOnlyDecision::FullPath);

        let early_cursor_unchanged_gate = EarlyCursorOnlyGate {
            cursor_changed: false,
            underlay_collapse_pending: true,
            ..clean_early_cursor_only_gate()
        };
        assert_eq!(early_cursor_unchanged_gate.decide(), CursorOnlyDecision::FullPath);
    }

    #[test]
    fn buffer_damage_to_mode_rects_clamps_to_buffer_bounds_and_handles_none() {
        assert!(buffer_damage_to_mode_rects(None, 1920, 1080).is_empty());

        let empty = DamageRegion::new();
        assert!(buffer_damage_to_mode_rects(Some(&empty), 1920, 1080).is_empty());

        let mut damage = DamageRegion::new();
        damage.add_rect(RectI::new(-10, -5, 30, 25).unwrap());
        damage.add_rect(RectI::new(1900, 1070, 50, 30).unwrap());
        damage.add_rect(RectI::new(2000, 0, 10, 10).unwrap());

        assert_eq!(
            buffer_damage_to_mode_rects(Some(&damage), 1920, 1080),
            vec![
                ModeRect { x1: 0, y1: 0, x2: 20, y2: 20 },
                ModeRect { x1: 1900, y1: 1070, x2: 1920, y2: 1080 },
            ]
        );
        assert!(buffer_damage_to_mode_rects(Some(&damage), 0, 1080).is_empty());
    }

    #[test]
    fn direct_scanout_and_overlay_damage_clips_require_steady_state_surface_and_geometry_and_block_async(
    ) {
        use crate::{
            clients::{ClientId, Resolved},
            protocol_generated::WlSurfaceId,
            state::ObjectId,
        };

        let surf_a =
            Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(1), ObjectId::from(1usize));
        let surf_b =
            Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(2), ObjectId::from(2usize));
        let geom_a = primary_plane_geometry(1920, 1080);
        let geom_b = primary_plane_geometry(1280, 720);

        // Steady-state direct scanout succeeds.
        assert!(direct_scanout_can_send_damage_clips(
            true,
            true,
            false,
            false,
            false,
            Some(CommittedFramebufferKind::DirectScanout),
            Some(surf_a),
            Some(geom_a),
            surf_a,
            geom_a,
            true,
        ));
        // Any transition / mismatch / async / color change / empty damage / disabled flag forces false.
        assert!(!direct_scanout_can_send_damage_clips(
            false,
            true,
            false,
            false,
            false,
            Some(CommittedFramebufferKind::DirectScanout),
            Some(surf_a),
            Some(geom_a),
            surf_a,
            geom_a,
            true,
        ));
        assert!(!direct_scanout_can_send_damage_clips(
            true,
            false,
            false,
            false,
            false,
            Some(CommittedFramebufferKind::DirectScanout),
            Some(surf_a),
            Some(geom_a),
            surf_a,
            geom_a,
            true,
        ));
        assert!(!direct_scanout_can_send_damage_clips(
            true,
            true,
            true,
            false,
            false,
            Some(CommittedFramebufferKind::DirectScanout),
            Some(surf_a),
            Some(geom_a),
            surf_a,
            geom_a,
            true,
        ));
        assert!(!direct_scanout_can_send_damage_clips(
            true,
            true,
            false,
            true,
            false,
            Some(CommittedFramebufferKind::DirectScanout),
            Some(surf_a),
            Some(geom_a),
            surf_a,
            geom_a,
            true,
        ));
        assert!(!direct_scanout_can_send_damage_clips(
            true,
            true,
            false,
            false,
            false,
            Some(CommittedFramebufferKind::RenderBuffer),
            Some(surf_a),
            Some(geom_a),
            surf_a,
            geom_a,
            true,
        ));
        assert!(!direct_scanout_can_send_damage_clips(
            true,
            true,
            false,
            false,
            false,
            Some(CommittedFramebufferKind::DirectScanout),
            Some(surf_b),
            Some(geom_a),
            surf_a,
            geom_a,
            true,
        ));
        assert!(!direct_scanout_can_send_damage_clips(
            true,
            true,
            false,
            false,
            false,
            Some(CommittedFramebufferKind::DirectScanout),
            Some(surf_a),
            Some(geom_b),
            surf_a,
            geom_a,
            true,
        ));
        assert!(!direct_scanout_can_send_damage_clips(
            true,
            true,
            false,
            false,
            false,
            Some(CommittedFramebufferKind::DirectScanout),
            Some(surf_a),
            Some(geom_a),
            surf_a,
            geom_a,
            false,
        ));

        // Hardware overlays require matching (plane_id, surface_key, geometry).
        let plane_1 = PlaneId::new(100).unwrap();
        let plane_2 = PlaneId::new(101).unwrap();
        let overlay_geom = PrimaryPlaneGeometry {
            crtc_x: 100,
            crtc_y: 50,
            crtc_width: 640,
            crtc_height: 360,
            src_x: 0,
            src_y: 0,
            src_width: 640 << 16,
            src_height: 360 << 16,
        };
        let committed_overlays = vec![(plane_1, surf_a, overlay_geom)];
        assert!(overlay_can_send_damage_clips(
            true,
            true,
            &committed_overlays,
            plane_1,
            surf_a,
            overlay_geom,
            true,
        ));
        // Wrong plane, wrong surface, moved/resized geometry, empty rects, or missing prop -> false.
        assert!(!overlay_can_send_damage_clips(
            true,
            true,
            &committed_overlays,
            plane_2,
            surf_a,
            overlay_geom,
            true,
        ));
        assert!(!overlay_can_send_damage_clips(
            true,
            true,
            &committed_overlays,
            plane_1,
            surf_b,
            overlay_geom,
            true,
        ));
        assert!(!overlay_can_send_damage_clips(
            true,
            true,
            &committed_overlays,
            plane_1,
            surf_a,
            PrimaryPlaneGeometry { crtc_x: 101, ..overlay_geom },
            true,
        ));
        assert!(!overlay_can_send_damage_clips(
            true,
            true,
            &committed_overlays,
            plane_1,
            surf_a,
            overlay_geom,
            false,
        ));
        assert!(!overlay_can_send_damage_clips(
            false,
            true,
            &committed_overlays,
            plane_1,
            surf_a,
            overlay_geom,
            true,
        ));
        assert!(!overlay_can_send_damage_clips(
            true,
            false,
            &committed_overlays,
            plane_1,
            surf_a,
            overlay_geom,
            true,
        ));
    }

    #[test]
    fn composited_submit_restages_primary_geometry_after_scaled_direct_scanout() {
        let crtc = CrtcId::new(40).unwrap();
        let fb = FbId::new(50).unwrap();
        let primary_props = test_plane_props(100, true, false);
        let requested_geom = primary_plane_geometry_scaled(2880, 1800, 2880, 1800);
        let scaled_scanout_geom = primary_plane_geometry_scaled(1920, 1080, 2880, 1800);
        let modeset_geom = primary_plane_geometry_scaled(3840, 2160, 3840, 2160);

        // Exiting scaled direct scanout with pending_modeset == None must restage requested_geom.
        let restage =
            composited_primary_geometry_to_stage(None, Some(scaled_scanout_geom), requested_geom);
        assert_eq!(restage, Some(requested_geom));
        assert_eq!(
            composited_primary_geometry_to_stage(None, None, requested_geom),
            Some(requested_geom)
        );
        assert_eq!(
            composited_primary_geometry_to_stage(None, Some(requested_geom), requested_geom),
            None
        );
        assert_eq!(
            composited_primary_geometry_to_stage(
                Some(modeset_geom),
                Some(requested_geom),
                requested_geom,
            ),
            Some(modeset_geom)
        );

        let mut staged = AtomicReq::new();
        stage_plane_commit(
            &mut staged,
            &PlaneCommit::Attach {
                props: primary_props,
                crtc: Some(crtc),
                fb: Some(fb),
                geometry: restage,
                in_fence_fd: Some(-1),
                damage_clips: Some(0),
                hotspot: None,
                color_encoding: None,
                color_range: None,
                pixel_blend_mode: None,
            },
        );
        let mut expected = AtomicReq::new();
        expected.set(primary_props.handle, primary_props.fb_id, Some(fb));
        expected.set(primary_props.handle, primary_props.crtc_id, Some(crtc));
        append_primary_plane_geometry(&mut expected, primary_props, requested_geom);
        expected.set(primary_props.handle, primary_props.in_fence_fd.unwrap(), -1i64);
        expected.set(primary_props.handle, primary_props.fb_damage_clips.unwrap(), 0u64);
        assert_reqs_equal(&staged, &expected);
    }

    #[test]
    fn async_flip_gate_blocks_scaled_primary_geometry() {
        let cursor = RecordedCursor::Shown(CommittedCursor {
            slot: 0,
            x: 10,
            y: 20,
            hotspot_x: 0,
            hotspot_y: 0,
        });
        let unscaled = primary_plane_geometry(2880, 1800);
        let scaled_both = primary_plane_geometry_scaled(1920, 1080, 2880, 1800);
        let scaled_width = primary_plane_geometry_scaled(1920, 1800, 2880, 1800);
        let scaled_height = primary_plane_geometry_scaled(2880, 1080, 2880, 1800);

        let make_gate = |geometry| AsyncFlipGate {
            supports_async_flip: true,
            pending_modeset: false,
            committed_geometry: Some(geometry),
            geometry,
            committed_cursor: Some(cursor),
            cursor,
            cursor_newly_uploaded: false,
            gamma_dirty: false,
            degamma_dirty: false,
            ctm_dirty: false,
            hdr_dirty: false,
            content_type_dirty: false,
            plane_color_pipeline_active_or_changing: false,
            primary_yuv_active_or_changing: false,
            committed_primary_blend_mode: None,
            primary_blend_mode: None,
            committed_primary_format_modifier: None,
            primary_format_modifier: None,
            committed_vrr_enabled: Some(false),
            vrr_enabled: false,
            overlays_active_or_detaching: false,
            drr_switch_pending: false,
        };

        assert_eq!(async_flip_block_reason(&make_gate(unscaled)), None);
        assert!(async_flip_is_allowed(&make_gate(unscaled)));

        for scaled in [scaled_both, scaled_width, scaled_height] {
            let gate = make_gate(scaled);
            assert_eq!(async_flip_block_reason(&gate), Some(AsyncFlipBlock::Geometry));
            assert!(!async_flip_is_allowed(&gate));
        }
    }

    #[test]
    fn underlay_primary_geometry_preserves_window_origin_and_scaled_src() {
        let screen = RectI::new(0, 0, 1920, 1080).unwrap();
        let bounds = RectI::new(120, 48, 1280, 720).unwrap();
        let geom = underlay_primary_geometry(bounds, (1920, 1080), screen, screen);
        assert_eq!(
            geom,
            PrimaryPlaneGeometry {
                crtc_x: 120,
                crtc_y: 48,
                crtc_width: 1280,
                crtc_height: 720,
                src_x: 0,
                src_y: 0,
                src_width: 1920 << 16,
                src_height: 1080 << 16,
            }
        );
    }

    #[test]
    fn underlay_primary_geometry_maps_hw_kms_bounds_with_outward_rounding() {
        let output_bounds = RectI::new(0, 0, 3600, 2330).unwrap();
        let crtc_bounds = RectI::new(0, 0, 2880, 1864).unwrap();

        // Exact divisible coordinates (4/5 scale factor).
        let exact = underlay_primary_geometry(
            RectI::new(100, 50, 1600, 900).unwrap(),
            (1920, 1080),
            output_bounds,
            crtc_bounds,
        );
        assert_eq!(
            exact,
            PrimaryPlaneGeometry {
                crtc_x: 80,
                crtc_y: 40,
                crtc_width: 1280,
                crtc_height: 720,
                src_x: 0,
                src_y: 0,
                src_width: 1920 << 16,
                src_height: 1080 << 16,
            }
        );

        // Non-divisible coordinates: origin rounds down (floor) and far edge rounds up (ceil)
        // so Primary always covers the TransparentCutout hole with zero subpixel seam.
        let bounds = RectI::new(101, 51, 1601, 901).unwrap();
        let rounded = underlay_primary_geometry(bounds, (1920, 1080), output_bounds, crtc_bounds);
        assert_eq!(
            rounded,
            PrimaryPlaneGeometry {
                crtc_x: 80,
                crtc_y: 40,
                crtc_width: 1282,
                crtc_height: 722,
                src_x: 0,
                src_y: 0,
                src_width: 1920 << 16,
                src_height: 1080 << 16,
            }
        );
        assert!(rounded.crtc_x * 3600 <= 101 * 2880);
        assert!((rounded.crtc_x + rounded.crtc_width) * 3600 >= (101 + 1601) * 2880);
        assert!(rounded.crtc_y * 2330 <= 51 * 1864);
        assert!((rounded.crtc_y + rounded.crtc_height) * 2330 >= (51 + 901) * 1864);

        // Full-output and right/bottom-edge bounds remain clamped inside crtc_bounds.
        let full =
            underlay_primary_geometry(output_bounds, (3600, 2330), output_bounds, crtc_bounds);
        assert_eq!(full.crtc_x, 0);
        assert_eq!(full.crtc_y, 0);
        assert_eq!(full.crtc_width, 2880);
        assert_eq!(full.crtc_height, 1864);

        let edge = underlay_primary_geometry(
            RectI::new(3599, 2329, 1, 1).unwrap(),
            (64, 64),
            output_bounds,
            crtc_bounds,
        );
        assert!(edge.crtc_x + edge.crtc_width <= 2880);
        assert!(edge.crtc_y + edge.crtc_height <= 1864);
        assert!(edge.crtc_width >= 1);
        assert!(edge.crtc_height >= 1);
    }

    #[test]
    fn underlay_overlay_geometry_scales_output_bounds_to_crtc_bounds() {
        let output_bounds = RectI::new(0, 0, 3600, 2330).unwrap();
        let crtc_bounds = RectI::new(0, 0, 2880, 1864).unwrap();
        assert_eq!(
            underlay_overlay_geometry(output_bounds, crtc_bounds),
            PrimaryPlaneGeometry {
                crtc_x: 0,
                crtc_y: 0,
                crtc_width: 2880,
                crtc_height: 1864,
                src_x: 0,
                src_y: 0,
                src_width: 3600 << 16,
                src_height: 2330 << 16,
            }
        );

        assert_eq!(
            underlay_overlay_geometry(crtc_bounds, crtc_bounds),
            PrimaryPlaneGeometry {
                crtc_x: 0,
                crtc_y: 0,
                crtc_width: 2880,
                crtc_height: 1864,
                src_x: 0,
                src_y: 0,
                src_width: 2880 << 16,
                src_height: 1864 << 16,
            }
        );
    }

    #[test]
    fn underlay_needs_test_only_skips_steady_state_and_retests_on_change() {
        let overlay_a = PlaneId::new(100).unwrap();
        let overlay_b = PlaneId::new(101).unwrap();
        let screen = RectI::new(0, 0, 1920, 1080).unwrap();
        let geom_a = underlay_primary_geometry(
            RectI::new(10, 20, 800, 600).unwrap(),
            (800, 600),
            screen,
            screen,
        );
        let geom_b = underlay_primary_geometry(
            RectI::new(12, 20, 800, 600).unwrap(),
            (800, 600),
            screen,
            screen,
        );
        let color_a = ColoropId::new(500).unwrap();

        let key_a = UnderlayTestKey {
            overlay_plane_id: overlay_a,
            primary_geometry: geom_a,
            primary_fourcc: DrmFourcc::Nv12,
            primary_modifier: super::super::Modifier::LINEAR,
            primary_blend_mode: Some(0),
            primary_color_encoding: Some(1),
            primary_color_range: Some(1),
            primary_color_pipeline_head: Some(color_a),
            cursor_active: false,
        };

        assert!(underlay_needs_test_only(false, Some(key_a), key_a));
        assert!(underlay_needs_test_only(true, None, key_a));
        assert!(!underlay_needs_test_only(true, Some(key_a), key_a));

        let mut changed_plane = key_a;
        changed_plane.overlay_plane_id = overlay_b;
        assert!(underlay_needs_test_only(true, Some(key_a), changed_plane));

        let mut changed_geom = key_a;
        changed_geom.primary_geometry = geom_b;
        assert!(underlay_needs_test_only(true, Some(key_a), changed_geom));

        let mut changed_fourcc = key_a;
        changed_fourcc.primary_fourcc = DrmFourcc::Xrgb8888;
        assert!(underlay_needs_test_only(true, Some(key_a), changed_fourcc));

        let mut changed_modifier = key_a;
        changed_modifier.primary_modifier = super::super::Modifier(42);
        assert!(underlay_needs_test_only(true, Some(key_a), changed_modifier));

        let mut changed_blend = key_a;
        changed_blend.primary_blend_mode = Some(1);
        assert!(underlay_needs_test_only(true, Some(key_a), changed_blend));

        let mut changed_encoding = key_a;
        changed_encoding.primary_color_encoding = Some(2);
        assert!(underlay_needs_test_only(true, Some(key_a), changed_encoding));

        let mut changed_range = key_a;
        changed_range.primary_color_range = Some(0);
        assert!(underlay_needs_test_only(true, Some(key_a), changed_range));

        let mut changed_pipeline = key_a;
        changed_pipeline.primary_color_pipeline_head = None;
        assert!(underlay_needs_test_only(true, Some(key_a), changed_pipeline));

        let mut changed_cursor = key_a;
        changed_cursor.cursor_active = true;
        assert!(underlay_needs_test_only(true, Some(key_a), changed_cursor));
    }

    #[test]
    fn direct_scanout_damage_clips_rejects_underlay_fb_kind() {
        use crate::{
            clients::{ClientId, Resolved},
            protocol_generated::WlSurfaceId,
            state::ObjectId,
        };

        let surf =
            Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(1), ObjectId::from(1usize));
        let geom = primary_plane_geometry(1920, 1080);

        assert!(!direct_scanout_can_send_damage_clips(
            true,
            true,
            false,
            false,
            false,
            Some(CommittedFramebufferKind::Underlay),
            Some(surf),
            Some(geom),
            surf,
            geom,
            true,
        ));
    }

    #[test]
    fn underlay_can_send_damage_clips_requires_steady_state_underlay_kind() {
        use crate::{
            clients::{ClientId, Resolved},
            protocol_generated::WlSurfaceId,
            state::ObjectId,
        };

        let surf_a =
            Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(1), ObjectId::from(1usize));
        let surf_b =
            Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(2), ObjectId::from(2usize));
        let screen = RectI::new(0, 0, 1920, 1080).unwrap();
        let geom_a = underlay_primary_geometry(
            RectI::new(10, 20, 1280, 720).unwrap(),
            (1280, 720),
            screen,
            screen,
        );
        let geom_b = underlay_primary_geometry(
            RectI::new(12, 20, 1280, 720).unwrap(),
            (1280, 720),
            screen,
            screen,
        );

        // Steady-state Underlay succeeds.
        assert!(underlay_can_send_damage_clips(
            true,
            true,
            false,
            false,
            Some(CommittedFramebufferKind::Underlay),
            Some(surf_a),
            Some(geom_a),
            surf_a,
            geom_a,
            true,
        ));

        // Transitions from DirectScanout, RenderBuffer, or None are rejected.
        for kind in [
            Some(CommittedFramebufferKind::DirectScanout),
            Some(CommittedFramebufferKind::RenderBuffer),
            None,
        ] {
            assert!(!underlay_can_send_damage_clips(
                true,
                true,
                false,
                false,
                kind,
                Some(surf_a),
                Some(geom_a),
                surf_a,
                geom_a,
                true,
            ));
        }

        // Disabled flag, missing prop, color/HDR change, surface change, geometry change, or empty rects are rejected.
        assert!(!underlay_can_send_damage_clips(
            false,
            true,
            false,
            false,
            Some(CommittedFramebufferKind::Underlay),
            Some(surf_a),
            Some(geom_a),
            surf_a,
            geom_a,
            true,
        ));
        assert!(!underlay_can_send_damage_clips(
            true,
            false,
            false,
            false,
            Some(CommittedFramebufferKind::Underlay),
            Some(surf_a),
            Some(geom_a),
            surf_a,
            geom_a,
            true,
        ));
        assert!(!underlay_can_send_damage_clips(
            true,
            true,
            true,
            false,
            Some(CommittedFramebufferKind::Underlay),
            Some(surf_a),
            Some(geom_a),
            surf_a,
            geom_a,
            true,
        ));
        assert!(!underlay_can_send_damage_clips(
            true,
            true,
            false,
            false,
            Some(CommittedFramebufferKind::Underlay),
            Some(surf_b),
            Some(geom_a),
            surf_a,
            geom_a,
            true,
        ));
        assert!(!underlay_can_send_damage_clips(
            true,
            true,
            false,
            false,
            Some(CommittedFramebufferKind::Underlay),
            Some(surf_a),
            Some(geom_b),
            surf_a,
            geom_a,
            true,
        ));
        assert!(!underlay_can_send_damage_clips(
            true,
            true,
            false,
            false,
            Some(CommittedFramebufferKind::Underlay),
            Some(surf_a),
            Some(geom_a),
            surf_a,
            geom_a,
            false,
        ));
    }

    #[test]
    fn cursor_commit_in_fence_fd_drops_raw_fd_when_in_fence_disabled() {
        assert_eq!(cursor_commit_in_fence_fd(true, true, true, true, Some(42)), None);
        assert_eq!(cursor_commit_in_fence_fd(false, true, true, true, Some(42)), Some(42));
        assert_eq!(cursor_commit_in_fence_fd(false, true, true, true, None), Some(-1));
        assert_eq!(cursor_commit_in_fence_fd(false, false, true, true, Some(42)), Some(-1));
        assert_eq!(cursor_commit_in_fence_fd(false, false, true, false, Some(42)), None);
        assert_eq!(cursor_commit_in_fence_fd(false, true, false, true, Some(42)), Some(-1));
        assert_eq!(cursor_commit_in_fence_fd(false, true, false, false, Some(42)), None);
    }

    #[test]
    fn underlay_primary_color_changing_detects_yuv_encoding_range_and_pipeline_head_switch() {
        let overlay_a = PlaneId::new(100).unwrap();
        let screen = RectI::new(0, 0, 1920, 1080).unwrap();
        let geom_a = underlay_primary_geometry(
            RectI::new(0, 0, 1920, 1080).unwrap(),
            (1920, 1080),
            screen,
            screen,
        );
        let color_a = ColoropId::new(500).unwrap();
        let color_b = ColoropId::new(501).unwrap();

        let committed = UnderlayTestKey {
            overlay_plane_id: overlay_a,
            primary_geometry: geom_a,
            primary_fourcc: DrmFourcc::Nv12,
            primary_modifier: super::super::Modifier::LINEAR,
            primary_blend_mode: Some(0),
            primary_color_encoding: Some(1),
            primary_color_range: Some(1),
            primary_color_pipeline_head: Some(color_a),
            cursor_active: false,
        };

        assert!(!underlay_primary_color_changing(
            false,
            true,
            true,
            true,
            true,
            Some(committed),
            Some(1),
            Some(1),
            Some(color_a),
        ));
        assert!(!underlay_primary_color_changing(
            false,
            true,
            true,
            true,
            true,
            None,
            Some(1),
            Some(1),
            Some(color_a),
        ));
        assert!(underlay_primary_color_changing(
            true,
            true,
            true,
            true,
            true,
            Some(committed),
            Some(1),
            Some(1),
            Some(color_a),
        ));
        assert!(underlay_primary_color_changing(
            false,
            false,
            true,
            true,
            true,
            Some(committed),
            Some(1),
            Some(1),
            Some(color_a),
        ));
        assert!(underlay_primary_color_changing(
            false,
            true,
            true,
            false,
            true,
            Some(committed),
            Some(1),
            Some(1),
            Some(color_a),
        ));
        assert!(underlay_primary_color_changing(
            false,
            true,
            true,
            true,
            true,
            Some(committed),
            Some(2),
            Some(1),
            Some(color_a),
        ));
        assert!(underlay_primary_color_changing(
            false,
            true,
            true,
            true,
            true,
            Some(committed),
            Some(1),
            Some(0),
            Some(color_a),
        ));
        assert!(underlay_primary_color_changing(
            false,
            true,
            true,
            true,
            true,
            Some(committed),
            Some(1),
            Some(1),
            Some(color_b),
        ));
    }

    #[test]
    fn async_flip_gate_blocks_on_primary_format_or_modifier_change() {
        let geometry = primary_plane_geometry(1920, 1080);
        let cursor = RecordedCursor::Shown(CommittedCursor {
            slot: 0,
            x: 10,
            y: 20,
            hotspot_x: 0,
            hotspot_y: 0,
        });
        let mut gate = AsyncFlipGate {
            supports_async_flip: true,
            pending_modeset: false,
            committed_geometry: Some(geometry),
            geometry,
            committed_cursor: Some(cursor),
            cursor,
            cursor_newly_uploaded: false,
            gamma_dirty: false,
            degamma_dirty: false,
            ctm_dirty: false,
            hdr_dirty: false,
            content_type_dirty: false,
            plane_color_pipeline_active_or_changing: false,
            primary_yuv_active_or_changing: false,
            committed_primary_blend_mode: None,
            primary_blend_mode: None,
            committed_primary_format_modifier: Some((DrmFourcc::Xrgb8888, 0)),
            primary_format_modifier: Some((DrmFourcc::Xrgb8888, 0)),
            committed_vrr_enabled: Some(false),
            vrr_enabled: false,
            overlays_active_or_detaching: false,
            drr_switch_pending: false,
        };
        assert_eq!(async_flip_block_reason(&gate), None);
        assert!(async_flip_is_allowed(&gate));

        gate.primary_format_modifier = Some((DrmFourcc::Xrgb2101010, 0));
        assert_eq!(async_flip_block_reason(&gate), Some(AsyncFlipBlock::Color));
        assert!(!async_flip_is_allowed(&gate));

        gate.primary_format_modifier = Some((DrmFourcc::Xrgb8888, 1));
        assert_eq!(async_flip_block_reason(&gate), Some(AsyncFlipBlock::Color));
        assert!(!async_flip_is_allowed(&gate));

        gate.committed_primary_format_modifier = None;
        gate.primary_format_modifier = Some((DrmFourcc::Xrgb8888, 0));
        assert_eq!(async_flip_block_reason(&gate), Some(AsyncFlipBlock::Color));
        assert!(!async_flip_is_allowed(&gate));
    }

    #[test]
    fn direct_scanout_and_underlay_damage_clips_block_on_format_or_modifier_change() {
        use crate::{
            clients::{ClientId, Resolved},
            protocol_generated::WlSurfaceId,
            state::ObjectId,
        };

        let surf =
            Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(1), ObjectId::from(1usize));
        let geom = primary_plane_geometry(1920, 1080);

        assert!(direct_scanout_can_send_damage_clips(
            true,
            true,
            false,
            false,
            false,
            Some(CommittedFramebufferKind::DirectScanout),
            Some(surf),
            Some(geom),
            surf,
            geom,
            true,
        ));
        assert!(!direct_scanout_can_send_damage_clips(
            true,
            true,
            false,
            false,
            true,
            Some(CommittedFramebufferKind::DirectScanout),
            Some(surf),
            Some(geom),
            surf,
            geom,
            true,
        ));

        assert!(underlay_can_send_damage_clips(
            true,
            true,
            false,
            false,
            Some(CommittedFramebufferKind::Underlay),
            Some(surf),
            Some(geom),
            surf,
            geom,
            true,
        ));
        assert!(!underlay_can_send_damage_clips(
            true,
            true,
            false,
            true,
            Some(CommittedFramebufferKind::Underlay),
            Some(surf),
            Some(geom),
            surf,
            geom,
            true,
        ));
    }
}
