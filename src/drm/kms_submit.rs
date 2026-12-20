use crate::{region::DamageRegion, state::OutputId, sync::BufferReleaseToken};

use super::{
    CursorPlaneCandidate, DirectScanoutCandidate, DirectScanoutSubmitError, Drm,
    RecordedEffectState, SceneItemState, SubmissionPresentationFeedback,
    SubmittedFrameRegistration, SurfaceKey,
};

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
