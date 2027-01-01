use std::{
    collections::{BTreeMap, VecDeque},
    time::Instant,
};

use super::{
    CompletedSubmission, DamageRegion, ExternalScanoutFb, OutputSubmission, RecordedEffectState,
    RectI, RenderBuffer, SceneItemState, SubmissionPresentationFeedback, SubmittedFrame,
    SurfaceKey,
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
    retiring_external_fb: Option<ExternalScanoutFb>,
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
        Self { buffers, core: OutputPipelineCore::new() }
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
    ) -> (Vec<SubmissionPresentationFeedback>, Option<u64>) {
        self.core
            .take_in_flight_presentation_feedbacks_for_discard()
    }

    pub(super) fn reset_after_session_resume(
        &mut self,
    ) -> (Vec<SubmissionPresentationFeedback>, Option<u64>) {
        let (feedbacks, damage_blob) = self.take_in_flight_presentation_feedbacks_for_discard();
        self.mark_render_failed();
        (feedbacks, damage_blob)
    }

    /// Stop new commits, drop in-flight bookkeeping, and keep the next frame full.
    pub(super) fn quiesce(&mut self) -> (Vec<SubmissionPresentationFeedback>, Option<u64>) {
        self.core.quiesce()
    }

    pub(super) fn resume_commits(&mut self) {
        self.core.commits_stopped = false;
    }

    pub(super) fn trim_render_targets(&mut self) {
        for buf in &mut self.buffers {
            buf.target_mut().trim_caches();
        }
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
            retiring_external_fb: None,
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
        }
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
                    self.displayed_external_fb = self.retiring_external_fb.take();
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
            Some(SubmittedFrame::CursorOnly { cursor_slot, .. }) => {
                if self.displayed_cursor_slot.is_none() {
                    self.displayed_cursor_slot =
                        cursor_slot.or_else(|| self.retiring_cursor_slot.take());
                }
            }
            Some(SubmittedFrame::ModeFastset { .. }) => {}
            None => {
                if self.displayed_external_fb.is_none() {
                    self.displayed_external_fb = self.retiring_external_fb.take();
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
        self.waiting_for_flip_since = None;
        self.submitted_damage_through = None;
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
    }

    pub(super) fn force_full_redraw(&self) -> bool {
        self.force_full_redraw_generation > self.completed_full_redraw_generation
    }

    fn set_force_full_redraw(&mut self, force: bool) {
        if force {
            self.force_full_redraw_generation = self
                .force_full_redraw_generation
                .saturating_add(1)
                .max(self.completed_full_redraw_generation.saturating_add(1));
        } else {
            self.completed_full_redraw_generation = self.force_full_redraw_generation;
        }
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
        self.retiring_external_fb = None;
        self.displayed_overlay_fbs.clear();
        self.retiring_overlay_fbs.clear();
        self.last_presented_protected = None;
    }

    fn quiesce(&mut self) -> (Vec<SubmissionPresentationFeedback>, Option<u64>) {
        self.commits_stopped = true;
        self.last_presented_protected = None;
        let (feedbacks, damage_blob) = self.take_in_flight_presentation_feedbacks_for_discard();
        self.mark_render_failed();
        (feedbacks, damage_blob)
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
        self.in_flight_frame = Some(frame);
        self.submitted_damage_through = self.planned_damage_through;
        self.submitted_full_redraw_generation = Some(
            self.planned_full_redraw_generation
                .unwrap_or(self.force_full_redraw_generation),
        );
        self.retiring_external_fb = self.displayed_external_fb.take();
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
                damage_blob,
                cursor_slot,
                release_tokens: _,
                overlay_fbs,
            }) => {
                self.present_count = self.present_count.saturating_add(1);
                self.displayed_buffer_index = buffer_index;
                self.render_buffer_index = if buffer_index == 0 { 1 } else { 0 };
                self.rendered_buffer_present_id[buffer_index] = Some(self.present_count);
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
                self.retire_submitted_pending_damage();
                self.last_presented_protected = Some(submission.protected);
                Some(CompletedSubmission { submission, damage_blob, mode_fastset: false })
            }
            Some(SubmittedFrame::DirectScanout {
                submission,
                scanout,
                cursor_slot,
                cursor_release_tokens: _,
            }) => {
                self.present_count = self.present_count.saturating_add(1);
                self.submitted_full_redraw_generation = None;
                self.planned_full_redraw_generation = None;
                self.set_force_full_redraw(true);
                self.retire_submitted_pending_damage();
                self.last_presented_protected = None;
                self.last_scene = submission.scene.clone();
                self.last_surface_revisions =
                    submission.surface_revisions.iter().copied().collect();
                self.last_effects.clear();
                self.displayed_external_fb = Some(scanout);
                self.displayed_overlay_fbs.clear();
                self.displayed_cursor_slot = cursor_slot;
                self.rendered_buffer_present_id = [None, None];
                self.damage_history.clear();
                Some(CompletedSubmission { submission, damage_blob: None, mode_fastset: false })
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
                    damage_blob: None,
                    mode_fastset: false,
                });
            }
            Some(SubmittedFrame::ModeFastset { submission }) => {
                return Some(CompletedSubmission {
                    submission,
                    damage_blob: None,
                    mode_fastset: true,
                });
            }
            None => None,
        };
        self.retiring_external_fb = None;
        self.retiring_overlay_fbs.clear();
        self.retiring_cursor_slot = None;
        completed_submission
    }

    fn take_in_flight_presentation_feedbacks_for_discard(
        &mut self,
    ) -> (Vec<SubmissionPresentationFeedback>, Option<u64>) {
        self.phase = PipelinePhase::Idle;
        self.waiting_for_flip_since = None;
        self.submitted_full_redraw_generation = None;
        let Some(in_flight) = self.in_flight_frame.take() else {
            if self.displayed_external_fb.is_none() {
                self.displayed_external_fb = self.retiring_external_fb.take();
            }
            if self.displayed_overlay_fbs.is_empty() {
                self.displayed_overlay_fbs = std::mem::take(&mut self.retiring_overlay_fbs);
            }
            if self.displayed_cursor_slot.is_none() {
                self.displayed_cursor_slot = self.retiring_cursor_slot.take();
            }
            return (Vec::new(), None);
        };
        match in_flight {
            SubmittedFrame::Composited {
                submission,
                damage_blob,
                cursor_slot,
                overlay_fbs,
                ..
            } => {
                if self.displayed_external_fb.is_none() {
                    self.displayed_external_fb = self.retiring_external_fb.take();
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
                (submission.presentation_feedbacks, damage_blob)
            }
            SubmittedFrame::DirectScanout { submission, scanout, cursor_slot, .. } => {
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
                (submission.presentation_feedbacks, None)
            }
            SubmittedFrame::CursorOnly { submission, cursor_slot, .. } => {
                if self.displayed_cursor_slot.is_none() {
                    self.displayed_cursor_slot =
                        cursor_slot.or_else(|| self.retiring_cursor_slot.take());
                }
                (submission.presentation_feedbacks, None)
            }
            SubmittedFrame::ModeFastset { submission } => (submission.presentation_feedbacks, None),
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
            damage_blob: None,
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
            damage_blob: None,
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
            damage_blob: None,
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
    fn discard_in_flight_preserves_displayed_cursor_slot_from_in_flight_and_retiring() {
        let mut with_in_flight_slot =
            OutputPipelineCore { displayed_cursor_slot: Some(0), ..Default::default() };
        with_in_flight_slot.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 0,
            damage: DamageRegion::new(),
            submission: test_submission(1),
            damage_blob: Some(99),
            cursor_slot: Some(1),
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert_eq!(with_in_flight_slot.displayed_cursor_slot, None);
        assert_eq!(with_in_flight_slot.retiring_cursor_slot, Some(0));
        let (_, blob) = with_in_flight_slot.take_in_flight_presentation_feedbacks_for_discard();
        assert_eq!(blob, Some(99));
        assert_eq!(with_in_flight_slot.displayed_cursor_slot, Some(1));
        assert_eq!(with_in_flight_slot.phase(), PipelinePhase::Idle);

        let mut with_retiring_slot =
            OutputPipelineCore { displayed_cursor_slot: Some(0), ..Default::default() };
        with_retiring_slot.mark_frame_submitted(SubmittedFrame::Composited {
            buffer_index: 0,
            damage: DamageRegion::new(),
            submission: test_submission(2),
            damage_blob: None,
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
            damage_blob: None,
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
            damage_blob: None,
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
            damage_blob: None,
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
            damage_blob: None,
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
            damage_blob: None,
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
            damage_blob: None,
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
            damage_blob: None,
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
            damage_blob: None,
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
            damage_blob: None,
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
            damage_blob: None,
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
            damage_blob: None,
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
            damage_blob: None,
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
            damage_blob: None,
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
            damage_blob: None,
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
            damage_blob: None,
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
            damage_blob: None,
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
            damage_blob: None,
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
            damage_blob: None,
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
        assert!(completed.damage_blob.is_none());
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
            damage_blob: None,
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
        let (feedbacks, blob) = core.take_in_flight_presentation_feedbacks_for_discard();
        assert!(feedbacks.is_empty());
        assert!(blob.is_none());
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
        let (_, blob) = core.take_in_flight_presentation_feedbacks_for_discard();
        assert!(blob.is_none());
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
            damage_blob: None,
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
            damage_blob: None,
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
        assert!(completed.damage_blob.is_none());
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
        let (_, blob) = core.take_in_flight_presentation_feedbacks_for_discard();
        assert!(blob.is_none());
        assert!(core.displayed_external_fb.is_some());
        assert_eq!(core.displayed_cursor_slot, Some(0));
        assert!(queue.is_empty());
    }
}
