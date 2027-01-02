use std::{
    collections::{BTreeMap, VecDeque},
    time::Instant,
};

use super::{
    CompletedSubmission, DamageRegion, ExternalScanoutFb, FbId, OutputSubmission, PlaneId,
    RecordedEffectState, RectI, RenderBuffer, SceneItemState, SubmissionPresentationFeedback,
    SubmittedFrame, SurfaceKey, UnderlayOverlayRedraw, UnderlayOverlaySwapchain,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PipelinePhase {
    Idle,
    Rendering,
    WaitingForFlip,
}

impl Default for PipelinePhase {
    fn default() -> Self {
        Self::Idle
    }
}

#[derive(Debug)]
pub(super) struct OutputPipeline {
    buffers: [RenderBuffer; 2],
    underlay_overlay: Option<UnderlayOverlaySwapchain>,
    core: OutputPipelineCore,
}

#[derive(Debug, Default)]
pub(super) struct OutputPipelineCore {
    phase: PipelinePhase,
    displayed_buffer_index: usize,
    render_buffer_index: usize,
    present_count: u64,
    damage_history: VecDeque<DamageRegion>,
    last_scene: Vec<SceneItemState>,
    last_surface_revisions: BTreeMap<SurfaceKey, u64>,
    last_effects: Vec<RecordedEffectState>,
    force_full_redraw_generation: u64,
    completed_full_redraw_generation: u64,
    planned_full_redraw_generation: Option<u64>,
    submitted_full_redraw_generation: Option<u64>,
    commits_stopped: bool,
    rendered_buffer_present_id: [Option<u64>; 2],
    in_flight_frame: Option<SubmittedFrame>,
    displayed_external_fb: Option<ExternalScanoutFb>,
    retiring_external_fbs: Vec<ExternalScanoutFb>,
    displayed_overlay_fbs: Vec<ExternalScanoutFb>,
    retiring_overlay_fbs: Vec<ExternalScanoutFb>,
    displayed_cursor_slot: Option<usize>,
    retiring_cursor_slot: Option<usize>,
    next_submission_id: u64,
    waiting_for_flip_since: Option<Instant>,
    pending_damage: Vec<PendingDamage>,
    open_damage_generation: u64,
    planned_damage_through: Option<u64>,
    submitted_damage_through: Option<u64>,
    last_presented_protected: Option<bool>,
    /// Monotonic counter invalidated whenever the currently scanned-out primary FB
    /// (composited OR direct-scanout) can no longer be reused as-is for CursorOnly.
    primary_invalidation_generation: u64,
    completed_primary_generation: u64,
    planned_primary_generation: Option<u64>,
    submitted_primary_generation: Option<u64>,
    /// Protection flag (`submission.protected`) of the currently scanned-out primary FB
    /// (set on BOTH `Composited` and `DirectScanout`; preserved on `CursorOnly`/`ModeFastset`).
    last_scanned_out_protected: Option<bool>,
    /// Per-output `Output::scene_dirty_gen` captured for the currently planned/submitted/presented primary FB.
    planned_scene_gen: Option<u64>,
    submitted_scene_gen: Option<u64>,
    presented_scene_gen: Option<u64>,
    /// Whether the currently scanned-out primary FB has a seat0 software cursor baked in.
    planned_has_software_cursor: bool,
    submitted_has_software_cursor: bool,
    last_presented_has_software_cursor: bool,
    underlay_active: bool,
    displayed_overlay_index: usize,
    render_overlay_index: usize,
    overlay_present_count: u64,
    rendered_overlay_present_id: [Option<u64>; 2],
    overlay_damage_history: VecDeque<DamageRegion>,
    overlay_full_redraw_generation: u64,
    planned_overlay_full_redraw_generation: Option<u64>,
    submitted_overlay_full_redraw_generation: Option<u64>,
    completed_overlay_full_redraw_generation: u64,
    overlay_last_scene: Vec<SceneItemState>,
    overlay_last_effects: Vec<RecordedEffectState>,
    overlay_last_underlay: Option<(SurfaceKey, RectI)>,
    underlay_preempt_surface: Option<SurfaceKey>,
}

fn damage_region_pixels(damage: &DamageRegion) -> u64 {
    damage
        .rects()
        .iter()
        .map(|r| (r.width.max(0) as u64) * (r.height.max(0) as u64))
        .sum()
}

#[derive(Clone, Debug)]
struct PendingDamage {
    generation: u64,
    region: DamageRegion,
}

impl OutputPipeline {
    /// Use buffers of a new mode. Only while idle with no frame in flight.
    pub(super) fn replace_buffers(&mut self, buffers: [RenderBuffer; 2]) -> [RenderBuffer; 2] {
        self.restore_buffers(buffers, 0)
    }

    /// Restore previously retired buffers and their displayed front-buffer index.
    /// Only while idle with no frame in flight.
    pub(super) fn restore_buffers(
        &mut self,
        buffers: [RenderBuffer; 2],
        displayed_buffer_index: usize,
    ) -> [RenderBuffer; 2] {
        let old = std::mem::replace(&mut self.buffers, buffers);
        self.core.restore_buffers_state(displayed_buffer_index);
        old
    }

    pub(super) fn new(buffers: [RenderBuffer; 2]) -> Self {
        Self {
            buffers,
            underlay_overlay: None,
            core: OutputPipelineCore::new(),
        }
    }

    pub(super) fn phase(&self) -> PipelinePhase {
        self.core.phase()
    }

    pub(super) fn begin_render(&mut self) -> bool {
        self.core.begin_render()
    }

    pub(super) fn mark_render_failed(&mut self) {
        self.core.mark_render_failed();
    }

    pub(super) fn mark_frame_idle(&mut self) {
        self.core.mark_frame_idle();
    }

    pub(super) fn render_buffer(&self) -> &RenderBuffer {
        &self.buffers[self.core.render_buffer_index]
    }

    pub(super) fn render_buffer_mut(&mut self) -> &mut RenderBuffer {
        &mut self.buffers[self.core.render_buffer_index]
    }

    pub(super) fn displayed_buffer(&self) -> &RenderBuffer {
        &self.buffers[self.core.displayed_buffer_index]
    }

    pub(super) fn displayed_buffer_mut(&mut self) -> &mut RenderBuffer {
        &mut self.buffers[self.core.displayed_buffer_index]
    }

    pub(super) fn last_presented_protected(&self) -> Option<bool> {
        self.core.last_presented_protected
    }

    pub(super) fn last_scanned_out_protected(&self) -> Option<bool> {
        self.core.last_scanned_out_protected()
    }

    pub(super) fn primary_fb_valid(&self) -> bool {
        self.core.primary_fb_valid()
    }

    pub(super) fn invalidate_swapchain_buffers(&mut self) {
        self.core.invalidate_swapchain_buffers();
    }

    pub(super) fn begin_scene_plan(&mut self, scene_gen: u64) {
        self.core.begin_scene_plan(scene_gen);
    }

    pub(super) fn set_planned_software_cursor(&mut self, has_software_cursor: bool) {
        self.core.set_planned_software_cursor(has_software_cursor);
    }

    pub(super) fn commit_noop_scene_gen(&mut self, scene_gen: u64) {
        self.core.commit_noop_scene_gen(scene_gen);
    }

    pub(super) fn presented_scene_gen(&self) -> Option<u64> {
        self.core.presented_scene_gen()
    }

    pub(super) fn last_presented_has_software_cursor(&self) -> bool {
        self.core.last_presented_has_software_cursor()
    }

    pub(super) fn has_pending_damage(&self) -> bool {
        self.core.has_pending_damage()
    }

    pub(super) fn displayed_buffer_index(&self) -> usize {
        self.core.displayed_buffer_index
    }

    pub(super) fn render_buffer_index(&self) -> usize {
        self.core.render_buffer_index
    }

    pub(super) fn buffer_age(&self) -> Option<usize> {
        self.core.buffer_age()
    }

    pub(super) fn last_scene(&self) -> &[SceneItemState] {
        self.core.last_scene()
    }

    pub(super) fn last_surface_revision(&self, surface: SurfaceKey) -> Option<u64> {
        self.core.last_surface_revision(surface)
    }

    pub(super) fn core_mut(&mut self) -> &mut OutputPipelineCore {
        &mut self.core
    }

    pub(super) fn force_full_redraw(&self) -> bool {
        self.core.force_full_redraw()
    }

    pub(super) fn set_force_full_redraw(&mut self, force: bool) {
        self.core.set_force_full_redraw(force);
    }

    pub(super) fn accumulate_damage_from_age(
        &self,
        damage: DamageRegion,
        output_bounds: RectI,
    ) -> DamageRegion {
        self.core.accumulate_damage_from_age(damage, output_bounds)
    }

    pub(super) fn queue_pending_damage(&mut self, rect: RectI) {
        self.core.queue_pending_damage(rect);
    }

    pub(super) fn snapshot_pending_damage(&mut self) -> DamageRegion {
        self.core.snapshot_pending_damage()
    }

    pub(super) fn preserve_render_buffer_contents(&self) -> bool {
        self.core.preserve_render_buffer_contents()
    }

    pub(super) fn displayed_cursor_slot(&self) -> Option<usize> {
        self.core.displayed_cursor_slot
    }

    pub(super) fn has_displayed_cursor_slot(&self) -> bool {
        self.core.has_displayed_cursor_slot()
    }

    pub(super) fn has_displayed_overlay_fbs(&self) -> bool {
        self.core.has_displayed_overlay_fbs()
    }

    pub(super) fn is_waiting_for_flip(&self) -> bool {
        self.core.is_waiting_for_flip()
    }

    pub(super) fn waiting_for_flip_since(&self) -> Option<Instant> {
        self.core.waiting_for_flip_since
    }

    pub(super) fn clear_external_scanout_fbs(&mut self) {
        self.core.clear_external_scanout_fbs();
    }

    pub(super) fn allocate_submission_id(&mut self) -> u64 {
        self.core.allocate_submission_id()
    }

    pub(super) fn in_flight_submission_id(&self) -> Option<u64> {
        self.core.in_flight_submission_id()
    }

    pub(super) fn build_submission(
        &self,
        id: u64,
        output_id: Option<super::OutputId>,
        scene: Vec<SceneItemState>,
        in_frame_surfaces: Vec<SurfaceKey>,
        surface_revisions: Vec<(SurfaceKey, u64)>,
        presentation_feedbacks: Vec<SubmissionPresentationFeedback>,
        zero_copy: bool,
        effects: Vec<RecordedEffectState>,
        scene_build_duration: std::time::Duration,
        render_submit_duration: std::time::Duration,
        commit_duration: std::time::Duration,
        submitted_at: Instant,
        protected: bool,
        async_flip: bool,
    ) -> OutputSubmission {
        OutputSubmission {
            id,
            output_id,
            scene,
            in_frame_surfaces,
            surface_revisions,
            presentation_feedbacks,
            zero_copy,
            effects,
            scene_build_duration,
            render_submit_duration,
            commit_duration,
            submitted_at,
            protected,
            async_flip,
        }
    }

    pub(super) fn mark_frame_submitted(&mut self, frame: SubmittedFrame) {
        self.core.mark_frame_submitted(frame);
    }

    pub(super) fn finish_page_flip(
        &mut self,
        submission_token: u64,
    ) -> Option<CompletedSubmission> {
        self.core.finish_page_flip(submission_token)
    }

    pub(super) fn take_in_flight_presentation_feedbacks_for_discard(
        &mut self,
    ) -> (Vec<SubmissionPresentationFeedback>, Vec<u64>) {
        self.core
            .take_in_flight_presentation_feedbacks_for_discard()
    }

    pub(super) fn reset_after_session_resume(
        &mut self,
    ) -> (Vec<SubmissionPresentationFeedback>, Vec<u64>) {
        let (feedbacks, damage_blobs) = self.take_in_flight_presentation_feedbacks_for_discard();
        self.mark_render_failed();
        (feedbacks, damage_blobs)
    }

    /// Stop new commits, drop in-flight bookkeeping, and keep the next frame full.
    pub(super) fn quiesce(&mut self) -> (Vec<SubmissionPresentationFeedback>, Vec<u64>) {
        self.core.quiesce()
    }

    pub(super) fn resume_commits(&mut self) {
        self.core.commits_stopped = false;
    }

    pub(super) fn trim_render_targets(&mut self) {
        for buf in &mut self.buffers {
            buf.target_mut().trim_caches();
        }
        if let Some(swapchain) = self.underlay_overlay.as_mut() {
            for buf in &mut swapchain.buffers {
                buf.target_mut().trim_caches();
            }
        }
    }

    pub(super) fn is_underlay_active(&self) -> bool {
        self.core.is_underlay_active()
    }

    pub(super) fn is_underlay_active_or_in_flight(&self) -> bool {
        self.core.is_underlay_active_or_in_flight()
    }

    pub(super) fn overlay_displayed_buffer_index(&self) -> usize {
        self.core.overlay_displayed_buffer_index()
    }

    pub(super) fn overlay_render_buffer_index(&self) -> usize {
        self.core.overlay_render_buffer_index()
    }

    pub(super) fn overlay_buffer_age(&self) -> Option<usize> {
        self.core.overlay_buffer_age()
    }

    pub(super) fn overlay_damage_history(&self) -> &VecDeque<DamageRegion> {
        self.core.overlay_damage_history()
    }

    pub(super) fn overlay_force_full_redraw(&self) -> bool {
        self.core.overlay_force_full_redraw()
    }

    pub(super) fn reset_underlay_overlay_state(&mut self) {
        self.core.reset_underlay_overlay_state();
    }

    pub(super) fn underlay_overlay_plane_id(&self) -> Option<PlaneId> {
        self.underlay_overlay
            .as_ref()
            .map(|swapchain| swapchain.plane_id)
    }

    pub(super) fn underlay_overlay_size(&self) -> Option<(u32, u32)> {
        self.underlay_overlay.as_ref().map(|swapchain| {
            let buf = &swapchain.buffers[0];
            (buf.width.max(0) as u32, buf.height.max(0) as u32)
        })
    }

    pub(super) fn underlay_overlay_render_buffer(&self) -> Option<&RenderBuffer> {
        self.underlay_overlay
            .as_ref()
            .map(|swapchain| &swapchain.buffers[self.core.overlay_render_buffer_index()])
    }

    pub(super) fn underlay_overlay_render_buffer_mut(&mut self) -> Option<&mut RenderBuffer> {
        let idx = self.core.overlay_render_buffer_index();
        self.underlay_overlay
            .as_mut()
            .map(|swapchain| &mut swapchain.buffers[idx])
    }

    pub(super) fn underlay_overlay_displayed_buffer(&self) -> Option<&RenderBuffer> {
        self.underlay_overlay
            .as_ref()
            .map(|swapchain| &swapchain.buffers[self.core.overlay_displayed_buffer_index()])
    }

    pub(super) fn install_underlay_overlay_swapchain(
        &mut self,
        swapchain: UnderlayOverlaySwapchain,
    ) -> Option<UnderlayOverlaySwapchain> {
        self.core.reset_underlay_overlay_state();
        self.underlay_overlay.replace(swapchain)
    }

    pub(super) fn take_underlay_overlay_swapchain(&mut self) -> Option<UnderlayOverlaySwapchain> {
        self.core.reset_underlay_overlay_state();
        self.underlay_overlay.take()
    }

    pub(super) fn underlay_preempt_surface(&self) -> Option<SurfaceKey> {
        self.core.underlay_preempt_surface()
    }

    pub(super) fn set_underlay_preempt_surface(&mut self, surface: Option<SurfaceKey>) {
        self.core.set_underlay_preempt_surface(surface);
    }

    pub(super) fn displayed_external_fb_id(&self) -> Option<FbId> {
        self.core.displayed_external_fb_id()
    }
}

impl OutputPipelineCore {
    pub(super) fn new() -> Self {
        Self {
            phase: PipelinePhase::Idle,
            displayed_buffer_index: 0,
            render_buffer_index: 1,
            present_count: 0,
            damage_history: VecDeque::new(),
            last_scene: Vec::new(),
            last_surface_revisions: BTreeMap::new(),
            last_effects: Vec::new(),
            force_full_redraw_generation: 1,
            completed_full_redraw_generation: 0,
            planned_full_redraw_generation: None,
            submitted_full_redraw_generation: None,
            commits_stopped: false,
            rendered_buffer_present_id: [None, None],
            in_flight_frame: None,
            displayed_external_fb: None,
            retiring_external_fbs: Vec::new(),
            displayed_overlay_fbs: Vec::new(),
            retiring_overlay_fbs: Vec::new(),
            displayed_cursor_slot: None,
            retiring_cursor_slot: None,
            next_submission_id: 1,
            waiting_for_flip_since: None,
            pending_damage: Vec::new(),
            open_damage_generation: 0,
            planned_damage_through: None,
            submitted_damage_through: None,
            last_presented_protected: None,
            primary_invalidation_generation: 1,
            completed_primary_generation: 0,
            planned_primary_generation: None,
            submitted_primary_generation: None,
            last_scanned_out_protected: None,
            planned_scene_gen: None,
            submitted_scene_gen: None,
            presented_scene_gen: None,
            planned_has_software_cursor: false,
            submitted_has_software_cursor: false,
            last_presented_has_software_cursor: false,
            underlay_active: false,
            displayed_overlay_index: 0,
            render_overlay_index: 1,
            overlay_present_count: 0,
            rendered_overlay_present_id: [None, None],
            overlay_damage_history: VecDeque::new(),
            overlay_full_redraw_generation: 1,
            planned_overlay_full_redraw_generation: None,
            submitted_overlay_full_redraw_generation: None,
            completed_overlay_full_redraw_generation: 0,
            overlay_last_scene: Vec::new(),
            overlay_last_effects: Vec::new(),
            overlay_last_underlay: None,
            underlay_preempt_surface: None,
        }
    }

    pub(super) fn is_underlay_active(&self) -> bool {
        self.underlay_active
    }

    pub(super) fn is_underlay_active_or_in_flight(&self) -> bool {
        self.underlay_active
            || matches!(self.in_flight_frame, Some(SubmittedFrame::Underlay { .. }))
    }

    pub(super) fn overlay_displayed_buffer_index(&self) -> usize {
        self.displayed_overlay_index
    }

    pub(super) fn overlay_render_buffer_index(&self) -> usize {
        self.render_overlay_index
    }

    pub(super) fn overlay_buffer_age(&self) -> Option<usize> {
        if self.overlay_force_full_redraw() {
            return None;
        }
        let last_presented = self.rendered_overlay_present_id[self.render_overlay_index]?;
        let age = self
            .overlay_present_count
            .checked_sub(last_presented)?
            .saturating_add(1);
        usize::try_from(age).ok()
    }

    pub(super) fn overlay_damage_history(&self) -> &VecDeque<DamageRegion> {
        &self.overlay_damage_history
    }

    pub(super) fn overlay_force_full_redraw(&self) -> bool {
        self.overlay_full_redraw_generation > self.completed_overlay_full_redraw_generation
    }

    pub(super) fn overlay_last_scene(&self) -> &[SceneItemState] {
        &self.overlay_last_scene
    }

    pub(super) fn overlay_last_effects(&self) -> &[RecordedEffectState] {
        &self.overlay_last_effects
    }

    pub(super) fn overlay_last_underlay(&self) -> Option<(SurfaceKey, RectI)> {
        self.overlay_last_underlay
    }

    pub(super) fn underlay_preempt_surface(&self) -> Option<SurfaceKey> {
        self.underlay_preempt_surface
    }

    pub(super) fn set_underlay_preempt_surface(&mut self, surface: Option<SurfaceKey>) {
        self.underlay_preempt_surface = surface;
    }

    pub(super) fn overlay_accumulate_damage_from_age(
        &self,
        current_damage: &DamageRegion,
        output_bounds: RectI,
    ) -> DamageRegion {
        if !super::ENABLE_DAMAGE || self.overlay_force_full_redraw() {
            return DamageRegion::from_rect(output_bounds);
        }
        let Some(age) = self.overlay_buffer_age() else {
            return DamageRegion::from_rect(output_bounds);
        };
        if age == 0 || age.saturating_sub(1) > self.overlay_damage_history.len() {
            return DamageRegion::from_rect(output_bounds);
        }
        let mut damage = current_damage.clone();
        for previous in self
            .overlay_damage_history
            .iter()
            .take(age.saturating_sub(1))
        {
            damage.add_region_capped(previous, crate::region::MAX_DAMAGE_RECTS);
        }
        damage.intersect_rect(output_bounds);
        damage.coalesce_extents(crate::region::MAX_DAMAGE_RECTS);
        damage
    }

    pub(super) fn reset_underlay_overlay_state(&mut self) {
        self.underlay_active = false;
        self.displayed_overlay_index = 0;
        self.render_overlay_index = 1;
        self.overlay_present_count = 0;
        self.rendered_overlay_present_id = [None, None];
        self.overlay_damage_history.clear();
        self.overlay_full_redraw_generation = self
            .overlay_full_redraw_generation
            .max(self.completed_overlay_full_redraw_generation)
            .saturating_add(1);
        self.planned_overlay_full_redraw_generation = None;
        self.submitted_overlay_full_redraw_generation = None;
        self.overlay_last_scene.clear();
        self.overlay_last_effects.clear();
        self.overlay_last_underlay = None;
        self.underlay_preempt_surface = None;
    }

    pub(super) fn displayed_external_fb_id(&self) -> Option<FbId> {
        self.displayed_external_fb
            .as_ref()
            .map(|fb| fb.framebuffer.id())
    }

    pub(super) fn render_buffer_index(&self) -> usize {
        self.render_buffer_index
    }

    pub(super) fn preserve_render_buffer_contents(&self) -> bool {
        super::ENABLE_DAMAGE && self.buffer_age().is_some() && !self.force_full_redraw()
    }

    pub(super) fn has_displayed_cursor_slot(&self) -> bool {
        self.displayed_cursor_slot.is_some()
    }

    pub(super) fn has_displayed_overlay_fbs(&self) -> bool {
        !self.displayed_overlay_fbs.is_empty()
    }

    pub(super) fn last_surface_revision(&self, surface: SurfaceKey) -> Option<u64> {
        self.last_surface_revisions.get(&surface).copied()
    }

    pub(super) fn restore_buffers_state(&mut self, displayed_buffer_index: usize) {
        let displayed = displayed_buffer_index % 2;
        self.displayed_buffer_index = displayed;
        self.render_buffer_index = 1 - displayed;
        self.rendered_buffer_present_id = [None, None];
        self.damage_history.clear();
        self.last_surface_revisions.clear();
        self.last_effects.clear();
        self.set_force_full_redraw(true);
        self.planned_full_redraw_generation = None;
        self.submitted_full_redraw_generation = None;
        self.last_presented_protected = None;
        self.clear_primary_fb_tracking();
        self.reset_underlay_overlay_state();
    }

    pub(super) fn last_effects(&self) -> &[RecordedEffectState] {
        &self.last_effects
    }

    fn phase(&self) -> PipelinePhase {
        self.phase
    }

    fn begin_render(&mut self) -> bool {
        if self.commits_stopped || !matches!(self.phase, PipelinePhase::Idle) {
            return false;
        }
        self.phase = PipelinePhase::Rendering;
        true
    }

    fn mark_render_failed(&mut self) {
        match self.in_flight_frame.take() {
            Some(SubmittedFrame::Composited { cursor_slot, overlay_fbs, .. }) => {
                if self.displayed_external_fb.is_none() {
                    self.displayed_external_fb = self.retiring_external_fbs.pop();
                }
                if !overlay_fbs.is_empty() {
                    self.displayed_overlay_fbs = overlay_fbs;
                } else if self.displayed_overlay_fbs.is_empty() {
                    self.displayed_overlay_fbs = std::mem::take(&mut self.retiring_overlay_fbs);
                }
                if self.displayed_cursor_slot.is_none() {
                    self.displayed_cursor_slot =
                        cursor_slot.or_else(|| self.retiring_cursor_slot.take());
                }
            }
            Some(SubmittedFrame::DirectScanout { scanout, cursor_slot, .. }) => {
                self.displayed_external_fb = Some(scanout);
                if self.displayed_overlay_fbs.is_empty() {
                    self.displayed_overlay_fbs = std::mem::take(&mut self.retiring_overlay_fbs);
                }
                if self.displayed_cursor_slot.is_none() {
                    self.displayed_cursor_slot =
                        cursor_slot.or_else(|| self.retiring_cursor_slot.take());
                }
            }
            Some(SubmittedFrame::Underlay { underlay_scanout, cursor_slot, .. }) => {
                if let Some(scanout) = underlay_scanout {
                    self.displayed_external_fb = Some(scanout);
                }
                if self.displayed_overlay_fbs.is_empty() {
                    self.displayed_overlay_fbs = std::mem::take(&mut self.retiring_overlay_fbs);
                }
                if self.displayed_cursor_slot.is_none() {
                    self.displayed_cursor_slot =
                        cursor_slot.or_else(|| self.retiring_cursor_slot.take());
                }
            }
            Some(SubmittedFrame::CursorOnly { cursor_slot, .. }) => {
                if self.displayed_cursor_slot.is_none() {
                    self.displayed_cursor_slot =
                        cursor_slot.or_else(|| self.retiring_cursor_slot.take());
                }
            }
            Some(SubmittedFrame::ModeFastset { .. }) => {}
            None => {
                if self.displayed_external_fb.is_none() {
                    self.displayed_external_fb = self.retiring_external_fbs.pop();
                }
                if self.displayed_overlay_fbs.is_empty() {
                    self.displayed_overlay_fbs = std::mem::take(&mut self.retiring_overlay_fbs);
                }
                if self.displayed_cursor_slot.is_none() {
                    self.displayed_cursor_slot = self.retiring_cursor_slot.take();
                }
            }
        }
        self.phase = PipelinePhase::Idle;
        self.set_force_full_redraw(true);
        self.planned_full_redraw_generation = None;
        self.submitted_full_redraw_generation = None;
        self.planned_overlay_full_redraw_generation = None;
        self.submitted_overlay_full_redraw_generation = None;
        self.waiting_for_flip_since = None;
        self.submitted_damage_through = None;
        self.clear_primary_fb_tracking();
        self.reset_underlay_overlay_state();
    }

    fn queue_pending_damage(&mut self, rect: RectI) {
        if rect.is_empty() {
            return;
        }
        if let Some(open) = self.pending_damage.last_mut() {
            if open.generation == self.open_damage_generation {
                open.region
                    .add_rect_capped(rect, crate::region::MAX_DAMAGE_RECTS);
                return;
            }
        }
        self.pending_damage.push(PendingDamage {
            generation: self.open_damage_generation,
            region: DamageRegion::from_rect(rect),
        });
    }

    pub(super) fn snapshot_pending_damage(&mut self) -> DamageRegion {
        let through = self.open_damage_generation;
        let mut region = DamageRegion::new();
        for entry in &self.pending_damage {
            if entry.generation <= through {
                region.add_region_capped(&entry.region, crate::region::MAX_DAMAGE_RECTS);
            }
        }
        self.open_damage_generation = self.open_damage_generation.saturating_add(1);
        self.planned_damage_through = Some(through);
        self.planned_full_redraw_generation = Some(self.force_full_redraw_generation);
        self.planned_overlay_full_redraw_generation = Some(self.overlay_full_redraw_generation);
        self.planned_primary_generation = Some(self.primary_invalidation_generation);
        region
    }

    fn retire_submitted_pending_damage(&mut self) {
        let Some(through) = self.submitted_damage_through.take() else {
            return;
        };
        self.pending_damage
            .retain(|entry| entry.generation > through);
        if self
            .planned_damage_through
            .is_some_and(|planned| planned <= through)
        {
            self.planned_damage_through = None;
        }
    }

    pub(super) fn accumulate_damage_from_age(
        &self,
        mut damage: DamageRegion,
        output_bounds: RectI,
    ) -> DamageRegion {
        if !super::ENABLE_DAMAGE {
            damage.add_rect_capped(output_bounds, crate::region::MAX_DAMAGE_RECTS);
            return damage;
        }
        let Some(age) = self.buffer_age() else {
            damage.add_rect_capped(output_bounds, crate::region::MAX_DAMAGE_RECTS);
            return damage;
        };
        if age == 0 || self.force_full_redraw() {
            damage.add_rect_capped(output_bounds, crate::region::MAX_DAMAGE_RECTS);
            return damage;
        }
        if age.saturating_sub(1) > self.damage_history.len() {
            damage.add_rect_capped(output_bounds, crate::region::MAX_DAMAGE_RECTS);
            return damage;
        }
        for previous in self.damage_history.iter().take(age.saturating_sub(1)) {
            damage.add_region_capped(previous, crate::region::MAX_DAMAGE_RECTS);
        }
        damage.coalesce_extents(crate::region::MAX_DAMAGE_RECTS);
        damage
    }

    fn mark_frame_idle(&mut self) {
        self.phase = PipelinePhase::Idle;
        self.planned_full_redraw_generation = None;
        self.planned_overlay_full_redraw_generation = None;
        self.planned_primary_generation = None;
        self.planned_scene_gen = None;
        self.planned_has_software_cursor = false;
    }

    pub(super) fn force_full_redraw(&self) -> bool {
        self.force_full_redraw_generation > self.completed_full_redraw_generation
    }

    pub(super) fn primary_fb_valid(&self) -> bool {
        self.primary_invalidation_generation <= self.completed_primary_generation
    }

    pub(super) fn invalidate_swapchain_buffers(&mut self) {
        self.force_full_redraw_generation = self
            .force_full_redraw_generation
            .saturating_add(1)
            .max(self.completed_full_redraw_generation.saturating_add(1));
    }

    fn set_force_full_redraw(&mut self, force: bool) {
        if force {
            self.invalidate_swapchain_buffers();
            self.primary_invalidation_generation = self
                .primary_invalidation_generation
                .saturating_add(1)
                .max(self.completed_primary_generation.saturating_add(1));
            self.overlay_full_redraw_generation =
                self.overlay_full_redraw_generation.saturating_add(1).max(
                    self.completed_overlay_full_redraw_generation
                        .saturating_add(1),
                );
        } else {
            self.completed_full_redraw_generation = self.force_full_redraw_generation;
            self.completed_primary_generation = self.primary_invalidation_generation;
        }
    }

    pub(super) fn begin_scene_plan(&mut self, scene_gen: u64) {
        self.planned_scene_gen = Some(scene_gen);
        self.planned_has_software_cursor = false;
    }

    pub(super) fn set_planned_software_cursor(&mut self, has_software_cursor: bool) {
        self.planned_has_software_cursor = has_software_cursor;
    }

    pub(super) fn commit_noop_scene_gen(&mut self, scene_gen: u64) {
        if self.primary_fb_valid() {
            self.presented_scene_gen = Some(scene_gen);
        }
    }

    pub(super) fn presented_scene_gen(&self) -> Option<u64> {
        self.presented_scene_gen
    }

    pub(super) fn last_scanned_out_protected(&self) -> Option<bool> {
        self.last_scanned_out_protected
    }

    pub(super) fn last_presented_has_software_cursor(&self) -> bool {
        self.last_presented_has_software_cursor
    }

    pub(super) fn has_pending_damage(&self) -> bool {
        !self.pending_damage.is_empty()
    }

    fn clear_primary_fb_tracking(&mut self) {
        self.planned_primary_generation = None;
        self.submitted_primary_generation = None;
        self.planned_scene_gen = None;
        self.submitted_scene_gen = None;
        self.planned_has_software_cursor = false;
        self.submitted_has_software_cursor = false;
        self.last_scanned_out_protected = None;
        self.presented_scene_gen = None;
        self.last_presented_has_software_cursor = false;
    }

    pub(super) fn buffer_age(&self) -> Option<usize> {
        let last_presented = self.rendered_buffer_present_id[self.render_buffer_index]?;
        let age = self
            .present_count
            .checked_sub(last_presented)?
            .saturating_add(1);
        usize::try_from(age).ok()
    }

    pub(super) fn last_scene(&self) -> &[SceneItemState] {
        &self.last_scene
    }

    fn clear_external_scanout_fbs(&mut self) {
        self.displayed_external_fb = None;
        self.retiring_external_fbs.clear();
        self.displayed_overlay_fbs.clear();
        self.retiring_overlay_fbs.clear();
        self.last_presented_protected = None;
        self.primary_invalidation_generation = self
            .primary_invalidation_generation
            .saturating_add(1)
            .max(self.completed_primary_generation.saturating_add(1));
        self.clear_primary_fb_tracking();
        self.reset_underlay_overlay_state();
    }

    fn quiesce(&mut self) -> (Vec<SubmissionPresentationFeedback>, Vec<u64>) {
        self.commits_stopped = true;
        self.last_presented_protected = None;
        let (feedbacks, damage_blobs) = self.take_in_flight_presentation_feedbacks_for_discard();
        self.mark_render_failed();
        (feedbacks, damage_blobs)
    }

    pub(super) fn is_waiting_for_flip(&self) -> bool {
        matches!(self.phase, PipelinePhase::WaitingForFlip)
    }

    pub(super) fn allocate_submission_id(&mut self) -> u64 {
        let id = if self.next_submission_id == 0 { 1 } else { self.next_submission_id };
        self.next_submission_id = id.wrapping_add(1);
        if self.next_submission_id == 0 {
            self.next_submission_id = 1;
        }
        id
    }

    fn in_flight_submission_id(&self) -> Option<u64> {
        if !matches!(self.phase, PipelinePhase::WaitingForFlip) {
            return None;
        }
        self.in_flight_frame.as_ref().map(|frame| match frame {
            SubmittedFrame::Composited { submission, .. }
            | SubmittedFrame::DirectScanout { submission, .. }
            | SubmittedFrame::Underlay { submission, .. }
            | SubmittedFrame::CursorOnly { submission, .. }
            | SubmittedFrame::ModeFastset { submission } => submission.id,
        })
    }

    pub(super) fn mark_frame_submitted(&mut self, frame: SubmittedFrame) {
        self.phase = PipelinePhase::WaitingForFlip;
        self.waiting_for_flip_since = Some(Instant::now());
        if matches!(frame, SubmittedFrame::ModeFastset { .. }) {
            self.in_flight_frame = Some(frame);
            return;
        }
        if matches!(frame, SubmittedFrame::CursorOnly { .. }) {
            self.retiring_cursor_slot = self.displayed_cursor_slot.take();
            self.in_flight_frame = Some(frame);
            return;
        }
        self.submitted_has_software_cursor =
            matches!(frame, SubmittedFrame::Composited { .. } | SubmittedFrame::Underlay { .. })
                && self.planned_has_software_cursor;
        let retire_external_fb =
            !matches!(&frame, SubmittedFrame::Underlay { underlay_scanout: None, .. });
        let has_overlay_redraw =
            matches!(&frame, SubmittedFrame::Underlay { overlay_redraw: Some(_), .. });
        self.in_flight_frame = Some(frame);
        self.submitted_damage_through = self.planned_damage_through;
        self.submitted_full_redraw_generation = Some(
            self.planned_full_redraw_generation
                .unwrap_or(self.force_full_redraw_generation),
        );
        self.submitted_overlay_full_redraw_generation = has_overlay_redraw.then(|| {
            self.planned_overlay_full_redraw_generation
                .unwrap_or(self.overlay_full_redraw_generation)
        });
        self.submitted_primary_generation = Some(
            self.planned_primary_generation
                .unwrap_or(self.primary_invalidation_generation),
        );
        self.submitted_scene_gen = self.planned_scene_gen;
        if retire_external_fb {
            if let Some(fb) = self.displayed_external_fb.take() {
                self.retiring_external_fbs.push(fb);
            }
        }
        self.retiring_overlay_fbs = std::mem::take(&mut self.displayed_overlay_fbs);
        self.retiring_cursor_slot = self.displayed_cursor_slot.take();
    }

    pub(super) fn finish_page_flip(
        &mut self,
        submission_token: u64,
    ) -> Option<CompletedSubmission> {
        if self.in_flight_submission_id() != Some(submission_token) {
            return None;
        }

        self.phase = PipelinePhase::Idle;
        self.waiting_for_flip_since = None;
        let completed_submission = match self.in_flight_frame.take() {
            Some(SubmittedFrame::Composited {
                buffer_index,
                damage,
                submission,
                damage_blobs,
                cursor_slot,
                release_tokens: _,
                overlay_fbs,
            }) => {
                self.present_count = self.present_count.saturating_add(1);
                self.displayed_buffer_index = buffer_index;
                self.render_buffer_index = if buffer_index == 0 { 1 } else { 0 };
                self.rendered_buffer_present_id[buffer_index] = Some(self.present_count);
                let mode = if !overlay_fbs.is_empty() {
                    tema_ipc::PresentationMode::Overlay
                } else {
                    tema_ipc::PresentationMode::Composited
                };
                let damage_pixels = damage_region_pixels(&damage);
                self.damage_history.push_front(damage);
                while self.damage_history.len() > 4 {
                    self.damage_history.pop_back();
                }
                self.last_scene = submission.scene.clone();
                self.last_surface_revisions =
                    submission.surface_revisions.iter().copied().collect();
                self.last_effects = submission.effects.clone();
                self.displayed_external_fb = None;
                self.displayed_overlay_fbs = overlay_fbs;
                self.displayed_cursor_slot = cursor_slot;
                let submitted_gen = self.submitted_full_redraw_generation.take();
                if let Some(generation) = submitted_gen {
                    self.completed_full_redraw_generation =
                        self.completed_full_redraw_generation.max(generation);
                    if self
                        .planned_full_redraw_generation
                        .is_some_and(|planned| planned <= generation)
                    {
                        self.planned_full_redraw_generation = None;
                    }
                }
                if let Some(generation) = self.submitted_primary_generation.take() {
                    self.completed_primary_generation =
                        self.completed_primary_generation.max(generation);
                    if self
                        .planned_primary_generation
                        .is_some_and(|planned| planned <= generation)
                    {
                        self.planned_primary_generation = None;
                    }
                }
                self.retire_submitted_pending_damage();
                self.last_presented_protected = Some(submission.protected);
                self.last_scanned_out_protected = Some(submission.protected);
                self.presented_scene_gen = self.submitted_scene_gen.take();
                self.last_presented_has_software_cursor = self.submitted_has_software_cursor;
                self.submitted_has_software_cursor = false;
                self.reset_underlay_overlay_state();
                Some(CompletedSubmission {
                    submission,
                    damage_blobs,
                    mode_fastset: false,
                    mode,
                    underlay_flip: None,
                    damage_pixels,
                })
            }
            Some(SubmittedFrame::DirectScanout {
                submission,
                scanout,
                damage_blobs,
                cursor_slot,
                cursor_release_tokens: _,
            }) => {
                self.present_count = self.present_count.saturating_add(1);
                self.submitted_full_redraw_generation = None;
                self.planned_full_redraw_generation = None;
                self.invalidate_swapchain_buffers();
                if let Some(generation) = self.submitted_primary_generation.take() {
                    self.completed_primary_generation =
                        self.completed_primary_generation.max(generation);
                    if self
                        .planned_primary_generation
                        .is_some_and(|planned| planned <= generation)
                    {
                        self.planned_primary_generation = None;
                    }
                }
                self.retire_submitted_pending_damage();
                self.last_presented_protected = None;
                self.last_scanned_out_protected = Some(submission.protected);
                self.presented_scene_gen = self.submitted_scene_gen.take();
                self.last_presented_has_software_cursor = false;
                self.submitted_has_software_cursor = false;
                self.last_scene = submission.scene.clone();
                self.last_surface_revisions =
                    submission.surface_revisions.iter().copied().collect();
                self.last_effects.clear();
                self.displayed_external_fb = Some(scanout);
                self.displayed_overlay_fbs.clear();
                self.displayed_cursor_slot = cursor_slot;
                self.rendered_buffer_present_id = [None, None];
                self.damage_history.clear();
                self.reset_underlay_overlay_state();
                Some(CompletedSubmission {
                    submission,
                    damage_blobs,
                    mode_fastset: false,
                    mode: tema_ipc::PresentationMode::Direct,
                    underlay_flip: None,
                    damage_pixels: 0,
                })
            }
            Some(SubmittedFrame::Underlay {
                submission,
                underlay_identity,
                underlay_scanout,
                overlay_redraw,
                damage_blobs,
                cursor_slot,
                release_tokens: _,
            }) => {
                self.present_count = self.present_count.saturating_add(1);
                self.submitted_full_redraw_generation = None;
                self.planned_full_redraw_generation = None;
                self.invalidate_swapchain_buffers();
                if let Some(generation) = self.submitted_primary_generation.take() {
                    self.completed_primary_generation =
                        self.completed_primary_generation.max(generation);
                    if self
                        .planned_primary_generation
                        .is_some_and(|planned| planned <= generation)
                    {
                        self.planned_primary_generation = None;
                    }
                }
                self.retire_submitted_pending_damage();
                self.last_presented_protected = None;
                self.last_scanned_out_protected = Some(submission.protected);
                self.presented_scene_gen = self.submitted_scene_gen.take();
                self.last_presented_has_software_cursor = self.submitted_has_software_cursor;
                self.submitted_has_software_cursor = false;
                self.last_scene = submission.scene.clone();
                self.last_surface_revisions =
                    submission.surface_revisions.iter().copied().collect();
                self.last_effects = submission.effects.clone();
                let underlay_flip = match (underlay_scanout.is_some(), overlay_redraw.is_some()) {
                    (true, false) => Some(tema_ipc::UnderlayFlipKind::UnderlayOnly),
                    (false, true) => Some(tema_ipc::UnderlayFlipKind::OverlayOnly),
                    (true, true) => Some(tema_ipc::UnderlayFlipKind::Combined),
                    (false, false) => None,
                };
                let damage_pixels = overlay_redraw
                    .as_ref()
                    .map_or(0, |r| damage_region_pixels(&r.damage));
                if let Some(scanout) = underlay_scanout {
                    self.displayed_external_fb = Some(scanout);
                }
                self.displayed_overlay_fbs.clear();
                self.displayed_cursor_slot = cursor_slot;
                self.rendered_buffer_present_id = [None, None];
                self.damage_history.clear();
                self.underlay_active = true;
                self.overlay_last_underlay = Some(underlay_identity);
                if let Some(UnderlayOverlayRedraw { buffer_index, damage, scene, effects }) =
                    overlay_redraw
                {
                    self.overlay_present_count = self.overlay_present_count.saturating_add(1);
                    self.displayed_overlay_index = buffer_index;
                    self.render_overlay_index = 1 - buffer_index;
                    self.rendered_overlay_present_id[buffer_index] =
                        Some(self.overlay_present_count);
                    self.overlay_damage_history.push_front(damage);
                    while self.overlay_damage_history.len() > 4 {
                        self.overlay_damage_history.pop_back();
                    }
                    self.overlay_last_scene = scene;
                    self.overlay_last_effects = effects;
                    if let Some(generation) = self.submitted_overlay_full_redraw_generation.take() {
                        self.completed_overlay_full_redraw_generation = self
                            .completed_overlay_full_redraw_generation
                            .max(generation);
                        if self
                            .planned_overlay_full_redraw_generation
                            .is_some_and(|planned| planned <= generation)
                        {
                            self.planned_overlay_full_redraw_generation = None;
                        }
                    }
                }
                Some(CompletedSubmission {
                    submission,
                    damage_blobs,
                    mode_fastset: false,
                    mode: tema_ipc::PresentationMode::Underlay,
                    underlay_flip,
                    damage_pixels,
                })
            }
            Some(SubmittedFrame::CursorOnly {
                submission,
                cursor_slot,
                cursor_release_tokens: _,
            }) => {
                self.displayed_cursor_slot = cursor_slot;
                self.retiring_cursor_slot = None;
                return Some(CompletedSubmission {
                    submission,
                    damage_blobs: Vec::new(),
                    mode_fastset: false,
                    mode: tema_ipc::PresentationMode::CursorOnly,
                    underlay_flip: None,
                    damage_pixels: 0,
                });
            }
            Some(SubmittedFrame::ModeFastset { submission }) => {
                return Some(CompletedSubmission {
                    submission,
                    damage_blobs: Vec::new(),
                    mode_fastset: true,
                    mode: tema_ipc::PresentationMode::Idle,
                    underlay_flip: None,
                    damage_pixels: 0,
                });
            }
            None => None,
        };
        self.retiring_external_fbs.clear();
        self.retiring_overlay_fbs.clear();
        self.retiring_cursor_slot = None;
        completed_submission
    }

    fn take_in_flight_presentation_feedbacks_for_discard(
        &mut self,
    ) -> (Vec<SubmissionPresentationFeedback>, Vec<u64>) {
        self.phase = PipelinePhase::Idle;
        self.waiting_for_flip_since = None;
        self.submitted_full_redraw_generation = None;
        self.planned_overlay_full_redraw_generation = None;
        self.submitted_overlay_full_redraw_generation = None;
        self.submitted_primary_generation = None;
        self.submitted_scene_gen = None;
        self.submitted_has_software_cursor = false;
        let Some(in_flight) = self.in_flight_frame.take() else {
            if self.displayed_external_fb.is_none() {
                self.displayed_external_fb = self.retiring_external_fbs.pop();
            }
            if self.displayed_overlay_fbs.is_empty() {
                self.displayed_overlay_fbs = std::mem::take(&mut self.retiring_overlay_fbs);
            }
            if self.displayed_cursor_slot.is_none() {
                self.displayed_cursor_slot = self.retiring_cursor_slot.take();
            }
            return (Vec::new(), Vec::new());
        };
        match in_flight {
            SubmittedFrame::Composited {
                submission,
                damage_blobs,
                cursor_slot,
                overlay_fbs,
                ..
            } => {
                if self.displayed_external_fb.is_none() {
                    self.displayed_external_fb = self.retiring_external_fbs.pop();
                }
                if !overlay_fbs.is_empty() {
                    self.displayed_overlay_fbs = overlay_fbs;
                } else if self.displayed_overlay_fbs.is_empty() {
                    self.displayed_overlay_fbs = std::mem::take(&mut self.retiring_overlay_fbs);
                }
                if self.displayed_cursor_slot.is_none() {
                    self.displayed_cursor_slot =
                        cursor_slot.or_else(|| self.retiring_cursor_slot.take());
                }
                (submission.presentation_feedbacks, damage_blobs)
            }
            SubmittedFrame::DirectScanout {
                submission,
                scanout,
                damage_blobs,
                cursor_slot,
                ..
            } => {
                // Park the in-flight scanout fb so we never RMFB a framebuffer KMS may
                // still be scanning out across VT quiesce or resume.
                self.displayed_external_fb = Some(scanout);
                if self.displayed_overlay_fbs.is_empty() {
                    self.displayed_overlay_fbs = std::mem::take(&mut self.retiring_overlay_fbs);
                }
                if self.displayed_cursor_slot.is_none() {
                    self.displayed_cursor_slot =
                        cursor_slot.or_else(|| self.retiring_cursor_slot.take());
                }
                (submission.presentation_feedbacks, damage_blobs)
            }
            SubmittedFrame::Underlay {
                submission,
                underlay_scanout,
                damage_blobs,
                cursor_slot,
                ..
            } => {
                if let Some(scanout) = underlay_scanout {
                    self.displayed_external_fb = Some(scanout);
                }
                if self.displayed_overlay_fbs.is_empty() {
                    self.displayed_overlay_fbs = std::mem::take(&mut self.retiring_overlay_fbs);
                }
                if self.displayed_cursor_slot.is_none() {
                    self.displayed_cursor_slot =
                        cursor_slot.or_else(|| self.retiring_cursor_slot.take());
                }
                self.reset_underlay_overlay_state();
                (submission.presentation_feedbacks, damage_blobs)
            }
            SubmittedFrame::CursorOnly { submission, cursor_slot, .. } => {
                if self.displayed_cursor_slot.is_none() {
                    self.displayed_cursor_slot =
                        cursor_slot.or_else(|| self.retiring_cursor_slot.take());
                }
                (submission.presentation_feedbacks, Vec::new())
            }
            SubmittedFrame::ModeFastset { submission } => {
                (submission.presentation_feedbacks, Vec::new())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_submission(id: u64) -> OutputSubmission {
        OutputSubmission {
            id,
            output_id: None,
            scene: Vec::new(),
            in_frame_surfaces: Vec::new(),
            surface_revisions: Vec::new(),
            presentation_feedbacks: Vec::new(),
            zero_copy: false,
            effects: Vec::new(),
            scene_build_duration: std::time::Duration::ZERO,
            render_submit_duration: std::time::Duration::ZERO,
            commit_duration: std::time::Duration::ZERO,
            submitted_at: Instant::now(),
            protected: false,
            async_flip: false,
        }
    }

    #[test]
    fn one_flip_in_flight_blocks_second_render_start() {
        let mut core = OutputPipelineCore {
            phase: PipelinePhase::Idle,
            render_buffer_index: 1,
            force_full_redraw_generation: 1,
            completed_full_redraw_generation: 0,
            next_submission_id: 1,
            ..Default::default()
        };
        assert!(core.begin_render());
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 1,
            damage: DamageRegion::new(),
            submission: test_submission(1),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert_eq!(core.phase(), PipelinePhase::WaitingForFlip);
        assert!(!core.begin_render());
    }

    #[test]
    fn stopping_commits_blocks_render_and_marks_a_full_redraw() {
        let mut core = OutputPipelineCore::default();
        core.phase = PipelinePhase::WaitingForFlip;
        core.set_force_full_redraw(false);
        core.commits_stopped = true;
        core.mark_render_failed();
        assert_eq!(core.phase(), PipelinePhase::Idle);
        assert!(core.force_full_redraw());
        assert!(!core.begin_render());
    }

    #[test]
    fn begin_render_starts_immediately_when_pipeline_is_idle() {
        let mut core = OutputPipelineCore {
            phase: PipelinePhase::Idle,
            render_buffer_index: 1,
            force_full_redraw_generation: 1,
            completed_full_redraw_generation: 0,
            next_submission_id: 1,
            ..Default::default()
        };
        assert!(core.begin_render());
        assert_eq!(core.phase(), PipelinePhase::Rendering);
    }

    fn rect(x: i32, y: i32, width: i32, height: i32) -> RectI {
        RectI::new(x, y, width, height).unwrap()
    }

    fn covers(core: &OutputPipelineCore, area: RectI) -> bool {
        core.pending_damage
            .iter()
            .any(|entry| entry.region.intersects_rect(area))
    }

    fn submit(core: &mut OutputPipelineCore) {
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 0,
            damage: DamageRegion::new(),
            submission: test_submission(1),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
    }

    #[test]
    fn queued_damage_stays_on_its_output_pipeline() {
        let left = rect(90, 0, 10, 20);
        let right = rect(0, 0, 20, 20);
        let mut left_core = OutputPipelineCore::default();
        let mut right_core = OutputPipelineCore::default();
        left_core.queue_pending_damage(left);
        right_core.queue_pending_damage(right);
        assert!(covers(&left_core, left));
        assert!(!covers(&left_core, right));
        assert!(covers(&right_core, right));
        assert!(!covers(&right_core, left));
        assert!(left_core.last_scene.is_empty());
        assert!(right_core.last_scene.is_empty());
    }

    #[test]
    fn damage_queued_during_flight_survives_successful_retirement() {
        let presented = rect(0, 0, 10, 10);
        let newer = rect(20, 0, 10, 10);
        let mut core = OutputPipelineCore::default();
        core.queue_pending_damage(presented);
        let snapshot = core.snapshot_pending_damage();
        assert!(snapshot.intersects_rect(presented));
        core.queue_pending_damage(newer);
        submit(&mut core);
        assert!(core.finish_page_flip(1).is_some());
        assert!(!covers(&core, presented));
        assert!(covers(&core, newer));
        assert!(core.last_scene.is_empty());
    }

    #[test]
    fn render_and_submission_failure_keep_queued_damage() {
        let area = rect(4, 4, 12, 12);
        let mut core = OutputPipelineCore::default();
        core.queue_pending_damage(area);
        let snapshot = core.snapshot_pending_damage();
        assert!(snapshot.intersects_rect(area));
        core.mark_render_failed();
        assert!(covers(&core, area));
        assert!(core.snapshot_pending_damage().intersects_rect(area));

        let mut submitted = OutputPipelineCore::default();
        submitted.queue_pending_damage(area);
        submitted.snapshot_pending_damage();
        submit(&mut submitted);
        submitted.queue_pending_damage(rect(40, 0, 8, 8));
        submitted.mark_render_failed();
        assert!(covers(&submitted, area));
        assert!(covers(&submitted, rect(40, 0, 8, 8)));

        let mut discarded = OutputPipelineCore::default();
        discarded.queue_pending_damage(area);
        discarded.snapshot_pending_damage();
        submit(&mut discarded);
        let _ = discarded.take_in_flight_presentation_feedbacks_for_discard();
        assert!(covers(&discarded, area));
        assert!(discarded.finish_page_flip(1).is_none());
        assert!(covers(&discarded, area));
    }

    #[test]
    fn successful_submission_retires_the_snapshotted_generation() {
        let area = rect(1, 2, 3, 4);
        let mut core = OutputPipelineCore::default();
        core.queue_pending_damage(area);
        assert!(core.snapshot_pending_damage().intersects_rect(area));
        submit(&mut core);
        assert!(core.finish_page_flip(1).is_some());
        assert!(!covers(&core, area));
        assert!(core.pending_damage.is_empty());
    }

    #[test]
    fn pending_damage_is_unioned_before_buffer_age_accumulation() {
        let output = rect(0, 0, 100, 100);
        let scene = rect(0, 0, 10, 10);
        let pending = rect(20, 0, 10, 10);
        let history = rect(40, 0, 10, 10);
        let mut core = OutputPipelineCore {
            force_full_redraw_generation: 0,
            completed_full_redraw_generation: 0,
            present_count: 2,
            rendered_buffer_present_id: [Some(1), None],
            ..Default::default()
        };
        core.damage_history
            .push_front(DamageRegion::from_rect(history));
        core.queue_pending_damage(pending);
        let mut base = DamageRegion::from_rect(scene);
        base.add_region(&core.snapshot_pending_damage());
        let accumulated = core.accumulate_damage_from_age(base, output);
        assert!(accumulated.intersects_rect(scene));
        assert!(accumulated.intersects_rect(pending));
        assert!(accumulated.intersects_rect(history));
        assert!(!accumulated.intersects_rect(rect(70, 70, 10, 10)));
    }

    #[test]
    fn allocate_submission_id_is_monotonic_and_never_zero() {
        let mut core = OutputPipelineCore { next_submission_id: 1, ..Default::default() };
        assert_eq!(core.allocate_submission_id(), 1);
        assert_eq!(core.allocate_submission_id(), 2);
        core.next_submission_id = u64::MAX;
        assert_eq!(core.allocate_submission_id(), u64::MAX);
        assert_eq!(core.allocate_submission_id(), 1);
        assert_eq!(core.allocate_submission_id(), 2);
    }

    #[test]
    fn finish_page_flip_ignores_mismatched_submission_token() {
        let mut core = OutputPipelineCore {
            phase: PipelinePhase::Idle,
            render_buffer_index: 1,
            force_full_redraw_generation: 1,
            completed_full_redraw_generation: 0,
            next_submission_id: 1,
            ..Default::default()
        };
        assert!(core.begin_render());
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 1,
            damage: DamageRegion::new(),
            submission: test_submission(7),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert!(core.finish_page_flip(6).is_none());
        assert_eq!(core.phase(), PipelinePhase::WaitingForFlip);
        assert_eq!(core.in_flight_submission_id(), Some(7));

        assert!(core.finish_page_flip(0).is_none());
        assert_eq!(core.phase(), PipelinePhase::WaitingForFlip);
        assert_eq!(core.in_flight_submission_id(), Some(7));

        let completed = core
            .finish_page_flip(7)
            .expect("matching token must complete");
        assert_eq!(completed.submission.id, 7);
        assert_eq!(core.phase(), PipelinePhase::Idle);
        assert_eq!(core.in_flight_submission_id(), None);
    }

    #[test]
    fn accumulate_damage_from_age_falls_back_to_full_output_when_age_exceeds_history() {
        let output_bounds = rect(0, 0, 100, 100);
        let small_damage = DamageRegion::from_rect(rect(10, 10, 12, 12));
        let mut core = OutputPipelineCore {
            force_full_redraw_generation: 0,
            completed_full_redraw_generation: 0,
            present_count: 2,
            rendered_buffer_present_id: [Some(1), None],
            ..Default::default()
        };
        core.damage_history
            .push_front(DamageRegion::from_rect(rect(20, 20, 8, 8)));
        assert_eq!(core.buffer_age(), Some(2));
        assert!(!core.force_full_redraw());

        core.damage_history.clear();
        let accumulated = core.accumulate_damage_from_age(small_damage, output_bounds);
        let mut expected = DamageRegion::from_rect(output_bounds);
        expected.subtract_region(&accumulated);
        assert!(expected.is_empty());
    }

    #[test]
    fn stale_finish_page_flip_after_quiesce_is_ignored_without_corrupting_state() {
        let mut core = OutputPipelineCore {
            phase: PipelinePhase::Idle,
            next_submission_id: 1,
            ..Default::default()
        };
        assert!(core.begin_render());
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 0,
            damage: DamageRegion::new(),
            submission: test_submission(1),
            damage_blobs: vec![42],
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert_eq!(core.phase(), PipelinePhase::WaitingForFlip);

        let (feedbacks, damage_blobs) = core.quiesce();
        assert!(feedbacks.is_empty());
        assert_eq!(damage_blobs, vec![42]);
        assert_eq!(core.phase(), PipelinePhase::Idle);

        assert!(core.finish_page_flip(1).is_none());
        assert_eq!(core.phase(), PipelinePhase::Idle);
        assert_eq!(core.in_flight_submission_id(), None);
    }

    #[test]
    fn discard_in_flight_preserves_displayed_cursor_slot_from_in_flight_and_retiring() {
        let mut with_in_flight_slot =
            OutputPipelineCore { displayed_cursor_slot: Some(0), ..Default::default() };
        with_in_flight_slot.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 0,
            damage: DamageRegion::new(),
            submission: test_submission(1),
            damage_blobs: vec![99],
            cursor_slot: Some(1),
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert_eq!(with_in_flight_slot.displayed_cursor_slot, None);
        assert_eq!(with_in_flight_slot.retiring_cursor_slot, Some(0));
        let (_, blobs) = with_in_flight_slot.take_in_flight_presentation_feedbacks_for_discard();
        assert_eq!(blobs, vec![99]);
        assert_eq!(with_in_flight_slot.displayed_cursor_slot, Some(1));
        assert_eq!(with_in_flight_slot.phase(), PipelinePhase::Idle);

        let mut with_retiring_slot =
            OutputPipelineCore { displayed_cursor_slot: Some(0), ..Default::default() };
        with_retiring_slot.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 0,
            damage: DamageRegion::new(),
            submission: test_submission(2),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert_eq!(with_retiring_slot.displayed_cursor_slot, None);
        assert_eq!(with_retiring_slot.retiring_cursor_slot, Some(0));
        let _ = with_retiring_slot.take_in_flight_presentation_feedbacks_for_discard();
        assert_eq!(with_retiring_slot.displayed_cursor_slot, Some(0));
        assert_eq!(with_retiring_slot.retiring_cursor_slot, None);
        assert_eq!(with_retiring_slot.phase(), PipelinePhase::Idle);
    }

    #[test]
    fn composited_and_direct_scanout_tokens_release_only_after_kms_leaves_buffer() {
        let queue = crate::sync::BufferReleaseQueue::default();
        let make_token = |buffer_id: u32| {
            let buffer = crate::clients::Resolved::new(
                crate::clients::ClientId::from_raw(1),
                crate::protocol_generated::WlBufferId::from(buffer_id),
                crate::state::ObjectId::from(buffer_id as usize),
            );
            (
                buffer,
                crate::sync::BufferReleaseToken::new(
                    buffer,
                    crate::sync::ReleasePoint::None,
                    Vec::new(),
                    queue.clone(),
                ),
            )
        };

        let mut core = OutputPipelineCore::default();

        // Composited frame pins its tokens until finish_page_flip.
        let (comp_buf, comp_token) = make_token(10);
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 0,
            damage: DamageRegion::new(),
            submission: test_submission(1),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: vec![comp_token],
            overlay_fbs: Vec::new(),
        });
        assert!(queue.is_empty());
        assert!(core.finish_page_flip(1).is_some());
        assert!(!queue.is_empty());
        let mut dispatcher = crate::runner::Dispatcher::default();
        queue.drain_into(&mut dispatcher);
        let actions = dispatcher.test_take_queued_actions::<crate::clients::ClientAction>();
        assert!(matches!(
            actions.as_slice(),
            [crate::clients::ClientAction::ReleaseBuffer { buffer }] if *buffer == comp_buf
        ));

        // Direct scanout pins scanout token in displayed_external_fb across its own
        // flip and in retiring_external_fb across the next submit, releasing only once
        // the next frame finishes flipping. Cursor surface tokens release on its own flip.
        let (scanout_buf, scanout_token) = make_token(20);
        let (cursor_buf, cursor_token) = make_token(21);
        core.mark_frame_submitted(SubmittedFrame::DirectScanout {
            submission: test_submission(2),
            scanout: ExternalScanoutFb::test_dummy(Some(scanout_token)),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            cursor_release_tokens: vec![cursor_token],
        });
        assert!(queue.is_empty());
        assert!(core.finish_page_flip(2).is_some());
        assert!(!queue.is_empty());
        queue.drain_into(&mut dispatcher);
        let actions = dispatcher.test_take_queued_actions::<crate::clients::ClientAction>();
        assert!(matches!(
            actions.as_slice(),
            [crate::clients::ClientAction::ReleaseBuffer { buffer }] if *buffer == cursor_buf
        ));

        // Next composited submit moves scanout fb into retiring_external_fb; still pinned.
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 1,
            damage: DamageRegion::new(),
            submission: test_submission(3),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert!(queue.is_empty());
        assert!(core.finish_page_flip(3).is_some());
        assert!(!queue.is_empty());
        queue.drain_into(&mut dispatcher);
        let actions = dispatcher.test_take_queued_actions::<crate::clients::ClientAction>();
        assert!(matches!(
            actions.as_slice(),
            [crate::clients::ClientAction::ReleaseBuffer { buffer }] if *buffer == scanout_buf
        ));

        // Clearing external scanout fbs (e.g., monitor power-off / disable) releases immediately.
        let (scanout_buf2, scanout_token2) = make_token(22);
        core.mark_frame_submitted(SubmittedFrame::DirectScanout {
            submission: test_submission(4),
            scanout: ExternalScanoutFb::test_dummy(Some(scanout_token2)),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            cursor_release_tokens: Vec::new(),
        });
        assert!(core.finish_page_flip(4).is_some());
        assert!(queue.is_empty());
        core.clear_external_scanout_fbs();
        assert!(!queue.is_empty());
        queue.drain_into(&mut dispatcher);
        let actions = dispatcher.test_take_queued_actions::<crate::clients::ClientAction>();
        assert!(matches!(
            actions.as_slice(),
            [crate::clients::ClientAction::ReleaseBuffer { buffer }] if *buffer == scanout_buf2
        ));
    }

    #[test]
    fn mark_render_failed_restores_retiring_cursor_slot_when_displayed_is_none() {
        let mut core = OutputPipelineCore {
            displayed_cursor_slot: None,
            retiring_cursor_slot: Some(0),
            phase: PipelinePhase::WaitingForFlip,
            ..Default::default()
        };
        core.mark_render_failed();
        assert_eq!(core.displayed_cursor_slot, Some(0));
        assert_eq!(core.retiring_cursor_slot, None);
        assert_eq!(core.phase(), PipelinePhase::Idle);

        let mut submitted =
            OutputPipelineCore { displayed_cursor_slot: Some(0), ..Default::default() };
        submitted.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 1,
            damage: DamageRegion::new(),
            submission: test_submission(3),
            damage_blobs: Vec::new(),
            cursor_slot: Some(1),
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        submitted.mark_render_failed();
        assert_eq!(submitted.displayed_cursor_slot, Some(1));
        assert_eq!(submitted.phase(), PipelinePhase::Idle);
    }

    #[test]
    fn force_full_redraw_queued_during_in_flight_flip_survives_flip_completion() {
        let mut core = OutputPipelineCore {
            phase: PipelinePhase::Idle,
            render_buffer_index: 1,
            force_full_redraw_generation: 1,
            completed_full_redraw_generation: 0,
            next_submission_id: 1,
            ..Default::default()
        };
        assert!(core.force_full_redraw());

        assert!(core.begin_render());
        let _ = core.snapshot_pending_damage();
        let id1 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 1,
            damage: DamageRegion::new(),
            submission: test_submission(id1),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });

        // A new full-redraw request arrives while flip 1 is in flight.
        core.set_force_full_redraw(true);
        assert!(core.finish_page_flip(id1).is_some());
        assert!(core.force_full_redraw());

        assert!(core.begin_render());
        let _ = core.snapshot_pending_damage();
        let id2 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 0,
            damage: DamageRegion::new(),
            submission: test_submission(id2),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert!(core.finish_page_flip(id2).is_some());
        assert!(!core.force_full_redraw());
    }

    #[test]
    fn force_full_redraw_between_snapshot_and_submit_and_restore_buffers_clear_state() {
        let surface_key = |id: u32| {
            crate::clients::Resolved::new(
                crate::clients::ClientId::from_raw(1),
                crate::protocol_generated::WlSurfaceId::from(id),
                crate::state::ObjectId::from(id as usize),
            )
        };
        let surf_a = surface_key(10);
        let surf_b = surface_key(11);
        let effect = RecordedEffectState {
            phase: crate::render::FramePhase::Overlay,
            after_texture_count: 0,
            element: crate::render::EffectElement::DimOverlay {
                clip: crate::state::RootSurfaceClip::new(
                    rect(0, 0, 10, 10),
                    0,
                    crate::config::RoundingPower::DEFAULT,
                ),
                alpha: 128,
            },
        };

        let mut core = OutputPipelineCore::new();
        assert!(core.begin_render());
        let _ = core.snapshot_pending_damage();
        let id1 = core.allocate_submission_id();
        let mut sub1 = test_submission(id1);
        sub1.surface_revisions = vec![(surf_a, 10), (surf_b, 20)];
        sub1.effects = vec![effect.clone()];
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 1,
            damage: DamageRegion::new(),
            submission: sub1,
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert!(core.finish_page_flip(id1).is_some());
        assert!(!core.force_full_redraw());
        assert_eq!(core.last_surface_revision(surf_a), Some(10));
        assert_eq!(core.last_surface_revision(surf_b), Some(20));
        assert_eq!(core.last_effects().len(), 1);

        // Full-redraw request arriving between snapshot_pending_damage() and
        // mark_frame_submitted() must survive finish_page_flip(), and finish_page_flip()
        // must replace (not merge) last_surface_revisions.
        assert!(core.begin_render());
        let _ = core.snapshot_pending_damage();
        core.set_force_full_redraw(true);
        let id2 = core.allocate_submission_id();
        let mut sub2 = test_submission(id2);
        sub2.surface_revisions = vec![(surf_a, 11)];
        sub2.effects = vec![effect];
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 0,
            damage: DamageRegion::new(),
            submission: sub2,
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert!(core.finish_page_flip(id2).is_some());
        assert!(core.force_full_redraw());
        assert_eq!(core.last_surface_revision(surf_a), Some(11));
        assert_eq!(core.last_surface_revision(surf_b), None);
        assert_eq!(core.last_effects().len(), 1);

        // restore_buffers clears cached surface revisions and effects and forces full redraw.
        core.restore_buffers_state(0);
        assert_eq!(core.last_surface_revision(surf_a), None);
        assert!(core.last_surface_revisions.is_empty());
        assert!(core.last_effects().is_empty());
        assert!(core.force_full_redraw());
    }

    #[test]
    fn output_pipeline_retains_overlay_fbs_across_flip_and_render_failure() {
        let queue = crate::sync::BufferReleaseQueue::default();
        let make_token = |buffer_id: u32| {
            let buffer = crate::clients::Resolved::new(
                crate::clients::ClientId::from_raw(1),
                crate::protocol_generated::WlBufferId::from(buffer_id),
                crate::state::ObjectId::from(buffer_id as usize),
            );
            (
                buffer,
                crate::sync::BufferReleaseToken::new(
                    buffer,
                    crate::sync::ReleasePoint::None,
                    Vec::new(),
                    queue.clone(),
                ),
            )
        };

        let mut core = OutputPipelineCore::default();
        let mut dispatcher = crate::runner::Dispatcher::default();

        // 1. Composited frame with an overlay FB pins it across its own flip and
        // through the next composited submit (retiring_overlay_fbs), releasing only
        // once the next flip finishes.
        let (ov_buf1, ov_token1) = make_token(30);
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 0,
            damage: DamageRegion::new(),
            submission: test_submission(1),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: vec![ExternalScanoutFb::test_dummy(Some(ov_token1))],
        });
        assert!(queue.is_empty());
        assert!(core.finish_page_flip(1).is_some());
        assert!(queue.is_empty());
        assert_eq!(core.displayed_overlay_fbs.len(), 1);

        // Next composited submit without overlays moves ov_token1 to retiring_overlay_fbs.
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 1,
            damage: DamageRegion::new(),
            submission: test_submission(2),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert!(queue.is_empty());
        assert!(core.displayed_overlay_fbs.is_empty());
        assert_eq!(core.retiring_overlay_fbs.len(), 1);
        assert!(core.finish_page_flip(2).is_some());
        assert!(!queue.is_empty());
        queue.drain_into(&mut dispatcher);
        let actions = dispatcher.test_take_queued_actions::<crate::clients::ClientAction>();
        assert!(matches!(
            actions.as_slice(),
            [crate::clients::ClientAction::ReleaseBuffer { buffer }] if *buffer == ov_buf1
        ));

        // 2. Render failure on an in-flight Composited frame with overlays parks them
        // into displayed_overlay_fbs so KMS never RMFBs an active overlay.
        let (ov_buf2, ov_token2) = make_token(31);
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 0,
            damage: DamageRegion::new(),
            submission: test_submission(3),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: vec![ExternalScanoutFb::test_dummy(Some(ov_token2))],
        });
        core.mark_render_failed();
        assert!(queue.is_empty());
        assert_eq!(core.displayed_overlay_fbs.len(), 1);

        // 3. Subsequent failed frame without overlays (and DirectScanout discard) restores
        // retiring_overlay_fbs when displayed_overlay_fbs is empty.
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 1,
            damage: DamageRegion::new(),
            submission: test_submission(4),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert!(core.displayed_overlay_fbs.is_empty());
        assert_eq!(core.retiring_overlay_fbs.len(), 1);
        core.mark_render_failed();
        assert!(queue.is_empty());
        assert_eq!(core.displayed_overlay_fbs.len(), 1);

        let (_, scanout_token) = make_token(32);
        core.mark_frame_submitted(SubmittedFrame::DirectScanout {
            submission: test_submission(5),
            scanout: ExternalScanoutFb::test_dummy(Some(scanout_token)),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            cursor_release_tokens: Vec::new(),
        });
        assert_eq!(core.retiring_overlay_fbs.len(), 1);
        let _ = core.take_in_flight_presentation_feedbacks_for_discard();
        assert!(queue.is_empty());
        assert_eq!(core.displayed_overlay_fbs.len(), 1);

        // 4. clear_external_scanout_fbs drops all retained overlay FBs immediately.
        core.clear_external_scanout_fbs();
        assert!(!queue.is_empty());
        queue.drain_into(&mut dispatcher);
        let actions = dispatcher.test_take_queued_actions::<crate::clients::ClientAction>();
        assert!(actions.iter().any(|action| matches!(
            action,
            crate::clients::ClientAction::ReleaseBuffer { buffer } if *buffer == ov_buf2
        )));
    }

    #[test]
    fn output_pipeline_tracks_last_presented_protected_across_flips_and_quiesce() {
        let mut core = OutputPipelineCore::new();
        assert_eq!(core.last_presented_protected, None);

        // Composited unprotected flip -> Some(false).
        assert!(core.begin_render());
        let id1 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 1,
            damage: DamageRegion::new(),
            submission: test_submission(id1),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert!(core.finish_page_flip(id1).is_some());
        assert_eq!(core.last_presented_protected, Some(false));

        // Composited protected flip -> Some(true).
        assert!(core.begin_render());
        let id2 = core.allocate_submission_id();
        let mut protected_sub = test_submission(id2);
        protected_sub.protected = true;
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 0,
            damage: DamageRegion::new(),
            submission: protected_sub,
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert!(core.finish_page_flip(id2).is_some());
        assert_eq!(core.last_presented_protected, Some(true));

        // Direct scanout flip -> None (composited displayed_buffer is stale).
        assert!(core.begin_render());
        let id3 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::DirectScanout {
            submission: test_submission(id3),
            scanout: ExternalScanoutFb::test_dummy(None),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            cursor_release_tokens: Vec::new(),
        });
        assert!(core.finish_page_flip(id3).is_some());
        assert_eq!(core.last_presented_protected, None);

        // Composited flip followed by clear_external_scanout_fbs -> None.
        assert!(core.begin_render());
        let id4 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 1,
            damage: DamageRegion::new(),
            submission: test_submission(id4),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert!(core.finish_page_flip(id4).is_some());
        assert_eq!(core.last_presented_protected, Some(false));
        core.clear_external_scanout_fbs();
        assert_eq!(core.last_presented_protected, None);

        // Composited flip followed by restore_buffers_state -> None.
        assert!(core.begin_render());
        let id5 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 0,
            damage: DamageRegion::new(),
            submission: test_submission(id5),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert!(core.finish_page_flip(id5).is_some());
        assert_eq!(core.last_presented_protected, Some(false));
        core.restore_buffers_state(0);
        assert_eq!(core.last_presented_protected, None);

        // Composited flip followed by quiesce -> None.
        assert!(core.begin_render());
        let id6 = core.allocate_submission_id();
        let mut protected_sub2 = test_submission(id6);
        protected_sub2.protected = true;
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 1,
            damage: DamageRegion::new(),
            submission: protected_sub2,
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert!(core.finish_page_flip(id6).is_some());
        assert_eq!(core.last_presented_protected, Some(true));
        let _ = core.quiesce();
        assert_eq!(core.last_presented_protected, None);
    }

    #[test]
    fn cursor_only_flip_preserves_swapchain_age_and_updates_cursor_slot() {
        let queue = crate::sync::BufferReleaseQueue::default();
        let make_token = |buffer_id: u32| {
            let buffer = crate::clients::Resolved::new(
                crate::clients::ClientId::from_raw(1),
                crate::protocol_generated::WlBufferId::from(buffer_id),
                crate::state::ObjectId::from(buffer_id as usize),
            );
            (
                buffer,
                crate::sync::BufferReleaseToken::new(
                    buffer,
                    crate::sync::ReleasePoint::None,
                    Vec::new(),
                    queue.clone(),
                ),
            )
        };

        let mut core = OutputPipelineCore::new();
        let mut dispatcher = crate::runner::Dispatcher::default();

        // Establish two composited flips so buffer_age() == Some(2) and damage_history has 2 entries.
        assert!(core.begin_render());
        let id1 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 1,
            damage: DamageRegion::from_rect(rect(0, 0, 10, 10)),
            submission: test_submission(id1),
            damage_blobs: Vec::new(),
            cursor_slot: Some(0),
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert!(core.finish_page_flip(id1).is_some());

        assert!(core.begin_render());
        let id2 = core.allocate_submission_id();
        let mut sub2 = test_submission(id2);
        sub2.protected = true;
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 0,
            damage: DamageRegion::from_rect(rect(10, 0, 10, 10)),
            submission: sub2,
            damage_blobs: Vec::new(),
            cursor_slot: Some(0),
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert!(core.finish_page_flip(id2).is_some());

        assert_eq!(core.displayed_buffer_index, 0);
        assert_eq!(core.render_buffer_index, 1);
        assert_eq!(core.present_count, 2);
        assert_eq!(core.buffer_age(), Some(2));
        assert_eq!(core.damage_history.len(), 2);
        assert_eq!(core.last_presented_protected, Some(true));
        assert_eq!(core.displayed_cursor_slot, Some(0));

        // CursorOnly flip: Some(0) -> Some(1).
        let (cursor_buf, cursor_token) = make_token(40);
        let id3 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::CursorOnly {
            submission: test_submission(id3),
            cursor_slot: Some(1),
            cursor_release_tokens: vec![cursor_token],
        });
        assert_eq!(core.phase(), PipelinePhase::WaitingForFlip);
        assert_eq!(core.in_flight_submission_id(), Some(id3));
        assert_eq!(core.displayed_cursor_slot, None);
        assert_eq!(core.retiring_cursor_slot, Some(0));
        assert!(queue.is_empty());

        let completed = core
            .finish_page_flip(id3)
            .expect("CursorOnly flip must complete");
        assert_eq!(completed.submission.id, id3);
        assert!(completed.damage_blobs.is_empty());
        assert_eq!(core.phase(), PipelinePhase::Idle);
        assert_eq!(core.displayed_cursor_slot, Some(1));
        assert_eq!(core.retiring_cursor_slot, None);
        assert_eq!(core.displayed_buffer_index, 0);
        assert_eq!(core.render_buffer_index, 1);
        assert_eq!(core.present_count, 2);
        assert_eq!(core.buffer_age(), Some(2));
        assert_eq!(core.damage_history.len(), 2);
        assert_eq!(core.last_presented_protected, Some(true));
        assert!(!queue.is_empty());
        queue.drain_into(&mut dispatcher);
        let actions = dispatcher.test_take_queued_actions::<crate::clients::ClientAction>();
        assert!(matches!(
            actions.as_slice(),
            [crate::clients::ClientAction::ReleaseBuffer { buffer }] if *buffer == cursor_buf
        ));

        // CursorOnly flip: Some(1) -> None (cursor hidden).
        let id4 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::CursorOnly {
            submission: test_submission(id4),
            cursor_slot: None,
            cursor_release_tokens: Vec::new(),
        });
        assert_eq!(core.retiring_cursor_slot, Some(1));
        assert!(core.finish_page_flip(id4).is_some());
        assert_eq!(core.displayed_cursor_slot, None);
        assert_eq!(core.retiring_cursor_slot, None);
        assert_eq!(core.displayed_buffer_index, 0);
        assert_eq!(core.render_buffer_index, 1);
        assert_eq!(core.present_count, 2);
        assert_eq!(core.buffer_age(), Some(2));
        assert_eq!(core.damage_history.len(), 2);
        assert_eq!(core.last_presented_protected, Some(true));
    }

    #[test]
    fn cursor_only_flip_preserves_direct_scanout_and_overlay_fbs() {
        let queue = crate::sync::BufferReleaseQueue::default();
        let make_token = |buffer_id: u32| {
            let buffer = crate::clients::Resolved::new(
                crate::clients::ClientId::from_raw(1),
                crate::protocol_generated::WlBufferId::from(buffer_id),
                crate::state::ObjectId::from(buffer_id as usize),
            );
            (
                buffer,
                crate::sync::BufferReleaseToken::new(
                    buffer,
                    crate::sync::ReleasePoint::None,
                    Vec::new(),
                    queue.clone(),
                ),
            )
        };

        let mut core = OutputPipelineCore::new();

        // 1. Composited frame with overlay FB, followed by CursorOnly flip, failure, and discard.
        let (ov_buf, ov_token) = make_token(50);
        let id1 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 1,
            damage: DamageRegion::new(),
            submission: test_submission(id1),
            damage_blobs: Vec::new(),
            cursor_slot: Some(0),
            release_tokens: Vec::new(),
            overlay_fbs: vec![ExternalScanoutFb::test_dummy(Some(ov_token))],
        });
        assert!(core.finish_page_flip(id1).is_some());
        assert_eq!(core.displayed_overlay_fbs.len(), 1);
        assert_eq!(core.displayed_cursor_slot, Some(0));

        let id2 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::CursorOnly {
            submission: test_submission(id2),
            cursor_slot: Some(1),
            cursor_release_tokens: Vec::new(),
        });
        assert!(core.finish_page_flip(id2).is_some());
        assert!(queue.is_empty());
        assert_eq!(core.displayed_overlay_fbs.len(), 1);
        assert_eq!(core.displayed_cursor_slot, Some(1));

        // mark_render_failed on in-flight CursorOnly restores retiring_cursor_slot when cursor_slot is None.
        let id3 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::CursorOnly {
            submission: test_submission(id3),
            cursor_slot: None,
            cursor_release_tokens: Vec::new(),
        });
        assert_eq!(core.displayed_cursor_slot, None);
        assert_eq!(core.retiring_cursor_slot, Some(1));
        core.mark_render_failed();
        assert!(queue.is_empty());
        assert_eq!(core.phase(), PipelinePhase::Idle);
        assert_eq!(core.displayed_overlay_fbs.len(), 1);
        assert_eq!(core.displayed_cursor_slot, Some(1));
        assert_eq!(core.retiring_cursor_slot, None);

        // take_in_flight_presentation_feedbacks_for_discard on in-flight CursorOnly preserves overlays and restores slot.
        let id4 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::CursorOnly {
            submission: test_submission(id4),
            cursor_slot: Some(0),
            cursor_release_tokens: Vec::new(),
        });
        let (feedbacks, blobs) = core.take_in_flight_presentation_feedbacks_for_discard();
        assert!(feedbacks.is_empty());
        assert!(blobs.is_empty());
        assert!(queue.is_empty());
        assert_eq!(core.phase(), PipelinePhase::Idle);
        assert_eq!(core.displayed_overlay_fbs.len(), 1);
        assert_eq!(core.displayed_cursor_slot, Some(0));

        // 2. DirectScanout frame retires ov_buf, then CursorOnly flip, discard, and mark_render_failed preserve scanout_token.
        let (_, scanout_token) = make_token(51);
        let id5 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::DirectScanout {
            submission: test_submission(id5),
            scanout: ExternalScanoutFb::test_dummy(Some(scanout_token)),
            damage_blobs: Vec::new(),
            cursor_slot: Some(1),
            cursor_release_tokens: Vec::new(),
        });
        assert!(core.finish_page_flip(id5).is_some());
        assert!(core.displayed_external_fb.is_some());
        assert!(core.displayed_overlay_fbs.is_empty());
        assert_eq!(core.displayed_cursor_slot, Some(1));

        let mut dispatcher = crate::runner::Dispatcher::default();
        queue.drain_into(&mut dispatcher);
        let actions = dispatcher.test_take_queued_actions::<crate::clients::ClientAction>();
        assert!(matches!(
            actions.as_slice(),
            [crate::clients::ClientAction::ReleaseBuffer { buffer }] if *buffer == ov_buf
        ));

        let id6 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::CursorOnly {
            submission: test_submission(id6),
            cursor_slot: Some(0),
            cursor_release_tokens: Vec::new(),
        });
        assert!(core.finish_page_flip(id6).is_some());
        assert!(queue.is_empty());
        assert!(core.displayed_external_fb.is_some());
        assert_eq!(core.displayed_cursor_slot, Some(0));

        let id7 = core.allocate_submission_id();
        let (cursor_buf, cursor_token) = make_token(52);
        core.mark_frame_submitted(SubmittedFrame::CursorOnly {
            submission: test_submission(id7),
            cursor_slot: Some(1),
            cursor_release_tokens: vec![cursor_token],
        });
        let (_, blobs) = core.take_in_flight_presentation_feedbacks_for_discard();
        assert!(blobs.is_empty());
        assert!(core.displayed_external_fb.is_some());
        assert_eq!(core.displayed_cursor_slot, Some(1));

        // Only cursor_token was released (scanout_token remains pinned).
        queue.drain_into(&mut dispatcher);
        let actions = dispatcher.test_take_queued_actions::<crate::clients::ClientAction>();
        assert!(matches!(
            actions.as_slice(),
            [crate::clients::ClientAction::ReleaseBuffer { buffer }] if *buffer == cursor_buf
        ));

        let id8 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::CursorOnly {
            submission: test_submission(id8),
            cursor_slot: None,
            cursor_release_tokens: Vec::new(),
        });
        core.mark_render_failed();
        assert!(core.displayed_external_fb.is_some());
        assert_eq!(core.displayed_cursor_slot, Some(1));
        assert_eq!(core.retiring_cursor_slot, None);
    }

    #[test]
    fn mode_fastset_preserves_swapchain_age_cursor_and_overlays() {
        let queue = crate::sync::BufferReleaseQueue::default();
        let make_token = |buffer_id: u32| {
            let buffer = crate::clients::Resolved::new(
                crate::clients::ClientId::from_raw(1),
                crate::protocol_generated::WlBufferId::from(buffer_id),
                crate::state::ObjectId::from(buffer_id as usize),
            );
            crate::sync::BufferReleaseToken::new(
                buffer,
                crate::sync::ReleasePoint::None,
                Vec::new(),
                queue.clone(),
            )
        };

        let mut core = OutputPipelineCore::new();

        // Two composited flips establish buffer_age() == Some(2), damage_history.len() == 2,
        // an active overlay FB, and an active cursor slot.
        assert!(core.begin_render());
        let id1 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 1,
            damage: DamageRegion::from_rect(rect(0, 0, 10, 10)),
            submission: test_submission(id1),
            damage_blobs: Vec::new(),
            cursor_slot: Some(0),
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert!(!core.finish_page_flip(id1).unwrap().mode_fastset);

        assert!(core.begin_render());
        let id2 = core.allocate_submission_id();
        let mut sub2 = test_submission(id2);
        sub2.protected = true;
        let ov_token = make_token(60);
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 0,
            damage: DamageRegion::from_rect(rect(10, 0, 10, 10)),
            submission: sub2,
            damage_blobs: Vec::new(),
            cursor_slot: Some(1),
            release_tokens: Vec::new(),
            overlay_fbs: vec![ExternalScanoutFb::test_dummy(Some(ov_token))],
        });
        assert!(!core.finish_page_flip(id2).unwrap().mode_fastset);

        // ModeFastset submission and completion preserve swapchain age, present_count,
        // damage_history, cursor slot, overlay FBs, and last_presented_protected.
        let id3 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::ModeFastset { submission: test_submission(id3) });
        assert_eq!(core.phase(), PipelinePhase::WaitingForFlip);
        assert_eq!(core.in_flight_submission_id(), Some(id3));
        assert_eq!(core.displayed_cursor_slot, Some(1));
        assert_eq!(core.displayed_overlay_fbs.len(), 1);
        assert!(queue.is_empty());

        let completed = core
            .finish_page_flip(id3)
            .expect("ModeFastset flip must complete");
        assert_eq!(completed.submission.id, id3);
        assert!(completed.mode_fastset);
        assert!(completed.damage_blobs.is_empty());
        assert_eq!(core.phase(), PipelinePhase::Idle);
        assert_eq!(core.present_count, 2);
        assert_eq!(core.displayed_buffer_index, 0);
        assert_eq!(core.render_buffer_index, 1);
        assert_eq!(core.buffer_age(), Some(2));
        assert_eq!(core.damage_history.len(), 2);
        assert_eq!(core.displayed_cursor_slot, Some(1));
        assert_eq!(core.displayed_overlay_fbs.len(), 1);
        assert_eq!(core.last_presented_protected, Some(true));
        assert!(queue.is_empty());

        // DirectScanout external FB also remains pinned across ModeFastset flip, failure, and discard.
        let scanout_token = make_token(61);
        let id4 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::DirectScanout {
            submission: test_submission(id4),
            scanout: ExternalScanoutFb::test_dummy(Some(scanout_token)),
            damage_blobs: Vec::new(),
            cursor_slot: Some(0),
            cursor_release_tokens: Vec::new(),
        });
        assert!(!core.finish_page_flip(id4).unwrap().mode_fastset);
        // Drain ov_token released when DirectScanout retired the overlay FB.
        let mut dispatcher = crate::runner::Dispatcher::default();
        queue.drain_into(&mut dispatcher);
        let _ = dispatcher.test_take_queued_actions::<crate::clients::ClientAction>();
        assert!(queue.is_empty());

        let id5 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::ModeFastset { submission: test_submission(id5) });
        assert!(core.finish_page_flip(id5).unwrap().mode_fastset);
        assert!(core.displayed_external_fb.is_some());
        assert_eq!(core.displayed_cursor_slot, Some(0));
        assert!(queue.is_empty());

        let id6 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::ModeFastset { submission: test_submission(id6) });
        core.mark_render_failed();
        assert!(core.displayed_external_fb.is_some());
        assert_eq!(core.displayed_cursor_slot, Some(0));
        assert!(queue.is_empty());

        let id7 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::ModeFastset { submission: test_submission(id7) });
        let (_, blobs) = core.take_in_flight_presentation_feedbacks_for_discard();
        assert!(blobs.is_empty());
        assert!(core.displayed_external_fb.is_some());
        assert_eq!(core.displayed_cursor_slot, Some(0));
        assert!(queue.is_empty());
    }

    #[test]
    fn direct_scanout_invalidates_swapchain_but_preserves_primary_fb_validity_and_scanned_out_protected(
    ) {
        let mut core = OutputPipelineCore::new();
        assert!(!core.primary_fb_valid());
        assert_eq!(core.presented_scene_gen(), None);
        assert_eq!(core.last_scanned_out_protected(), None);
        assert!(!core.last_presented_has_software_cursor());
        assert!(!core.has_pending_damage());

        core.queue_pending_damage(rect(0, 0, 10, 10));
        assert!(core.has_pending_damage());

        assert!(core.begin_render());
        core.begin_scene_plan(42);
        let _ = core.snapshot_pending_damage();
        let id1 = core.allocate_submission_id();
        let mut sub1 = test_submission(id1);
        sub1.protected = true;
        core.mark_frame_submitted(SubmittedFrame::DirectScanout {
            submission: sub1,
            scanout: ExternalScanoutFb::test_dummy(None),
            damage_blobs: Vec::new(),
            cursor_slot: Some(0),
            cursor_release_tokens: Vec::new(),
        });
        assert!(core.finish_page_flip(id1).is_some());

        // Swapchain buffers are invalidated for composited mirrors/reuse, while scanned-out
        // primary FB remains valid and tracks protected + scene_gen.
        assert!(core.force_full_redraw());
        assert_eq!(core.last_presented_protected, None);
        assert!(core.primary_fb_valid());
        assert_eq!(core.last_scanned_out_protected(), Some(true));
        assert_eq!(core.presented_scene_gen(), Some(42));
        assert!(!core.last_presented_has_software_cursor());
        assert!(!core.has_pending_damage());

        // invalidate_swapchain_buffers() preserves primary_fb_valid().
        assert!(core.begin_render());
        core.begin_scene_plan(43);
        let _ = core.snapshot_pending_damage();
        let id2 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 1,
            damage: DamageRegion::new(),
            submission: test_submission(id2),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert!(core.finish_page_flip(id2).is_some());
        assert!(!core.force_full_redraw());
        assert!(core.primary_fb_valid());
        assert_eq!(core.last_scanned_out_protected(), Some(false));
        assert_eq!(core.presented_scene_gen(), Some(43));

        core.invalidate_swapchain_buffers();
        assert!(core.force_full_redraw());
        assert!(core.primary_fb_valid());
    }

    #[test]
    fn cursor_only_preserves_presented_scene_gen_primary_validity_and_software_cursor_flag() {
        let mut core = OutputPipelineCore::new();

        // Composited frame with software cursor baked in.
        assert!(core.begin_render());
        core.begin_scene_plan(7);
        core.set_planned_software_cursor(true);
        let _ = core.snapshot_pending_damage();
        let id1 = core.allocate_submission_id();
        let mut sub1 = test_submission(id1);
        sub1.protected = true;
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 1,
            damage: DamageRegion::new(),
            submission: sub1,
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert!(core.finish_page_flip(id1).is_some());
        assert!(core.primary_fb_valid());
        assert_eq!(core.presented_scene_gen(), Some(7));
        assert_eq!(core.last_scanned_out_protected(), Some(true));
        assert!(core.last_presented_has_software_cursor());

        // CursorOnly flip preserves primary validity, scene gen, protection, and sw-cursor flag.
        let id2 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::CursorOnly {
            submission: test_submission(id2),
            cursor_slot: Some(1),
            cursor_release_tokens: Vec::new(),
        });
        assert!(core.finish_page_flip(id2).is_some());
        assert!(core.primary_fb_valid());
        assert_eq!(core.presented_scene_gen(), Some(7));
        assert_eq!(core.last_scanned_out_protected(), Some(true));
        assert!(core.last_presented_has_software_cursor());

        // ModeFastset flip also preserves them.
        let id3 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::ModeFastset { submission: test_submission(id3) });
        assert!(core.finish_page_flip(id3).is_some());
        assert!(core.primary_fb_valid());
        assert_eq!(core.presented_scene_gen(), Some(7));
        assert_eq!(core.last_scanned_out_protected(), Some(true));
        assert!(core.last_presented_has_software_cursor());

        // commit_noop_scene_gen advances presented_scene_gen when primary_fb_valid() is true.
        core.commit_noop_scene_gen(8);
        assert_eq!(core.presented_scene_gen(), Some(8));

        // Subsequent Composited frame without software cursor clears last_presented_has_software_cursor.
        assert!(core.begin_render());
        core.begin_scene_plan(9);
        core.set_planned_software_cursor(false);
        let _ = core.snapshot_pending_damage();
        let id4 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 0,
            damage: DamageRegion::new(),
            submission: test_submission(id4),
            damage_blobs: Vec::new(),
            cursor_slot: Some(0),
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert!(core.finish_page_flip(id4).is_some());
        assert!(!core.last_presented_has_software_cursor());
        assert_eq!(core.presented_scene_gen(), Some(9));
        assert_eq!(core.last_scanned_out_protected(), Some(false));
    }

    #[test]
    fn external_force_full_redraw_and_quiesce_invalidate_primary_fb() {
        let mut core = OutputPipelineCore::new();

        let establish_primary = |core: &mut OutputPipelineCore, scene_gen: u64| {
            assert!(core.begin_render());
            core.begin_scene_plan(scene_gen);
            let _ = core.snapshot_pending_damage();
            let id = core.allocate_submission_id();
            core.mark_frame_submitted(SubmittedFrame::Composited {
                buffer_index: 1,
                damage: DamageRegion::new(),
                submission: test_submission(id),
                damage_blobs: Vec::new(),
                cursor_slot: None,
                release_tokens: Vec::new(),
                overlay_fbs: Vec::new(),
            });
            assert!(core.finish_page_flip(id).is_some());
            assert!(core.primary_fb_valid());
        };

        // 1. set_force_full_redraw(true) invalidates primary FB and blocks commit_noop_scene_gen.
        establish_primary(&mut core, 5);
        core.set_force_full_redraw(true);
        assert!(!core.primary_fb_valid());
        assert!(core.force_full_redraw());
        core.commit_noop_scene_gen(99);
        assert_eq!(core.presented_scene_gen(), Some(5));

        // 2. set_force_full_redraw(true) arriving after snapshot_pending_damage survives flip.
        assert!(core.begin_render());
        core.begin_scene_plan(6);
        let _ = core.snapshot_pending_damage();
        core.set_force_full_redraw(true);
        let id = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 0,
            damage: DamageRegion::new(),
            submission: test_submission(id),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert!(core.finish_page_flip(id).is_some());
        assert!(!core.primary_fb_valid());

        // 3. mark_frame_idle clears planned scene_gen and software-cursor flag.
        assert!(core.begin_render());
        core.begin_scene_plan(10);
        core.set_planned_software_cursor(true);
        core.mark_frame_idle();
        assert_eq!(core.planned_scene_gen, None);
        assert!(!core.planned_has_software_cursor);
        assert_eq!(core.planned_primary_generation, None);

        // 4. clear_external_scanout_fbs invalidates primary FB and clears tracking.
        establish_primary(&mut core, 11);
        core.clear_external_scanout_fbs();
        assert!(!core.primary_fb_valid());
        assert_eq!(core.presented_scene_gen(), None);
        assert_eq!(core.last_scanned_out_protected(), None);
        assert!(!core.last_presented_has_software_cursor());

        // 5. restore_buffers_state invalidates primary FB and clears tracking.
        establish_primary(&mut core, 12);
        core.restore_buffers_state(0);
        assert!(!core.primary_fb_valid());
        assert_eq!(core.presented_scene_gen(), None);
        assert_eq!(core.last_scanned_out_protected(), None);

        // 6. quiesce invalidates primary FB and clears tracking.
        establish_primary(&mut core, 13);
        let _ = core.quiesce();
        assert!(!core.primary_fb_valid());
        assert_eq!(core.presented_scene_gen(), None);
        assert_eq!(core.last_scanned_out_protected(), None);
    }

    #[test]
    fn direct_scanout_and_composited_return_all_damage_blobs_on_flip_and_discard() {
        let mut core = OutputPipelineCore::new();

        // 1. Composited returns all damage blobs on flip completion.
        assert!(core.begin_render());
        let id1 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 1,
            damage: DamageRegion::new(),
            submission: test_submission(id1),
            damage_blobs: vec![11, 22, 33],
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        let completed1 = core
            .finish_page_flip(id1)
            .expect("composited flip must complete");
        assert_eq!(completed1.damage_blobs, vec![11, 22, 33]);

        // 2. DirectScanout returns all damage blobs on flip completion.
        assert!(core.begin_render());
        let id2 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::DirectScanout {
            submission: test_submission(id2),
            scanout: ExternalScanoutFb::test_dummy(None),
            damage_blobs: vec![44],
            cursor_slot: None,
            cursor_release_tokens: Vec::new(),
        });
        let completed2 = core
            .finish_page_flip(id2)
            .expect("direct scanout flip must complete");
        assert_eq!(completed2.damage_blobs, vec![44]);

        // 3. Composited returns all damage blobs on discard.
        assert!(core.begin_render());
        let id3 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 0,
            damage: DamageRegion::new(),
            submission: test_submission(id3),
            damage_blobs: vec![55, 66],
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        let (_, discarded_composited) = core.take_in_flight_presentation_feedbacks_for_discard();
        assert_eq!(discarded_composited, vec![55, 66]);

        // 4. DirectScanout returns all damage blobs on quiesce.
        assert!(core.begin_render());
        let id4 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::DirectScanout {
            submission: test_submission(id4),
            scanout: ExternalScanoutFb::test_dummy(None),
            damage_blobs: vec![77, 88],
            cursor_slot: None,
            cursor_release_tokens: Vec::new(),
        });
        let (_, quiesced_scanout) = core.quiesce();
        assert_eq!(quiesced_scanout, vec![77, 88]);
    }

    fn test_surface_key(id: u32) -> SurfaceKey {
        crate::clients::Resolved::new(
            crate::clients::ClientId::from_raw(1),
            crate::protocol_generated::WlSurfaceId::from(id),
            crate::state::ObjectId::from(id as usize),
        )
    }

    fn test_overlay_redraw(buffer_index: usize, damage: DamageRegion) -> UnderlayOverlayRedraw {
        UnderlayOverlayRedraw { buffer_index, damage, scene: Vec::new(), effects: Vec::new() }
    }

    #[test]
    fn underlay_only_and_overlay_only_flips_preserve_untouched_plane_tokens_and_overlay_age() {
        let queue = crate::sync::BufferReleaseQueue::default();
        let make_token = |buffer_id: u32| {
            let buffer = crate::clients::Resolved::new(
                crate::clients::ClientId::from_raw(1),
                crate::protocol_generated::WlBufferId::from(buffer_id),
                crate::state::ObjectId::from(buffer_id as usize),
            );
            (
                buffer,
                crate::sync::BufferReleaseToken::new(
                    buffer,
                    crate::sync::ReleasePoint::None,
                    Vec::new(),
                    queue.clone(),
                ),
            )
        };

        let mut core = OutputPipelineCore::new();
        let mut dispatcher = crate::runner::Dispatcher::default();

        assert!(!core.is_underlay_active());
        assert!(!core.is_underlay_active_or_in_flight());
        assert_eq!(core.overlay_displayed_buffer_index(), 0);
        assert_eq!(core.overlay_render_buffer_index(), 1);
        assert_eq!(core.overlay_buffer_age(), None);
        assert!(core.overlay_force_full_redraw());
        assert!(core.overlay_damage_history().is_empty());

        // 1. Combined Underlay flip: sets Primary underlay FB + draws overlay index 1.
        let (ul_buf1, ul_token1) = make_token(70);
        let (transient_buf1, transient_token1) = make_token(71);
        let dmg1 = DamageRegion::from_rect(rect(0, 0, 10, 10));
        let identity = (test_surface_key(1), rect(0, 0, 100, 100));
        assert!(core.begin_render());
        core.begin_scene_plan(10);
        core.set_planned_software_cursor(true);
        let _ = core.snapshot_pending_damage();
        let id1 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Underlay {
            submission: test_submission(id1),
            underlay_identity: identity,
            underlay_scanout: Some(ExternalScanoutFb::test_dummy(Some(ul_token1))),
            overlay_redraw: Some(test_overlay_redraw(1, dmg1.clone())),
            damage_blobs: vec![101],
            cursor_slot: Some(0),
            release_tokens: vec![transient_token1],
        });
        assert!(!core.is_underlay_active());
        assert!(core.is_underlay_active_or_in_flight());
        assert!(core.submitted_has_software_cursor);
        assert!(!core.last_presented_has_software_cursor());
        assert!(queue.is_empty());

        let completed1 = core
            .finish_page_flip(id1)
            .expect("combined underlay flip must complete");
        assert_eq!(completed1.damage_blobs, vec![101]);
        assert!(!completed1.mode_fastset);
        assert!(core.is_underlay_active());
        assert!(core.is_underlay_active_or_in_flight());
        assert!(core.primary_fb_valid());
        assert!(core.force_full_redraw());
        assert_eq!(core.presented_scene_gen(), Some(10));
        assert!(core.last_presented_has_software_cursor());
        assert!(!core.submitted_has_software_cursor);
        assert_eq!(core.displayed_cursor_slot, Some(0));
        assert_eq!(core.overlay_displayed_buffer_index(), 1);
        assert_eq!(core.overlay_render_buffer_index(), 0);
        assert_eq!(core.overlay_present_count, 1);
        assert_eq!(core.overlay_buffer_age(), None);
        assert!(!core.overlay_force_full_redraw());
        assert_eq!(core.overlay_damage_history().len(), 1);
        assert!(core.overlay_damage_history()[0].intersects_rect(rect(0, 0, 10, 10)));

        // Transient token released; underlay FB token remains pinned.
        queue.drain_into(&mut dispatcher);
        let actions = dispatcher.test_take_queued_actions::<crate::clients::ClientAction>();
        assert!(matches!(
            actions.as_slice(),
            [crate::clients::ClientAction::ReleaseBuffer { buffer }] if *buffer == transient_buf1
        ));
        assert!(queue.is_empty());

        // 2. Underlay-only flip: replaces Primary FB, leaves overlay index/age/history untouched.
        let (ul_buf2, ul_token2) = make_token(72);
        assert!(core.begin_render());
        core.begin_scene_plan(11);
        core.set_planned_software_cursor(false);
        let _ = core.snapshot_pending_damage();
        let id2 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Underlay {
            submission: test_submission(id2),
            underlay_identity: identity,
            underlay_scanout: Some(ExternalScanoutFb::test_dummy(Some(ul_token2))),
            overlay_redraw: None,
            damage_blobs: vec![102],
            cursor_slot: Some(0),
            release_tokens: Vec::new(),
        });
        assert!(core.displayed_external_fb.is_none());
        assert!(!core.retiring_external_fbs.is_empty());
        assert!(queue.is_empty());

        let completed2 = core
            .finish_page_flip(id2)
            .expect("underlay-only flip must complete");
        assert_eq!(completed2.damage_blobs, vec![102]);
        assert!(core.displayed_external_fb.is_some());
        assert!(core.retiring_external_fbs.is_empty());
        assert!(!core.last_presented_has_software_cursor());
        assert_eq!(core.overlay_displayed_buffer_index(), 1);
        assert_eq!(core.overlay_render_buffer_index(), 0);
        assert_eq!(core.overlay_present_count, 1);
        assert_eq!(core.overlay_buffer_age(), None);
        assert_eq!(core.overlay_damage_history().len(), 1);

        // Old Primary underlay token released; new one stays pinned.
        queue.drain_into(&mut dispatcher);
        let actions = dispatcher.test_take_queued_actions::<crate::clients::ClientAction>();
        assert!(matches!(
            actions.as_slice(),
            [crate::clients::ClientAction::ReleaseBuffer { buffer }] if *buffer == ul_buf1
        ));
        assert!(queue.is_empty());

        // 3. Overlay-only flip (and hiding cursor with None): must NOT retire Primary FB!
        let dmg2 = DamageRegion::from_rect(rect(20, 0, 10, 10));
        assert!(core.begin_render());
        core.begin_scene_plan(12);
        let _ = core.snapshot_pending_damage();
        let id3 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Underlay {
            submission: test_submission(id3),
            underlay_identity: identity,
            underlay_scanout: None,
            overlay_redraw: Some(test_overlay_redraw(0, dmg2)),
            damage_blobs: vec![103],
            cursor_slot: None,
            release_tokens: Vec::new(),
        });
        assert!(core.displayed_external_fb.is_some());
        assert!(core.retiring_external_fbs.is_empty());
        assert_eq!(core.displayed_cursor_slot, None);
        assert_eq!(core.retiring_cursor_slot, Some(0));
        assert!(queue.is_empty());

        let completed3 = core
            .finish_page_flip(id3)
            .expect("overlay-only flip must complete");
        assert_eq!(completed3.damage_blobs, vec![103]);
        assert!(queue.is_empty());
        assert!(core.displayed_external_fb.is_some());
        assert_eq!(core.displayed_cursor_slot, None);
        assert_eq!(core.retiring_cursor_slot, None);
        assert_eq!(core.overlay_displayed_buffer_index(), 0);
        assert_eq!(core.overlay_render_buffer_index(), 1);
        assert_eq!(core.overlay_present_count, 2);
        assert_eq!(core.overlay_buffer_age(), Some(2));
        assert_eq!(core.overlay_damage_history().len(), 2);
        assert!(core.overlay_damage_history()[0].intersects_rect(rect(20, 0, 10, 10)));
        assert!(core.overlay_damage_history()[1].intersects_rect(rect(0, 0, 10, 10)));

        // 4. Subsequent overlay flips keep history newest-first and capped at 4.
        for (step, (idx, x)) in [(1, 30), (0, 40), (1, 50)].into_iter().enumerate() {
            assert!(core.begin_render());
            let id = core.allocate_submission_id();
            core.mark_frame_submitted(SubmittedFrame::Underlay {
                submission: test_submission(id),
                underlay_identity: identity,
                underlay_scanout: None,
                overlay_redraw: Some(test_overlay_redraw(
                    idx,
                    DamageRegion::from_rect(rect(x, 0, 10, 10)),
                )),
                damage_blobs: Vec::new(),
                cursor_slot: None,
                release_tokens: Vec::new(),
            });
            assert!(core.finish_page_flip(id).is_some());
            assert_eq!(core.overlay_present_count, 3 + step as u64);
            assert_eq!(core.overlay_buffer_age(), Some(2));
        }
        assert_eq!(core.overlay_damage_history().len(), 4);
        assert!(core
            .overlay_damage_history()
            .front()
            .unwrap()
            .intersects_rect(rect(50, 0, 10, 10)));
        assert!(core
            .overlay_damage_history()
            .back()
            .unwrap()
            .intersects_rect(rect(20, 0, 10, 10)));
        assert!(!core
            .overlay_damage_history()
            .iter()
            .any(|r| r.intersects_rect(rect(0, 0, 10, 10))));

        // External force_full_redraw invalidates overlay age.
        core.set_force_full_redraw(true);
        assert!(core.overlay_force_full_redraw());
        assert_eq!(core.overlay_buffer_age(), None);

        // Cleaning up releases ul_buf2.
        core.clear_external_scanout_fbs();
        queue.drain_into(&mut dispatcher);
        let actions = dispatcher.test_take_queued_actions::<crate::clients::ClientAction>();
        assert!(matches!(
            actions.as_slice(),
            [crate::clients::ClientAction::ReleaseBuffer { buffer }] if *buffer == ul_buf2
        ));
    }

    #[test]
    fn underlay_preserves_state_across_mode_fastset_and_cursor_only_and_resets_on_composited_exit()
    {
        let queue = crate::sync::BufferReleaseQueue::default();
        let make_token = |buffer_id: u32| {
            let buffer = crate::clients::Resolved::new(
                crate::clients::ClientId::from_raw(1),
                crate::protocol_generated::WlBufferId::from(buffer_id),
                crate::state::ObjectId::from(buffer_id as usize),
            );
            (
                buffer,
                crate::sync::BufferReleaseToken::new(
                    buffer,
                    crate::sync::ReleasePoint::None,
                    Vec::new(),
                    queue.clone(),
                ),
            )
        };

        let mut core = OutputPipelineCore::new();
        let mut dispatcher = crate::runner::Dispatcher::default();

        // Establish active Underlay with 2 overlay presents so overlay_buffer_age() == Some(2).
        let (ul_buf, ul_token) = make_token(80);
        let identity = (test_surface_key(1), rect(0, 0, 100, 100));
        assert!(core.begin_render());
        core.begin_scene_plan(42);
        core.set_planned_software_cursor(true);
        let _ = core.snapshot_pending_damage();
        let id1 = core.allocate_submission_id();
        let mut sub1 = test_submission(id1);
        sub1.protected = true;
        core.mark_frame_submitted(SubmittedFrame::Underlay {
            submission: sub1,
            underlay_identity: identity,
            underlay_scanout: Some(ExternalScanoutFb::test_dummy(Some(ul_token))),
            overlay_redraw: Some(test_overlay_redraw(
                1,
                DamageRegion::from_rect(rect(0, 0, 10, 10)),
            )),
            damage_blobs: Vec::new(),
            cursor_slot: Some(0),
            release_tokens: Vec::new(),
        });
        assert!(core.finish_page_flip(id1).is_some());

        assert!(core.begin_render());
        core.begin_scene_plan(43);
        core.set_planned_software_cursor(true);
        let _ = core.snapshot_pending_damage();
        let id2 = core.allocate_submission_id();
        let mut sub2 = test_submission(id2);
        sub2.protected = true;
        core.mark_frame_submitted(SubmittedFrame::Underlay {
            submission: sub2,
            underlay_identity: identity,
            underlay_scanout: None,
            overlay_redraw: Some(test_overlay_redraw(
                0,
                DamageRegion::from_rect(rect(10, 0, 10, 10)),
            )),
            damage_blobs: Vec::new(),
            cursor_slot: Some(0),
            release_tokens: Vec::new(),
        });
        assert!(core.finish_page_flip(id2).is_some());
        assert!(core.is_underlay_active());
        assert_eq!(core.overlay_buffer_age(), Some(2));
        assert!(core.last_presented_has_software_cursor());
        assert_eq!(core.last_scanned_out_protected(), Some(true));
        assert_eq!(core.presented_scene_gen(), Some(43));

        // 1. ModeFastset preserves all underlay + overlay state and pins underlay FB token.
        let id3 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::ModeFastset { submission: test_submission(id3) });
        assert!(core.is_underlay_active_or_in_flight());
        let completed3 = core
            .finish_page_flip(id3)
            .expect("ModeFastset over Underlay must complete");
        assert!(completed3.mode_fastset);
        assert!(queue.is_empty());
        assert!(core.is_underlay_active());
        assert!(core.displayed_external_fb.is_some());
        assert_eq!(core.overlay_displayed_buffer_index(), 0);
        assert_eq!(core.overlay_render_buffer_index(), 1);
        assert_eq!(core.overlay_buffer_age(), Some(2));
        assert_eq!(core.overlay_damage_history().len(), 2);
        assert_eq!(core.displayed_cursor_slot, Some(0));
        assert!(core.last_presented_has_software_cursor());
        assert_eq!(core.last_scanned_out_protected(), Some(true));
        assert_eq!(core.presented_scene_gen(), Some(43));
        assert!(core.primary_fb_valid());

        // 2. CursorOnly preserves all underlay + overlay state and updates cursor slot.
        let (cursor_buf, cursor_token) = make_token(81);
        let id4 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::CursorOnly {
            submission: test_submission(id4),
            cursor_slot: Some(1),
            cursor_release_tokens: vec![cursor_token],
        });
        assert!(core.finish_page_flip(id4).is_some());
        queue.drain_into(&mut dispatcher);
        let actions = dispatcher.test_take_queued_actions::<crate::clients::ClientAction>();
        assert!(matches!(
            actions.as_slice(),
            [crate::clients::ClientAction::ReleaseBuffer { buffer }] if *buffer == cursor_buf
        ));
        assert!(queue.is_empty());
        assert!(core.is_underlay_active());
        assert!(core.displayed_external_fb.is_some());
        assert_eq!(core.displayed_cursor_slot, Some(1));
        assert_eq!(core.overlay_buffer_age(), Some(2));
        assert_eq!(core.overlay_damage_history().len(), 2);
        assert!(core.last_presented_has_software_cursor());
        assert_eq!(core.last_scanned_out_protected(), Some(true));
        assert_eq!(core.presented_scene_gen(), Some(43));
        assert!(core.force_full_redraw());

        // 3. Exit to Composited retires the underlay token and resets overlay state.
        assert!(core.begin_render());
        core.begin_scene_plan(44);
        core.set_planned_software_cursor(false);
        let _ = core.snapshot_pending_damage();
        let id5 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 1,
            damage: DamageRegion::new(),
            submission: test_submission(id5),
            damage_blobs: Vec::new(),
            cursor_slot: Some(1),
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert!(queue.is_empty());
        assert!(core.finish_page_flip(id5).is_some());
        assert!(core.displayed_external_fb.is_none());
        assert!(!core.is_underlay_active());
        assert!(!core.is_underlay_active_or_in_flight());
        assert_eq!(core.overlay_displayed_buffer_index(), 0);
        assert_eq!(core.overlay_render_buffer_index(), 1);
        assert_eq!(core.overlay_buffer_age(), None);
        assert!(core.overlay_damage_history().is_empty());
        assert!(core.overlay_force_full_redraw());
        assert!(!core.last_presented_has_software_cursor());

        queue.drain_into(&mut dispatcher);
        let actions = dispatcher.test_take_queued_actions::<crate::clients::ClientAction>();
        assert!(matches!(
            actions.as_slice(),
            [crate::clients::ClientAction::ReleaseBuffer { buffer }] if *buffer == ul_buf
        ));
    }

    #[test]
    fn underlay_discard_and_render_failure_return_damage_blobs_and_keep_displayed_fb() {
        let queue = crate::sync::BufferReleaseQueue::default();
        let make_token = |buffer_id: u32| {
            let buffer = crate::clients::Resolved::new(
                crate::clients::ClientId::from_raw(1),
                crate::protocol_generated::WlBufferId::from(buffer_id),
                crate::state::ObjectId::from(buffer_id as usize),
            );
            (
                buffer,
                crate::sync::BufferReleaseToken::new(
                    buffer,
                    crate::sync::ReleasePoint::None,
                    Vec::new(),
                    queue.clone(),
                ),
            )
        };

        let mut core = OutputPipelineCore::new();
        core.displayed_cursor_slot = Some(0);
        let identity = (test_surface_key(1), rect(0, 0, 100, 100));

        // 1. Discard of in-flight Underlay with new scanout parks FB, returns blobs, resets overlay state.
        let (ul_buf1, ul_token1) = make_token(90);
        assert!(core.begin_render());
        let id1 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Underlay {
            submission: test_submission(id1),
            underlay_identity: identity,
            underlay_scanout: Some(ExternalScanoutFb::test_dummy(Some(ul_token1))),
            overlay_redraw: Some(test_overlay_redraw(
                1,
                DamageRegion::from_rect(rect(0, 0, 10, 10)),
            )),
            damage_blobs: vec![11, 22],
            cursor_slot: Some(1),
            release_tokens: Vec::new(),
        });
        assert!(core.is_underlay_active_or_in_flight());
        let (_, blobs1) = core.take_in_flight_presentation_feedbacks_for_discard();
        assert_eq!(blobs1, vec![11, 22]);
        assert!(queue.is_empty());
        assert!(core.displayed_external_fb.is_some());
        assert_eq!(core.displayed_cursor_slot, Some(1));
        assert!(!core.is_underlay_active());
        assert!(!core.is_underlay_active_or_in_flight());
        assert!(core.overlay_force_full_redraw());

        // 2. Render failure on overlay-only Underlay keeps displayed_external_fb intact and restores cursor slot.
        assert!(core.begin_render());
        let id2 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Underlay {
            submission: test_submission(id2),
            underlay_identity: identity,
            underlay_scanout: None,
            overlay_redraw: Some(test_overlay_redraw(
                0,
                DamageRegion::from_rect(rect(5, 5, 10, 10)),
            )),
            damage_blobs: vec![33],
            cursor_slot: None,
            release_tokens: Vec::new(),
        });
        assert!(core.displayed_external_fb.is_some());
        assert_eq!(core.displayed_cursor_slot, None);
        assert_eq!(core.retiring_cursor_slot, Some(1));
        core.mark_render_failed();
        assert!(queue.is_empty());
        assert!(core.displayed_external_fb.is_some());
        assert_eq!(core.displayed_cursor_slot, Some(1));
        assert_eq!(core.retiring_cursor_slot, None);
        assert!(core.force_full_redraw());
        assert!(core.overlay_force_full_redraw());
        assert!(!core.is_underlay_active());

        // 3. Quiesce on in-flight Underlay returns damage blobs and parks scanout FB until cleared.
        let (ul_buf2, ul_token2) = make_token(91);
        assert!(core.begin_render());
        let id3 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Underlay {
            submission: test_submission(id3),
            underlay_identity: identity,
            underlay_scanout: Some(ExternalScanoutFb::test_dummy(Some(ul_token2))),
            overlay_redraw: None,
            damage_blobs: vec![44, 55],
            cursor_slot: Some(2),
            release_tokens: Vec::new(),
        });
        let (_, blobs3) = core.quiesce();
        assert_eq!(blobs3, vec![44, 55]);
        assert!(core.displayed_external_fb.is_some());
        assert_eq!(core.displayed_cursor_slot, Some(2));
        assert!(!core.primary_fb_valid());
        assert!(!core.is_underlay_active_or_in_flight());

        // Clearing external FBs releases ul_buf1 (moved to retiring on id3 submit) and ul_buf2.
        core.clear_external_scanout_fbs();
        let mut dispatcher = crate::runner::Dispatcher::default();
        queue.drain_into(&mut dispatcher);
        let actions = dispatcher.test_take_queued_actions::<crate::clients::ClientAction>();
        assert!(actions.iter().any(|a| matches!(
            a,
            crate::clients::ClientAction::ReleaseBuffer { buffer } if *buffer == ul_buf2
        )));
        // ul_buf1 was moved to retiring_external_fb on id3 submit, so clear_external_scanout_fbs releases both.
        assert!(actions.iter().any(|a| matches!(
            a,
            crate::clients::ClientAction::ReleaseBuffer { buffer } if *buffer == ul_buf1
        )));
    }

    #[test]
    fn underlay_overlay_damage_accumulation_and_snapshot_preservation() {
        let output_bounds = rect(0, 0, 200, 100);
        let current = DamageRegion::from_rect(rect(50, 10, 20, 20));
        let mut core = OutputPipelineCore::new();

        // Initially overlay_force_full_redraw is true and overlay_buffer_age is None -> full output.
        assert_eq!(core.overlay_last_underlay(), None);
        assert!(core.overlay_last_scene().is_empty());
        assert!(core.overlay_last_effects().is_empty());
        assert_eq!(
            core.overlay_accumulate_damage_from_age(&current, output_bounds)
                .rects(),
            &[output_bounds]
        );

        let item_state = SceneItemState {
            key: super::super::SceneItemKey::Cursor,
            surface_key: None,
            content_key: super::super::SceneItemContentKey::NamedCursor(
                crate::cursor::CursorImageContentKey { width: 16, height: 16, fingerprint: 7 },
            ),
            bounds: rect(10, 10, 16, 16),
            tex_transform: crate::transform::Mat3::identity(),
            alpha: u8::MAX,
            alpha_multiplier: u32::MAX,
            mask: super::super::SceneItemMask::None,
            color_description_id: 0,
            render_intent: crate::color::RenderIntent::Perceptual,
            representation: crate::color::ColorRepresentation::default(),
            anr_dim: false,
        };
        let effect_state = RecordedEffectState {
            phase: crate::render::FramePhase::Overlay,
            after_texture_count: 1,
            element: crate::render::EffectElement::TransparentCutout {
                clip: crate::state::RootSurfaceClip::new(
                    rect(0, 0, 120, 100),
                    0,
                    crate::config::RoundingPower::DEFAULT,
                ),
                grow_under_border: false,
            },
        };
        let identity1 = (test_surface_key(10), rect(0, 0, 120, 100));

        // 1. First overlay redraw (index 1): render buffer 0 still has age None -> full output.
        assert!(core.begin_render());
        let id1 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Underlay {
            submission: test_submission(id1),
            underlay_identity: identity1,
            underlay_scanout: None,
            overlay_redraw: Some(UnderlayOverlayRedraw {
                buffer_index: 1,
                damage: DamageRegion::from_rect(rect(10, 10, 15, 15)),
                scene: vec![item_state.clone()],
                effects: vec![effect_state.clone()],
            }),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
        });
        assert!(core.finish_page_flip(id1).is_some());
        assert_eq!(core.overlay_last_underlay(), Some(identity1));
        assert_eq!(core.overlay_last_scene().len(), 1);
        assert_eq!(core.overlay_last_effects(), std::slice::from_ref(&effect_state));
        assert_eq!(core.overlay_buffer_age(), None);
        assert_eq!(
            core.overlay_accumulate_damage_from_age(&current, output_bounds)
                .rects(),
            &[output_bounds]
        );

        // 2. Underlay-only 0-GPU flip (overlay_redraw: None) updates underlay identity while
        // preserving overlay_last_scene and overlay_last_effects.
        let identity2 = (test_surface_key(10), rect(0, 0, 120, 100));
        assert!(core.begin_render());
        let id2 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Underlay {
            submission: test_submission(id2),
            underlay_identity: identity2,
            underlay_scanout: None,
            overlay_redraw: None,
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
        });
        assert!(core.finish_page_flip(id2).is_some());
        assert_eq!(core.overlay_last_underlay(), Some(identity2));
        assert_eq!(core.overlay_last_scene().len(), 1);
        assert_eq!(core.overlay_last_scene()[0].bounds, item_state.bounds);
        assert_eq!(core.overlay_last_effects(), std::slice::from_ref(&effect_state));

        // 3. Second overlay redraw (index 0): now render buffer 1 has age == 2 -> unions current + newest 1 entry.
        assert!(core.begin_render());
        let id3 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Underlay {
            submission: test_submission(id3),
            underlay_identity: identity2,
            underlay_scanout: None,
            overlay_redraw: Some(UnderlayOverlayRedraw {
                buffer_index: 0,
                damage: DamageRegion::from_rect(rect(100, 20, 20, 20)),
                scene: Vec::new(),
                effects: Vec::new(),
            }),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
        });
        assert!(core.finish_page_flip(id3).is_some());
        assert!(core.overlay_last_scene().is_empty());
        assert!(core.overlay_last_effects().is_empty());
        assert_eq!(core.overlay_buffer_age(), Some(2));
        let acc_age2 = core.overlay_accumulate_damage_from_age(&current, output_bounds);
        assert!(acc_age2.intersects_rect(rect(50, 10, 20, 20)));
        assert!(acc_age2.intersects_rect(rect(100, 20, 20, 20)));
        assert!(!acc_age2.intersects_rect(rect(10, 10, 15, 15)));
        assert!(!acc_age2.intersects_rect(rect(180, 80, 10, 10)));

        // 4. Age == 1 returns only current_damage clamped to output_bounds (no history union).
        core.rendered_overlay_present_id[core.overlay_render_buffer_index()] =
            Some(core.overlay_present_count);
        assert_eq!(core.overlay_buffer_age(), Some(1));
        let out_of_bounds_current = DamageRegion::from_rect(rect(-10, 10, 30, 20));
        let acc_age1 =
            core.overlay_accumulate_damage_from_age(&out_of_bounds_current, output_bounds);
        assert_eq!(acc_age1.rects(), &[rect(0, 10, 20, 20)]);

        // 5. Stale/future present_id (`None` age) or insufficient history -> full output_bounds.
        core.rendered_overlay_present_id[core.overlay_render_buffer_index()] =
            Some(core.overlay_present_count + 1);
        assert_eq!(core.overlay_buffer_age(), None);
        assert_eq!(
            core.overlay_accumulate_damage_from_age(&current, output_bounds)
                .rects(),
            &[output_bounds]
        );
        core.overlay_damage_history.clear();
        core.rendered_overlay_present_id[core.overlay_render_buffer_index()] =
            core.overlay_present_count.checked_sub(1);
        assert_eq!(core.overlay_buffer_age(), Some(2));
        assert_eq!(
            core.overlay_accumulate_damage_from_age(&current, output_bounds)
                .rects(),
            &[output_bounds]
        );

        // 6. reset_underlay_overlay_state clears scene, effects, and underlay identity.
        core.reset_underlay_overlay_state();
        assert_eq!(core.overlay_last_underlay(), None);
        assert!(core.overlay_last_scene().is_empty());
        assert!(core.overlay_last_effects().is_empty());
    }

    #[test]
    fn displayed_external_fb_id_tracks_displayed_scanout() {
        let mut core = OutputPipelineCore::new();
        assert_eq!(core.displayed_external_fb_id(), None);

        let fb = ExternalScanoutFb::test_dummy(None);
        let expected_id = fb.framebuffer.id();
        let identity = (test_surface_key(1), rect(0, 0, 100, 100));

        assert!(core.begin_render());
        let id1 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Underlay {
            submission: test_submission(id1),
            underlay_identity: identity,
            underlay_scanout: Some(fb),
            overlay_redraw: Some(test_overlay_redraw(
                1,
                DamageRegion::from_rect(rect(0, 0, 10, 10)),
            )),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
        });
        assert_eq!(core.displayed_external_fb_id(), None);
        assert!(core.finish_page_flip(id1).is_some());
        assert_eq!(core.displayed_external_fb_id(), Some(expected_id));

        assert!(core.begin_render());
        let id2 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Underlay {
            submission: test_submission(id2),
            underlay_identity: identity,
            underlay_scanout: None,
            overlay_redraw: Some(test_overlay_redraw(0, DamageRegion::from_rect(rect(0, 0, 5, 5)))),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
        });
        assert_eq!(core.displayed_external_fb_id(), Some(expected_id));
        assert!(core.finish_page_flip(id2).is_some());
        assert_eq!(core.displayed_external_fb_id(), Some(expected_id));

        assert!(core.begin_render());
        let id3 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 1,
            damage: DamageRegion::new(),
            submission: test_submission(id3),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert_eq!(core.displayed_external_fb_id(), None);
        assert!(core.finish_page_flip(id3).is_some());
        assert_eq!(core.displayed_external_fb_id(), None);
    }

    #[test]
    fn overlay_force_full_redraw_survives_in_flight_underlay_flip() {
        let mut core = OutputPipelineCore::new();
        let identity = (test_surface_key(1), rect(0, 0, 100, 100));
        assert!(core.overlay_force_full_redraw());

        // 1. set_force_full_redraw(true) while flip 1 is in flight keeps overlay_force_full_redraw() true.
        assert!(core.begin_render());
        let _ = core.snapshot_pending_damage();
        let id1 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Underlay {
            submission: test_submission(id1),
            underlay_identity: identity,
            underlay_scanout: None,
            overlay_redraw: Some(test_overlay_redraw(
                1,
                DamageRegion::from_rect(rect(0, 0, 10, 10)),
            )),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
        });
        core.set_force_full_redraw(true);
        assert!(core.finish_page_flip(id1).is_some());
        assert!(core.overlay_force_full_redraw());
        assert_eq!(core.overlay_buffer_age(), None);

        // 2. Underlay-only flip (overlay_redraw: None) does not clear overlay_force_full_redraw().
        assert!(core.begin_render());
        let _ = core.snapshot_pending_damage();
        let id2 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Underlay {
            submission: test_submission(id2),
            underlay_identity: identity,
            underlay_scanout: None,
            overlay_redraw: None,
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
        });
        assert!(core.finish_page_flip(id2).is_some());
        assert!(core.overlay_force_full_redraw());

        // 3. set_force_full_redraw(true) between snapshot_pending_damage and mark_frame_submitted survives flip 3.
        assert!(core.begin_render());
        let _ = core.snapshot_pending_damage();
        core.set_force_full_redraw(true);
        let id3 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Underlay {
            submission: test_submission(id3),
            underlay_identity: identity,
            underlay_scanout: None,
            overlay_redraw: Some(test_overlay_redraw(
                0,
                DamageRegion::from_rect(rect(0, 0, 10, 10)),
            )),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
        });
        assert!(core.finish_page_flip(id3).is_some());
        assert!(core.overlay_force_full_redraw());

        // 4. Subsequent overlay redraw flip with no intervening invalidation clears it.
        assert!(core.begin_render());
        let _ = core.snapshot_pending_damage();
        let id4 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Underlay {
            submission: test_submission(id4),
            underlay_identity: identity,
            underlay_scanout: None,
            overlay_redraw: Some(test_overlay_redraw(
                1,
                DamageRegion::from_rect(rect(0, 0, 10, 10)),
            )),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
        });
        assert!(core.finish_page_flip(id4).is_some());
        assert!(!core.overlay_force_full_redraw());
    }

    #[test]
    fn retiring_external_fbs_survives_watchdog_discard_then_resubmit_until_flip_completes() {
        let queue = crate::sync::BufferReleaseQueue::default();
        let make_token = |buffer_id: u32| {
            let buffer = crate::clients::Resolved::new(
                crate::clients::ClientId::from_raw(1),
                crate::protocol_generated::WlBufferId::from(buffer_id),
                crate::state::ObjectId::from(buffer_id as usize),
            );
            (
                buffer,
                crate::sync::BufferReleaseToken::new(
                    buffer,
                    crate::sync::ReleasePoint::None,
                    Vec::new(),
                    queue.clone(),
                ),
            )
        };

        let mut core = OutputPipelineCore::new();
        let mut dispatcher = crate::runner::Dispatcher::default();
        let identity = (test_surface_key(1), rect(0, 0, 100, 100));

        // 1. Frame 1 establishes fb1 as displayed_external_fb.
        let (fb1_buf, fb1_token) = make_token(101);
        assert!(core.begin_render());
        let id1 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Underlay {
            submission: test_submission(id1),
            underlay_identity: identity,
            underlay_scanout: Some(ExternalScanoutFb::test_dummy(Some(fb1_token))),
            overlay_redraw: None,
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
        });
        assert!(core.finish_page_flip(id1).is_some());
        assert!(queue.is_empty());

        // 2. Frame 2 submits fb2 (moves fb1 into retiring_external_fbs), then watchdog discards it.
        //    fb2 is parked in displayed_external_fb and fb1 stays pinned in retiring_external_fbs.
        let (fb2_buf, fb2_token) = make_token(102);
        assert!(core.begin_render());
        let id2 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Underlay {
            submission: test_submission(id2),
            underlay_identity: identity,
            underlay_scanout: Some(ExternalScanoutFb::test_dummy(Some(fb2_token))),
            overlay_redraw: None,
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
        });
        assert_eq!(core.retiring_external_fbs.len(), 1);
        let _ = core.take_in_flight_presentation_feedbacks_for_discard();
        assert!(core.displayed_external_fb.is_some());
        assert_eq!(core.retiring_external_fbs.len(), 1);
        assert!(queue.is_empty());

        // 3. Modeset buffer replacement (restore_buffers_state) must not drop retiring_external_fbs.
        core.restore_buffers_state(0);
        assert_eq!(core.retiring_external_fbs.len(), 1);
        assert!(queue.is_empty());

        // 4. Resubmit Composited moves fb2 into retiring_external_fbs without overwriting fb1.
        assert!(core.begin_render());
        let id3 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 1,
            damage: DamageRegion::new(),
            submission: test_submission(id3),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert!(core.displayed_external_fb.is_none());
        assert_eq!(core.retiring_external_fbs.len(), 2);
        assert!(queue.is_empty());

        // 5. Even if frame 3 is discarded, fb2 is restored and fb1 stays in retiring_external_fbs.
        let _ = core.take_in_flight_presentation_feedbacks_for_discard();
        assert!(core.displayed_external_fb.is_some());
        assert_eq!(core.retiring_external_fbs.len(), 1);
        assert!(queue.is_empty());

        // 6. Resubmit Composited and let the flip complete: both fb1 and fb2 are now released.
        assert!(core.begin_render());
        let id4 = core.allocate_submission_id();
        core.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 1,
            damage: DamageRegion::new(),
            submission: test_submission(id4),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert_eq!(core.retiring_external_fbs.len(), 2);
        assert!(queue.is_empty());

        assert!(core.finish_page_flip(id4).is_some());
        assert!(core.retiring_external_fbs.is_empty());
        assert!(core.displayed_external_fb.is_none());
        queue.drain_into(&mut dispatcher);
        let actions = dispatcher.test_take_queued_actions::<crate::clients::ClientAction>();
        assert_eq!(actions.len(), 2);
        assert!(actions.iter().any(|a| matches!(
            a,
            crate::clients::ClientAction::ReleaseBuffer { buffer } if *buffer == fb1_buf
        )));
        assert!(actions.iter().any(|a| matches!(
            a,
            crate::clients::ClientAction::ReleaseBuffer { buffer } if *buffer == fb2_buf
        )));
    }

    #[test]
    fn direct_scanout_back_to_back_defers_buffer_release_token_until_next_flip_retires_old_fb() {
        let queue = crate::sync::BufferReleaseQueue::default();
        let make_token = |buffer_id: u32| {
            let buffer = crate::clients::Resolved::new(
                crate::clients::ClientId::from_raw(1),
                crate::protocol_generated::WlBufferId::from(buffer_id),
                crate::state::ObjectId::from(buffer_id as usize),
            );
            (
                buffer,
                crate::sync::BufferReleaseToken::new(
                    buffer,
                    crate::sync::ReleasePoint::None,
                    Vec::new(),
                    queue.clone(),
                ),
            )
        };

        let mut core = OutputPipelineCore::default();
        let mut dispatcher = crate::runner::Dispatcher::default();

        // Direct-scanout frame 1: pinned in flight, then displayed after flip 1 completes.
        let (buffer1, token1) = make_token(30);
        core.mark_frame_submitted(SubmittedFrame::DirectScanout {
            submission: test_submission(1),
            scanout: ExternalScanoutFb::test_dummy(Some(token1)),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            cursor_release_tokens: Vec::new(),
        });
        assert!(queue.is_empty());
        assert!(core.finish_page_flip(1).is_some());
        assert!(queue.is_empty());

        // Direct-scanout frame 2: frame 1 moves to retiring_external_fbs while frame 2 is in flight.
        let (buffer2, token2) = make_token(31);
        core.mark_frame_submitted(SubmittedFrame::DirectScanout {
            submission: test_submission(2),
            scanout: ExternalScanoutFb::test_dummy(Some(token2)),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            cursor_release_tokens: Vec::new(),
        });
        assert!(queue.is_empty());

        // Completing flip 2 retires frame 1 (releasing only buffer1), while buffer2 stays displayed.
        assert!(core.finish_page_flip(2).is_some());
        assert!(!queue.is_empty());
        queue.drain_into(&mut dispatcher);
        let actions = dispatcher.test_take_queued_actions::<crate::clients::ClientAction>();
        assert!(matches!(
            actions.as_slice(),
            [crate::clients::ClientAction::ReleaseBuffer { buffer }] if *buffer == buffer1
        ));

        // Teardown via clear_external_scanout_fbs releases the displayed buffer2 token.
        core.clear_external_scanout_fbs();
        assert!(!queue.is_empty());
        queue.drain_into(&mut dispatcher);
        let actions = dispatcher.test_take_queued_actions::<crate::clients::ClientAction>();
        assert!(matches!(
            actions.as_slice(),
            [crate::clients::ClientAction::ReleaseBuffer { buffer }] if *buffer == buffer2
        ));
    }
}
