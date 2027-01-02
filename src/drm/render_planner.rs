use crate::{
    region::{DamageRegion, RectI, MAX_DAMAGE_RECTS},
    scene::SceneModel,
    state::{DrmId, OutputId, State},
};

// Output capture and any debug view of a physical output must consume this same
// frame plan, including both participants of a live workspace transition. Items are
// global logical pixels until `scale_scene_items`; `build_frame_plan` and the
// renderers are physical framebuffer pixels. There is no second overlay renderer.
// A session lock replaces that view with the opaque blank and the lock surface.
// Retained closing capture is window-local and is not an output or screencopy path.
pub(super) fn collect_output_render_plan(
    state: &mut State,
    drm_id: DrmId,
    logical_output_id: Option<OutputId>,
    frame_time_msec: u32,
    scene: &SceneModel,
) -> super::OutputRenderPlan {
    let logical_output_id = logical_output_id.expect("missing logical output for DRM render plan");
    let drm_crtc_id = state
        .output_crtc_id(logical_output_id)
        .expect("missing DRM CRTC for logical output");
    let global_bounds = logical_render_bounds(state, logical_output_id)
        .expect("logical output has no layout bounds");
    let output_scale = state
        .outputs
        .try_get(logical_output_id)
        .map(|output| output.render_scale())
        .unwrap_or(crate::state::FractionalScale::ONE);
    if state.session_lock.consume_full_damage(logical_output_id) {
        let drm = state.drm.get_mut(drm_id);
        if let Some(output) = drm.output_mut(drm_crtc_id) {
            output.pipeline.set_force_full_redraw(true);
        }
    }
    if state.session_lock.blank().is_some() {
        return collect_protected_output_render_plan(
            state,
            drm_id,
            drm_crtc_id,
            logical_output_id,
            global_bounds,
            frame_time_msec,
            output_scale,
        );
    }
    let view = state.compose_output_view(scene, logical_output_id, None);
    let (
        mut items,
        mut software_cursor_items,
        mut frame_elements,
        cursor_plane,
        cursor_animation_delay_msec,
    ) = super::collect_render_items_for_output_view(
        state,
        drm_id,
        drm_crtc_id,
        logical_output_id,
        global_bounds,
        frame_time_msec,
        &view,
    );
    super::translate_scene_items(&mut items, -global_bounds.x, -global_bounds.y);
    super::translate_scene_items(&mut software_cursor_items, -global_bounds.x, -global_bounds.y);
    super::translate_recorded_frame_elements(
        &mut frame_elements,
        -global_bounds.x,
        -global_bounds.y,
    );
    super::scale_scene_items(&mut items, output_scale);
    super::scale_scene_items(&mut software_cursor_items, output_scale);
    super::scale_recorded_frame_elements(&mut frame_elements, output_scale);
    let live_workspace_transition = state.output_has_live_workspace_transition(logical_output_id);
    let output_is_hdr_tf = state.outputs.try_get(logical_output_id).is_some_and(|o| {
        o.color_description.transfer_function() == crate::color::TransferFunction::St2084Pq
    });
    let frame = {
        let drm = state.drm.get_mut(drm_id);
        let (underlay_allowed, output_underlay_block_reason, cursor_plane_borrows_underlay_overlay) =
            drm.output(drm_crtc_id)
                .map_or((false, None, false), |output| {
                    let hdr_active = output_is_hdr_tf
                        || output.desired_hdr.is_some()
                        || matches!(output.programmed_hdr, Some(super::ProgrammedHdr::On(_)));
                    let supersample_active = output.gpu_supersample_size.is_some();
                    let underlay_overlay_handle = super::renderer_render_modifiers(
                        drm.renderer.as_ref(),
                        super::DrmFourcc::Argb8888,
                    )
                    .and_then(|mods| output.in_use.underlay_overlay_plane(mods))
                    .map(|p| p.handle);
                    let has_argb8888_overlay_plane = underlay_overlay_handle.is_some();
                    let cursor_plane_borrows_underlay_overlay = underlay_overlay_handle.is_some()
                        && output
                            .in_use
                            .borrowed_cursor_overlay_plane()
                            .map(|p| p.handle)
                            == underlay_overlay_handle;
                    let pending_modeset = output.pending_modeset.is_some();
                    let allowed = super::output_allows_underlay(
                        hdr_active,
                        pending_modeset,
                        false,
                        live_workspace_transition,
                        supersample_active,
                        has_argb8888_overlay_plane,
                    );
                    let reason = if allowed {
                        None
                    } else if pending_modeset {
                        Some("modeset")
                    } else if hdr_active {
                        Some("hdr")
                    } else if supersample_active {
                        Some("supersample")
                    } else if !has_argb8888_overlay_plane {
                        Some("no_overlay_plane")
                    } else if live_workspace_transition {
                        Some("transition")
                    } else {
                        None
                    };
                    (allowed, reason, cursor_plane_borrows_underlay_overlay)
                });
        let mut frame = build_frame_plan(
            drm.output_mut(drm_crtc_id)
                .expect("missing DRM output pipeline for frame plan"),
            items,
            software_cursor_items,
            frame_elements,
            cursor_plane,
            false,
            live_workspace_transition,
            underlay_allowed,
            cursor_plane_borrows_underlay_overlay,
        );
        frame.underlay_fallback_reason = frame
            .underlay_fallback_reason
            .or(output_underlay_block_reason);
        frame
    };
    let captured_frame_callbacks =
        super::take_plan_frame_callbacks(state, logical_output_id, &frame.in_frame_surfaces);
    // The frame scene is already physical, so it must not be matched against the
    // logical layout. This plan is always for `logical_output_id`.
    super::OutputRenderPlan {
        output_id: Some(logical_output_id),
        global_bounds,
        local_origin: (global_bounds.x, global_bounds.y),
        cursor_animation_delay_msec,
        captured_frame_callbacks,
        frame,
    }
}

pub(super) fn build_frame_plan(
    output: &mut super::DrmOutput,
    items: Vec<super::SceneItem>,
    software_cursor_items: Vec<super::SceneItem>,
    frame_elements: Vec<super::RecordedFrameElement>,
    cursor_plane: Option<super::CursorPlaneCandidate>,
    protected: bool,
    live_workspace_transition: bool,
    underlay_allowed: bool,
    cursor_plane_borrows_underlay_overlay: bool,
) -> super::FramePlan {
    build_frame_plan_with_core(
        output.output_bounds(),
        output.crtc_bounds(),
        output.pending_modeset.is_some(),
        output.pipeline.core_mut(),
        items,
        software_cursor_items,
        frame_elements,
        cursor_plane,
        protected,
        live_workspace_transition,
        output.gpu_supersample_size.is_some(),
        underlay_allowed,
        cursor_plane_borrows_underlay_overlay,
    )
}

pub(super) fn build_frame_plan_with_core(
    output_bounds: RectI,
    direct_scanout_bounds: RectI,
    pending_modeset: bool,
    core: &mut super::output_pipeline::OutputPipelineCore,
    items: Vec<super::SceneItem>,
    software_cursor_items: Vec<super::SceneItem>,
    frame_elements: Vec<super::RecordedFrameElement>,
    cursor_plane: Option<super::CursorPlaneCandidate>,
    protected: bool,
    live_workspace_transition: bool,
    gpu_supersample_active: bool,
    underlay_allowed: bool,
    cursor_plane_borrows_underlay_overlay: bool,
) -> super::FramePlan {
    let mut items = items;
    let mut software_cursor_items = software_cursor_items;
    let mut frame_elements = frame_elements;
    super::commit_visible_scene_state(&mut items);
    super::commit_visible_scene_state(&mut software_cursor_items);
    core.set_planned_software_cursor(cursor_plane.is_none() && !software_cursor_items.is_empty());
    incorporate_software_cursor(
        &mut items,
        &mut software_cursor_items,
        &mut frame_elements,
        cursor_plane.is_some(),
    );
    for item in &mut items {
        if item.opaque {
            if item.alpha < u8::MAX || item.alpha_multiplier < u32::MAX {
                item.opaque = false;
                item.opaque_region.clear();
            } else {
                clip_opaque_region_for_mask(&mut item.opaque_region, &item.state.mask);
                item.opaque = !item.opaque_region.is_empty();
            }
        }
    }
    let culled_presentation_feedbacks =
        cull_occluded_elements(output_bounds, &mut items, &mut frame_elements);
    let (scene, in_frame_surfaces, presentation_feedbacks, surface_revisions) =
        super::collect_submission_metadata(&items, &software_cursor_items);
    let current_effects = collect_recorded_effects(&frame_elements);
    let blurs = collect_blur_bounds(&frame_elements, output_bounds);

    // Animation invalidation is snapshotted before buffer-age accumulation so a later
    // queue during this frame stays in the next generation.
    let pending_damage_snapshot = core.snapshot_pending_damage();
    let history_damage = compute_history_damage_with_blurs(
        output_bounds,
        &items,
        core.last_scene(),
        &frame_elements,
        &current_effects,
        core.last_effects(),
        &pending_damage_snapshot,
        core.force_full_redraw(),
        live_workspace_transition,
    );

    let mut render_damage = if history_damage.is_empty()
        && cursor_plane.is_none()
        && !core.has_displayed_cursor_slot()
        && presentation_feedbacks.is_empty()
        && !core.force_full_redraw()
    {
        DamageRegion::new()
    } else {
        let mut render_damage =
            core.accumulate_damage_from_age(history_damage.clone(), output_bounds);
        render_damage.intersect_rect(output_bounds);
        if !presentation_feedbacks.is_empty()
            && cursor_plane.is_none()
            && !scene.is_empty()
            && render_damage.is_empty()
        {
            render_damage.add_rect_capped(output_bounds, MAX_DAMAGE_RECTS);
        }
        expand_render_damage_for_padding_and_blurs(
            &mut render_damage,
            &items,
            &blurs,
            output_bounds,
        );
        render_damage.coalesce_extents(MAX_DAMAGE_RECTS);
        render_damage
    };

    let supersample_damage = if gpu_supersample_active {
        if !render_damage.is_empty() {
            let ss_plan = crate::render::backend::supersample_damage_plan(
                &render_damage,
                (output_bounds.width, output_bounds.height),
                (direct_scanout_bounds.width, direct_scanout_bounds.height),
            );
            render_damage = ss_plan.scene_damage.clone();
            expand_render_damage_for_padding_and_blurs(
                &mut render_damage,
                &items,
                &blurs,
                output_bounds,
            );
            Some(crate::render::SupersampleDamagePlan {
                scene_damage: render_damage.clone(),
                ..ss_plan
            })
        } else {
            Some(crate::render::SupersampleDamagePlan {
                phys_damage: DamageRegion::new(),
                horiz_damage: DamageRegion::new(),
                scene_damage: DamageRegion::new(),
            })
        }
    } else {
        None
    };

    let scanout_blocked = super::direct_scanout_blocked(pending_modeset, protected);
    // Uncropped fullscreen surfaces (`items[0].state.bounds == output_bounds`) scale
    // `SRC` (client buffer dimensions) to `CRTC` (`direct_scanout_bounds`, physical CRTC size).
    let sole_fullscreen = current_effects.is_empty()
        && items.len() == 1
        && items[0].state.bounds == output_bounds
        && !super::scene_item_requires_non_color_compositing(&items[0])
        && items[0].scanout_candidate;
    // A flip still in flight does not change who the candidate is. Clearing it
    // here would send feedback again on every frame.
    let mut scanout_candidate =
        if !scanout_blocked && sole_fullscreen { items[0].state.surface_key } else { None };
    let direct_scanout =
        if let Some(surface_key) = scanout_candidate.filter(|_| !core.is_waiting_for_flip()) {
            let bounds = direct_scanout_bounds;
            let sync = items[0].sync.clone();
            let release_token = items[0].release_token.clone();
            let color = items[0].color.as_deref().copied();
            let buffer_damage = items[0].buffer_damage.clone();
            items[0]
                .scanout_buffer
                .take()
                .map(|buffer| super::PendingDirectScanout {
                    surface_key,
                    bounds,
                    sync,
                    buffer,
                    release_token,
                    color,
                    buffer_damage,
                    fully_opaque_buffer: items[0].fully_opaque_buffer,
                    representation: items[0].state.representation,
                })
        } else {
            None
        };

    // Select and split underlay BEFORE `compute_visible_item_damage`, which overwrites
    // unoccluded `item.damage` to full bounds whenever Primary swapchain is invalidated.
    let mut underlay = None;
    let mut competing_underlay_commit = None;
    let mut underlay_fallback_reason =
        if direct_scanout.is_some() { Some("direct_scanout") } else { None };
    if underlay_allowed && !sole_fullscreen && direct_scanout.is_none() {
        let blur_above_items = compute_blur_above_items(output_bounds, &items, &frame_elements);
        let underlay_feedback_candidate =
            select_underlay_candidate_index(output_bounds, &items, &blur_above_items, core, false)
                .and_then(|idx| items[idx].state.surface_key);
        scanout_candidate = scanout_candidate.or(underlay_feedback_candidate);
        if !core.is_waiting_for_flip() {
            let selected_underlay_idx = select_underlay_candidate_index(
                output_bounds,
                &items,
                &blur_above_items,
                core,
                true,
            );
            if core.is_underlay_active() {
                competing_underlay_commit = select_competing_underlay_commit(
                    output_bounds,
                    &items,
                    &blur_above_items,
                    core,
                    selected_underlay_idx,
                );
            }
            if let Some(underlay_idx) = selected_underlay_idx {
                let surface_key = items[underlay_idx]
                    .state
                    .surface_key
                    .expect("selected underlay candidate must have surface_key");
                let (cutout_clip, grow_under_border) = underlay_cutout_for_item(
                    items[underlay_idx].state.bounds,
                    &items[underlay_idx].state.mask,
                )
                .expect("selected underlay candidate must have valid cutout");
                let extra_underlay_cursor: &[super::SceneItem] =
                    if cursor_plane_borrows_underlay_overlay && cursor_plane.is_some() {
                        &software_cursor_items
                    } else {
                        &[]
                    };
                let overlay = split_scene_for_underlay(
                    output_bounds,
                    &items,
                    &frame_elements,
                    underlay_idx,
                    cutout_clip,
                    grow_under_border,
                    &pending_damage_snapshot,
                    core,
                    extra_underlay_cursor,
                );
                let underlay_state_changed = core
                    .last_scene()
                    .iter()
                    .find(|s| s.surface_key == Some(surface_key))
                    .is_none_or(|prev| {
                        prev.content_key != items[underlay_idx].state.content_key
                            || prev.anr_dim != items[underlay_idx].state.anr_dim
                            || prev.color_description_id
                                != items[underlay_idx].state.color_description_id
                            || prev.render_intent != items[underlay_idx].state.render_intent
                            || prev.representation != items[underlay_idx].state.representation
                    });
                let candidate_committed = !items[underlay_idx].damage.is_empty()
                    || core.last_surface_revision(surface_key)
                        != Some(items[underlay_idx].content_revision);
                let content_changed = candidate_committed
                    || !core.is_underlay_active()
                    || core.overlay_force_full_redraw()
                    || core.overlay_last_underlay()
                        != Some((surface_key, items[underlay_idx].state.bounds))
                    || underlay_state_changed;
                if let Some(buffer) = items[underlay_idx].underlay_buffer.take() {
                    underlay = Some(super::PendingUnderlay {
                        surface_key,
                        bounds: items[underlay_idx].state.bounds,
                        sync: items[underlay_idx].sync.clone(),
                        buffer,
                        release_token: items[underlay_idx].release_token.clone(),
                        color: items[underlay_idx].color.as_deref().copied(),
                        buffer_damage: items[underlay_idx].buffer_damage.clone(),
                        fully_opaque_buffer: items[underlay_idx].fully_opaque_buffer,
                        representation: items[underlay_idx].state.representation,
                        candidate_committed,
                        content_changed,
                        overlay,
                    });
                }
            } else {
                underlay_fallback_reason =
                    diagnose_underlay_rejection(output_bounds, &items, &blur_above_items);
            }
        }
    }

    compute_visible_item_damage(output_bounds, &render_damage, &mut items, &frame_elements);

    super::FramePlan {
        items,
        software_cursor_items,
        frame_elements,
        scene,
        in_frame_surfaces,
        surface_revisions,
        presentation_feedbacks,
        culled_presentation_feedbacks,
        damage: render_damage,
        supersample_damage,
        history_damage,
        effects: current_effects,
        direct_scanout,
        underlay,
        competing_underlay_commit,
        underlay_fallback_reason,
        scanout_candidate,
        cursor_plane,
        preserve_contents: crate::ENABLE_DAMAGE
            && core.preserve_render_buffer_contents()
            && !core.force_full_redraw(),
        protected,
        live_workspace_transition,
    }
}

/// A software cursor is both a scene item and the last overlay texture. A live
/// hardware cursor keeps those items out of the recipe so the cursor is not drawn twice.
pub(super) fn incorporate_software_cursor(
    items: &mut Vec<super::SceneItem>,
    software_cursor_items: &mut Vec<super::SceneItem>,
    frame_elements: &mut Vec<super::RecordedFrameElement>,
    cursor_plane_active: bool,
) {
    if cursor_plane_active {
        return;
    }
    let first_index = items.len();
    let count = software_cursor_items.len();
    frame_elements.extend((0..count).map(|offset| super::RecordedFrameElement::Texture {
        phase: crate::render::FramePhase::Overlay,
        item_index: first_index + offset,
    }));
    items.append(software_cursor_items);
}

/// Physical-pixel AA safety margin added to `clip.corner_radius` when subtracting
/// rounded corners from an item's `opaque_region` (`W2-D5`).
const ROUNDED_OCCLUSION_AA_MARGIN_PX: i32 = 1;

/// Conservative post-scale clipping of `opaque_region` against a rounded `SceneItemMask`.
/// Never over-approximates (never calls `coalesce_extents`).
pub(super) fn clip_opaque_region_for_mask(
    opaque_region: &mut DamageRegion,
    mask: &super::SceneItemMask,
) {
    match mask {
        super::SceneItemMask::None => {}
        super::SceneItemMask::FrameRing { .. } => {
            opaque_region.clear();
        }
        super::SceneItemMask::RoundedClip { clip }
        | super::SceneItemMask::RoundedClipUnderBorder { clip }
        | super::SceneItemMask::CornerRoundedClip { clip } => {
            opaque_region.intersect_rect(clip.outer_rect);
            if opaque_region.is_empty() || clip.corner_radius <= 0 {
                return;
            }
            let outer = clip.outer_rect;
            let side = clip
                .corner_radius
                .saturating_add(ROUNDED_OCCLUSION_AA_MARGIN_PX);
            let cw = side.min(outer.width);
            let ch = side.min(outer.height);
            if cw <= 0 || ch <= 0 {
                return;
            }
            let right_x = outer.x2().saturating_sub(cw);
            let bottom_y = outer.y2().saturating_sub(ch);
            for corner in [
                RectI::new(outer.x, outer.y, cw, ch),
                RectI::new(right_x, outer.y, cw, ch),
                RectI::new(outer.x, bottom_y, cw, ch),
                RectI::new(right_x, bottom_y, cw, ch),
            ] {
                if let Some(rect) = corner {
                    opaque_region.subtract_rect(rect);
                }
            }
            // Cap rect count strictly by under-approximating (dropping excess rects),
            // never by coalescing extents!
            if opaque_region.rects().len() > MAX_DAMAGE_RECTS {
                let kept: Vec<RectI> = opaque_region
                    .rects()
                    .iter()
                    .take(MAX_DAMAGE_RECTS)
                    .copied()
                    .collect();
                opaque_region.clear();
                for rect in kept {
                    opaque_region.add_rect(rect);
                }
            }
        }
    }
}

pub(super) fn cull_occluded_elements(
    output_bounds: RectI,
    items: &mut Vec<super::SceneItem>,
    frame_elements: &mut Vec<super::RecordedFrameElement>,
) -> Vec<super::SubmissionPresentationFeedback> {
    let mut keep_element = vec![false; frame_elements.len()];
    let mut keep_item = vec![false; items.len()];
    let mut occluded = DamageRegion::new();

    for (idx, element) in frame_elements.iter().enumerate().rev() {
        match element {
            super::RecordedFrameElement::Texture { item_index, .. } => {
                let item = &items[*item_index];
                let mut visible = DamageRegion::from_rect(item.state.bounds);
                visible.intersect_rect(output_bounds);
                visible.subtract_region(&occluded);
                if !visible.is_empty() {
                    keep_element[idx] = true;
                    keep_item[*item_index] = true;
                    if item.opaque {
                        occluded.add_region(&item.opaque_region);
                    }
                }
            }
            super::RecordedFrameElement::Effect { element, .. } => {
                if let Some((effect_rect, padded_rect)) = blur_padded_bounds(element, output_bounds)
                {
                    let mut visible = DamageRegion::from_rect(effect_rect);
                    visible.subtract_region(&occluded);
                    if !visible.is_empty() {
                        keep_element[idx] = true;
                        occluded.subtract_rect(padded_rect);
                    }
                } else if let Some(rect) = effect_damage_bounds(element) {
                    let mut visible = DamageRegion::from_rect(rect);
                    visible.intersect_rect(output_bounds);
                    visible.subtract_region(&occluded);
                    if !visible.is_empty() {
                        keep_element[idx] = true;
                    }
                }
            }
        }
    }

    let mut culled_feedbacks = Vec::new();
    for (i, item) in items.iter().enumerate() {
        if !keep_item[i] {
            culled_feedbacks.extend(item.presentation_feedbacks.iter().copied().map(|fb| {
                super::SubmissionPresentationFeedback {
                    feedback: fb.feedback,
                    version: fb.version,
                    surface: item.state.surface_key,
                }
            }));
        }
    }

    let mut index_map = vec![None; items.len()];
    let mut kept_items = Vec::with_capacity(items.len());
    for (i, item) in items.drain(..).enumerate() {
        if keep_item[i] {
            index_map[i] = Some(kept_items.len());
            kept_items.push(item);
        }
    }
    *items = kept_items;

    let mut idx = 0usize;
    frame_elements.retain_mut(|element| {
        let keep = keep_element[idx];
        idx += 1;
        if keep {
            if let super::RecordedFrameElement::Texture { item_index, .. } = element {
                *item_index =
                    index_map[*item_index].expect("kept texture element references kept item");
            }
        }
        keep
    });

    culled_feedbacks
}

fn collect_protected_output_render_plan(
    state: &mut State,
    drm_id: DrmId,
    drm_crtc_id: u32,
    logical_output_id: OutputId,
    global_bounds: RectI,
    frame_time_msec: u32,
    output_scale: crate::state::FractionalScale,
) -> super::OutputRenderPlan {
    let (mut items, mut frame_elements) = super::collect_protected_scene(
        state,
        drm_id,
        drm_crtc_id,
        logical_output_id,
        global_bounds,
    );
    let (mut software_cursor_items, cursor_plane, cursor_animation_delay_msec) =
        if super::seat0_lock_cursor_allowed(state, logical_output_id) {
            super::collect_seat0_lock_cursor(
                state,
                drm_id,
                drm_crtc_id,
                logical_output_id,
                global_bounds,
                frame_time_msec,
                output_scale,
            )
        } else {
            (Vec::new(), None, None)
        };
    super::translate_scene_items(&mut items, -global_bounds.x, -global_bounds.y);
    super::translate_scene_items(&mut software_cursor_items, -global_bounds.x, -global_bounds.y);
    super::translate_recorded_frame_elements(
        &mut frame_elements,
        -global_bounds.x,
        -global_bounds.y,
    );
    super::scale_scene_items(&mut items, output_scale);
    super::scale_scene_items(&mut software_cursor_items, output_scale);
    super::scale_recorded_frame_elements(&mut frame_elements, output_scale);
    let frame = {
        let drm = state.drm.get_mut(drm_id);
        build_frame_plan(
            drm.output_mut(drm_crtc_id)
                .expect("missing DRM output pipeline for frame plan"),
            items,
            software_cursor_items,
            frame_elements,
            cursor_plane,
            true,
            false,
            false,
            false,
        )
    };
    let captured_frame_callbacks =
        super::take_plan_frame_callbacks(state, logical_output_id, &frame.in_frame_surfaces);
    super::OutputRenderPlan {
        output_id: Some(logical_output_id),
        global_bounds,
        local_origin: (global_bounds.x, global_bounds.y),
        cursor_animation_delay_msec,
        captured_frame_callbacks,
        frame,
    }
}

/// Global logical rect used to translate the scene onto this output.
///
/// `State::output_bounds` skips a disabled output. The output's own logical size is
/// still the right rect. `DrmOutput::output_bounds` is the physical framebuffer and
/// is not a substitute: at scale 2 that would treat a 3840×2160 buffer as the layout.
fn logical_render_bounds(state: &State, output_id: OutputId) -> Option<RectI> {
    state.output_bounds(output_id).or_else(|| {
        state
            .outputs
            .try_get(output_id)
            .and_then(|output| output.logical_bounds())
    })
}

fn output_overlap_area(scene: &[super::SceneItemState], output_rect: crate::region::RectI) -> i64 {
    scene
        .iter()
        .map(|item| {
            let x1 = item.bounds.x.max(output_rect.x);
            let y1 = item.bounds.y.max(output_rect.y);
            let x2 = item.bounds.x2().min(output_rect.x2());
            let y2 = item.bounds.y2().min(output_rect.y2());
            let width = (x2 - x1).max(0) as i64;
            let height = (y2 - y1).max(0) as i64;
            width * height
        })
        .sum()
}

/// Pick an output from global logical scene bounds. Do not pass a frame plan after
/// `scale_scene_items`: those bounds are physical and output-local.
pub(super) fn select_presentation_output_for_scene(
    state: &State,
    drm_id: DrmId,
    scene: &[super::SceneItemState],
) -> Option<OutputId> {
    let backend = crate::state::BackendOutputRef::new(drm_id);
    let layout = state.output_layout();
    let output_ids = state.output_ids_for_backend(backend);
    let preferred_output = state.active_output_id().filter(|output_id| {
        layout
            .entry(*output_id)
            .is_some_and(|entry| entry.backend == Some(backend))
    });
    let mut best = None;
    let mut best_area = -1i64;
    for output_id in output_ids {
        let Some(output_rect) = layout.bounds(output_id) else {
            continue;
        };
        let area = output_overlap_area(scene, output_rect);
        let choose = if area > best_area {
            true
        } else if area == best_area {
            let best_is_preferred = best == preferred_output;
            let current_is_preferred = Some(output_id) == preferred_output;
            if current_is_preferred != best_is_preferred {
                current_is_preferred
            } else {
                best.is_none_or(|best_output| output_id < best_output)
            }
        } else {
            false
        };
        if choose {
            best_area = area;
            best = Some(output_id);
        }
    }
    best.or(preferred_output)
}

fn scene_order(scene: &[super::SceneItemState]) -> Vec<super::SceneItemKey> {
    scene.iter().map(|item| item.key).collect()
}

fn collect_recorded_effects(
    frame_elements: &[super::RecordedFrameElement],
) -> Vec<super::RecordedEffectState> {
    let mut effects = Vec::new();
    let mut texture_count = 0usize;
    for element in frame_elements {
        match element {
            super::RecordedFrameElement::Texture { .. } => {
                texture_count += 1;
            }
            super::RecordedFrameElement::Effect { phase, element } => {
                effects.push(super::RecordedEffectState {
                    phase: *phase,
                    after_texture_count: texture_count,
                    element: element.clone(),
                });
            }
        }
    }
    effects
}

pub(super) fn effect_damage_bounds(element: &crate::render::EffectElement) -> Option<RectI> {
    match element {
        crate::render::EffectElement::WindowBorder { ring, .. } => Some(ring.outer.outer_rect),
        crate::render::EffectElement::WindowShadow { clip, style, .. } => {
            crate::render::shadow_geometry(*clip, *style).map(|geometry| geometry.bounds)
        }
        crate::render::EffectElement::DimOverlay { clip, .. }
        | crate::render::EffectElement::TransparentCutout { clip, .. } => Some(clip.outer_rect),
        crate::render::EffectElement::WindowBlurBackdrop { ring, .. } => {
            Some(ring.outer.outer_rect)
        }
        crate::render::EffectElement::SurfaceBlurBackdrop { region, .. } => Some(region.bounds),
    }
}

fn blur_padded_bounds(
    element: &crate::render::EffectElement,
    output_bounds: RectI,
) -> Option<(RectI, RectI)> {
    let (raw_rect, style) = match element {
        crate::render::EffectElement::WindowBlurBackdrop { ring, style, .. } => {
            (ring.outer.outer_rect, style)
        }
        crate::render::EffectElement::SurfaceBlurBackdrop { region, style, .. } => {
            (region.bounds, style)
        }
        crate::render::EffectElement::WindowBorder { .. }
        | crate::render::EffectElement::WindowShadow { .. }
        | crate::render::EffectElement::DimOverlay { .. }
        | crate::render::EffectElement::TransparentCutout { .. } => return None,
    };
    let output_effect_rect = raw_rect.intersection(output_bounds)?;
    let padded_rect =
        crate::render::padded_blur_rect(raw_rect, *style)?.intersection(output_bounds)?;
    Some((output_effect_rect, padded_rect))
}

#[derive(Clone, Copy, Debug)]
struct BlurBounds {
    effect_rect: RectI,
    padded_rect: RectI,
}

fn collect_blur_bounds(
    frame_elements: &[super::RecordedFrameElement],
    output_bounds: RectI,
) -> Vec<BlurBounds> {
    frame_elements
        .iter()
        .filter_map(|element| match element {
            super::RecordedFrameElement::Effect { element, .. } => {
                blur_padded_bounds(element, output_bounds)
                    .map(|(effect_rect, padded_rect)| BlurBounds { effect_rect, padded_rect })
            }
            super::RecordedFrameElement::Texture { .. } => None,
        })
        .collect()
}

fn split_effect_change_damage(
    current: &[super::RecordedEffectState],
    previous: &[super::RecordedEffectState],
) -> (DamageRegion, Vec<bool>) {
    let mut removed_damage = DamageRegion::new();
    let mut changed_current = vec![false; current.len()];
    if current == previous {
        return (removed_damage, changed_current);
    }
    let mut matched = vec![false; previous.len()];
    for (cur_idx, current_effect) in current.iter().enumerate() {
        if let Some(prev_idx) =
            previous
                .iter()
                .enumerate()
                .position(|(prev_idx, previous_effect)| {
                    !matched[prev_idx] && previous_effect == current_effect
                })
        {
            matched[prev_idx] = true;
        } else {
            changed_current[cur_idx] = true;
        }
    }
    for (index, previous_effect) in previous.iter().enumerate() {
        if !matched[index] {
            if let Some(bounds) = effect_damage_bounds(&previous_effect.element) {
                removed_damage.add_rect_capped(bounds, MAX_DAMAGE_RECTS);
            }
        }
    }
    (removed_damage, changed_current)
}

#[cfg(test)]
fn effect_change_damage(
    current: &[super::RecordedEffectState],
    previous: &[super::RecordedEffectState],
) -> DamageRegion {
    let mut damage = DamageRegion::new();
    if current == previous {
        return damage;
    }
    let mut matched = vec![false; previous.len()];
    for current_effect in current {
        if let Some(index) = previous
            .iter()
            .enumerate()
            .position(|(index, previous_effect)| {
                !matched[index] && previous_effect == current_effect
            })
        {
            matched[index] = true;
        } else if let Some(bounds) = effect_damage_bounds(&current_effect.element) {
            damage.add_rect_capped(bounds, MAX_DAMAGE_RECTS);
        }
    }
    for (index, previous_effect) in previous.iter().enumerate() {
        if !matched[index] {
            if let Some(bounds) = effect_damage_bounds(&previous_effect.element) {
                damage.add_rect_capped(bounds, MAX_DAMAGE_RECTS);
            }
        }
    }
    damage
}

fn expand_sample_padding_for(
    source: &DamageRegion,
    items: &[super::SceneItem],
    output_bounds: RectI,
) -> DamageRegion {
    let mut padded = DamageRegion::new();
    for item in items {
        if item.sample_damage_padding <= 0 {
            continue;
        }
        let mut hit = source.clone();
        hit.intersect_rect(item.state.bounds);
        if hit.is_empty() {
            continue;
        }
        hit.expand(item.sample_damage_padding);
        hit.intersect_rect(item.state.bounds);
        hit.intersect_rect(output_bounds);
        padded.add_region_capped(&hit, MAX_DAMAGE_RECTS);
    }
    padded
}

fn content_key_change_requires_full_damage(
    current: &super::SceneItem,
    previous: &super::SceneItemState,
) -> bool {
    if current.state.content_key == previous.content_key {
        return false;
    }
    if matches!(current.state.key, super::SceneItemKey::Surface(_))
        && matches!(
            (&current.state.content_key, &previous.content_key),
            (super::SceneItemContentKey::Buffer(_), super::SceneItemContentKey::Buffer(_))
        )
        && !current.damage.is_empty()
    {
        return false;
    }
    true
}

fn compute_history_damage_with_blurs(
    output_bounds: RectI,
    items: &[super::SceneItem],
    last_scene: &[super::SceneItemState],
    frame_elements: &[super::RecordedFrameElement],
    current_effects: &[super::RecordedEffectState],
    last_effects: &[super::RecordedEffectState],
    pending_damage: &DamageRegion,
    force_full_redraw: bool,
    live_workspace_transition: bool,
) -> DamageRegion {
    let current_order: Vec<_> = items.iter().map(|item| item.state.key).collect();
    let previous_order = scene_order(last_scene);
    if !crate::ENABLE_DAMAGE
        || force_full_redraw
        || live_workspace_transition
        || current_order != previous_order
        || items.len() != last_scene.len()
    {
        return DamageRegion::from_rect(output_bounds);
    }

    let mut item_damages = Vec::with_capacity(items.len());
    for (current, previous) in items.iter().zip(last_scene.iter()) {
        if current.state.key != previous.key {
            return DamageRegion::from_rect(output_bounds);
        }
        if current.state.bounds != previous.bounds
            || content_key_change_requires_full_damage(current, previous)
            || current.state.tex_transform != previous.tex_transform
            || current.state.alpha != previous.alpha
            || current.state.alpha_multiplier != previous.alpha_multiplier
            || current.state.mask != previous.mask
            || current.state.color_description_id != previous.color_description_id
            || current.state.render_intent != previous.render_intent
            || current.state.representation != previous.representation
            || current.state.anr_dim != previous.anr_dim
        {
            let mut dmg = DamageRegion::new();
            dmg.add_rect_capped(previous.bounds, MAX_DAMAGE_RECTS);
            dmg.add_rect_capped(current.state.bounds, MAX_DAMAGE_RECTS);
            item_damages.push(dmg);
        } else {
            item_damages.push(current.damage.clone());
        }
    }

    let (removed_effect_damage, changed_current_effect) =
        split_effect_change_damage(current_effects, last_effects);
    let mut damage_below = DamageRegion::new();
    damage_below.add_region_capped(pending_damage, MAX_DAMAGE_RECTS);
    damage_below.add_region_capped(&removed_effect_damage, MAX_DAMAGE_RECTS);
    damage_below.intersect_rect(output_bounds);

    let mut eff_idx = 0usize;
    for element in frame_elements {
        match element {
            super::RecordedFrameElement::Texture { item_index, .. } => {
                if !item_damages[*item_index].is_empty() {
                    damage_below.add_region_capped(&item_damages[*item_index], MAX_DAMAGE_RECTS);
                }
                let item = &items[*item_index];
                if item.sample_damage_padding > 0 && !damage_below.is_empty() {
                    let mut hit = damage_below.clone();
                    hit.intersect_rect(item.state.bounds);
                    if !hit.is_empty() {
                        hit.expand(item.sample_damage_padding);
                        hit.intersect_rect(item.state.bounds);
                        hit.intersect_rect(output_bounds);
                        damage_below.add_region_capped(&hit, MAX_DAMAGE_RECTS);
                    }
                }
            }
            super::RecordedFrameElement::Effect { element, .. } => {
                let idx = eff_idx;
                eff_idx += 1;
                if let Some((effect_rect, padded_rect)) = blur_padded_bounds(element, output_bounds)
                {
                    if damage_below.intersects_rect(padded_rect) {
                        damage_below.add_rect_capped(effect_rect, MAX_DAMAGE_RECTS);
                    }
                }
                if changed_current_effect[idx] {
                    if let Some(bounds) = effect_damage_bounds(element) {
                        damage_below.add_rect_capped(bounds, MAX_DAMAGE_RECTS);
                    }
                }
            }
        }
    }

    damage_below.intersect_rect(output_bounds);
    damage_below.coalesce_extents(MAX_DAMAGE_RECTS);
    damage_below
}

/// Expands `region` once for `sample_damage_padding`, then iterates blur activation to a
/// fixed point without ever re-padding already-padded regions (0 extra iterations when no
/// blur is hit, and at most `blurs.len() + 1` iterations overall).
/// Each hit blur (intersecting `effect_rect`) adds its `padded_rect` to `region`.
fn expand_render_damage_for_padding_and_blurs(
    region: &mut DamageRegion,
    items: &[super::SceneItem],
    blurs: &[BlurBounds],
    output_bounds: RectI,
) {
    if region.is_empty() {
        return;
    }
    let initial_pad = expand_sample_padding_for(region, items, output_bounds);
    region.add_region_capped(&initial_pad, MAX_DAMAGE_RECTS);
    if blurs.is_empty() {
        region.coalesce_extents(MAX_DAMAGE_RECTS);
        return;
    }
    let mut active = vec![false; blurs.len()];
    loop {
        let mut added = DamageRegion::new();
        for (index, blur) in blurs.iter().enumerate() {
            if active[index] || !region.intersects_rect(blur.effect_rect) {
                continue;
            }
            active[index] = true;
            added.add_rect_capped(blur.padded_rect, MAX_DAMAGE_RECTS);
        }
        if added.is_empty() {
            break;
        }
        region.add_region_capped(&added, MAX_DAMAGE_RECTS);
        let newly_padded = expand_sample_padding_for(&added, items, output_bounds);
        region.add_region_capped(&newly_padded, MAX_DAMAGE_RECTS);
    }
    region.intersect_rect(output_bounds);
    region.coalesce_extents(MAX_DAMAGE_RECTS);
}

#[cfg(test)]
pub(super) fn scene_change_damage(
    output_bounds: RectI,
    items: &[super::SceneItem],
    last_scene: &[super::SceneItemState],
    current_effects: &[super::RecordedEffectState],
    last_effects: &[super::RecordedEffectState],
    force_full_redraw: bool,
) -> DamageRegion {
    let mut base_damage = DamageRegion::new();
    let current_order: Vec<_> = items.iter().map(|item| item.state.key).collect();
    let previous_order = scene_order(last_scene);
    if !crate::ENABLE_DAMAGE
        || force_full_redraw
        || current_order != previous_order
        || items.len() != last_scene.len()
    {
        base_damage.add_rect_capped(output_bounds, MAX_DAMAGE_RECTS);
        return base_damage;
    }
    for (current, previous) in items.iter().zip(last_scene.iter()) {
        if current.state.key != previous.key {
            base_damage.add_rect_capped(output_bounds, MAX_DAMAGE_RECTS);
            break;
        }
        if current.state.bounds != previous.bounds
            || content_key_change_requires_full_damage(current, previous)
            || current.state.tex_transform != previous.tex_transform
            || current.state.alpha != previous.alpha
            || current.state.alpha_multiplier != previous.alpha_multiplier
            || current.state.mask != previous.mask
            || current.state.color_description_id != previous.color_description_id
            || current.state.render_intent != previous.render_intent
            || current.state.representation != previous.representation
            || current.state.anr_dim != previous.anr_dim
        {
            base_damage.add_rect_capped(previous.bounds, MAX_DAMAGE_RECTS);
            base_damage.add_rect_capped(current.state.bounds, MAX_DAMAGE_RECTS);
        } else {
            base_damage.add_region_capped(&current.damage, MAX_DAMAGE_RECTS);
        }
    }
    base_damage
        .add_region_capped(&effect_change_damage(current_effects, last_effects), MAX_DAMAGE_RECTS);
    base_damage.coalesce_extents(MAX_DAMAGE_RECTS);
    base_damage
}

#[cfg(test)]
pub(super) fn damage_live_workspace_transition(
    damage: &mut DamageRegion,
    live: bool,
    output_bounds: RectI,
) {
    if live {
        damage.add_rect_capped(output_bounds, MAX_DAMAGE_RECTS);
    }
}

fn compute_visible_item_damage(
    output_bounds: RectI,
    render_damage: &DamageRegion,
    items: &mut [super::SceneItem],
    frame_elements: &[super::RecordedFrameElement],
) {
    let mut occluded = DamageRegion::new();
    for element in frame_elements.iter().rev() {
        match element {
            super::RecordedFrameElement::Texture { item_index, .. } => {
                let item = &mut items[*item_index];
                if !render_damage.intersects_rect(item.state.bounds) {
                    item.damage = DamageRegion::new();
                } else {
                    let mut visible_damage = render_damage.clone();
                    visible_damage.intersect_rect(item.state.bounds);
                    visible_damage.subtract_region(&occluded);
                    visible_damage.coalesce_extents(MAX_DAMAGE_RECTS);
                    item.damage = visible_damage;
                }
                if item.opaque {
                    occluded.add_region(&item.opaque_region);
                }
            }
            super::RecordedFrameElement::Effect { element, .. } => {
                if let Some((effect_rect, padded_rect)) = blur_padded_bounds(element, output_bounds)
                {
                    if render_damage.intersects_rect(effect_rect) {
                        occluded.subtract_rect(padded_rect);
                    }
                }
            }
        }
    }
}

pub(super) fn underlay_cutout_for_item(
    bounds: RectI,
    mask: &super::SceneItemMask,
) -> Option<(crate::state::RootSurfaceClip, bool)> {
    match mask {
        super::SceneItemMask::None => Some((
            crate::state::RootSurfaceClip::new(bounds, 0, crate::config::RoundingPower::DEFAULT),
            false,
        )),
        super::SceneItemMask::RoundedClip { clip } => {
            super::overlay_alloc::rect_contains_rect(bounds, clip.outer_rect)
                .then_some((*clip, false))
        }
        super::SceneItemMask::RoundedClipUnderBorder { clip } => {
            super::overlay_alloc::rect_contains_rect(bounds, clip.outer_rect)
                .then_some((*clip, true))
        }
        super::SceneItemMask::CornerRoundedClip { clip } => {
            (bounds == clip.outer_rect).then_some((*clip, false))
        }
        super::SceneItemMask::FrameRing { .. } => None,
    }
}

/// For each `item_index` in `0..items.len()`, returns whether any blur effect
/// strictly *above* that item in `frame_elements` (`blur_elem_idx > item_elem_idx`)
/// has a padded blur rect intersecting `items[item_index].state.bounds`.
///
/// Blur effects *behind* the candidate (such as the window's own `WindowBlurBackdrop`
/// in `FramePhase::UnderWindow`) only sample the backdrop behind the window and render
/// identically on the upper `ARGB8888` overlay plane before `TransparentCutout`.
fn compute_blur_above_items(
    output_bounds: RectI,
    items: &[super::SceneItem],
    frame_elements: &[super::RecordedFrameElement],
) -> Vec<bool> {
    let mut blocked = vec![false; items.len()];
    let mut padded_blurs_above: Vec<RectI> = Vec::new();
    for element in frame_elements.iter().rev() {
        match element {
            super::RecordedFrameElement::Effect { element, .. } => {
                if let Some((_, padded)) = blur_padded_bounds(element, output_bounds) {
                    padded_blurs_above.push(padded);
                }
            }
            super::RecordedFrameElement::Texture { item_index, .. } => {
                if let Some(item) = items.get(*item_index) {
                    if padded_blurs_above
                        .iter()
                        .any(|padded| padded.intersects(item.state.bounds))
                    {
                        blocked[*item_index] = true;
                    }
                }
            }
        }
    }
    blocked
}

fn eligible_underlay_candidates<'a>(
    output_bounds: RectI,
    items: &'a [super::SceneItem],
    blur_above_items: &'a [bool],
    core: &'a super::output_pipeline::OutputPipelineCore,
    require_buffer: bool,
) -> impl Iterator<Item = (usize, super::SurfaceKey, i64, bool)> + 'a {
    let out_area = (output_bounds.width as i64).saturating_mul(output_bounds.height as i64);
    items
        .iter()
        .enumerate()
        .take_while(move |_| out_area > 0)
        .filter_map(move |(idx, item)| {
            let surface_key = item.state.surface_key?;
            if !item.underlay_candidate || (require_buffer && item.underlay_buffer.is_none()) {
                return None;
            }
            if !super::overlay_alloc::rect_contains_rect(output_bounds, item.state.bounds) {
                return None;
            }
            let area =
                (item.state.bounds.width as i64).saturating_mul(item.state.bounds.height as i64);
            if area.saturating_mul(4) < out_area {
                return None;
            }
            underlay_cutout_for_item(item.state.bounds, &item.state.mask)?;
            if blur_above_items.get(idx).copied().unwrap_or(false) {
                return None;
            }
            let actively_updating = !item.damage.is_empty()
                || core.last_surface_revision(surface_key) != Some(item.content_revision);
            Some((idx, surface_key, area, actively_updating))
        })
}

pub(super) fn select_underlay_candidate_index(
    output_bounds: RectI,
    items: &[super::SceneItem],
    blur_above_items: &[bool],
    core: &super::output_pipeline::OutputPipelineCore,
    require_buffer: bool,
) -> Option<usize> {
    let underlay_active = core.is_underlay_active();
    let active_underlay_key = underlay_active
        .then(|| core.overlay_last_underlay().map(|(key, _)| key))
        .flatten();
    let preempt_surface = core.underlay_preempt_surface();

    eligible_underlay_candidates(output_bounds, items, blur_above_items, core, require_buffer)
        .max_by_key(|&(idx, surface_key, area, actively_updating)| {
            let is_current_underlay = active_underlay_key == Some(surface_key);
            if underlay_active {
                (
                    preempt_surface == Some(surface_key),
                    is_current_underlay,
                    actively_updating,
                    area,
                    idx,
                )
            } else if require_buffer {
                (false, false, actively_updating, area, idx)
            } else {
                (false, false, false, area, idx)
            }
        })
        .map(|(idx, ..)| idx)
}

fn select_competing_underlay_commit(
    output_bounds: RectI,
    items: &[super::SceneItem],
    blur_above_items: &[bool],
    core: &super::output_pipeline::OutputPipelineCore,
    selected_underlay_idx: Option<usize>,
) -> Option<super::SurfaceKey> {
    if !core.is_underlay_active() {
        return None;
    }
    let active_underlay_key = core.overlay_last_underlay().map(|(key, _)| key);
    eligible_underlay_candidates(output_bounds, items, blur_above_items, core, true)
        .filter(|&(idx, surface_key, _, actively_updating)| {
            actively_updating
                && Some(surface_key) != active_underlay_key
                && Some(idx) != selected_underlay_idx
        })
        .max_by_key(|&(idx, _, area, _)| (area, idx))
        .map(|(_, surface_key, ..)| surface_key)
}

fn diagnose_underlay_rejection(
    output_bounds: RectI,
    items: &[super::SceneItem],
    blur_above_items: &[bool],
) -> Option<&'static str> {
    let out_area = (output_bounds.width as i64).saturating_mul(output_bounds.height as i64);
    if out_area <= 0 {
        return None;
    }
    if let Some((idx, item)) = items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.underlay_candidate && item.state.surface_key.is_some())
        .max_by_key(|(_, item)| {
            (item.state.bounds.width.max(0) as i64)
                .saturating_mul(item.state.bounds.height.max(0) as i64)
        })
    {
        if !super::overlay_alloc::rect_contains_rect(output_bounds, item.state.bounds) {
            return Some("offscreen");
        }
        let area = (item.state.bounds.width as i64).saturating_mul(item.state.bounds.height as i64);
        if area.saturating_mul(4) < out_area {
            return Some("small");
        }
        if underlay_cutout_for_item(item.state.bounds, &item.state.mask).is_none() {
            return Some("cutout");
        }
        if blur_above_items.get(idx).copied().unwrap_or(false) {
            return Some("blur");
        }
        if item.underlay_buffer.is_none() {
            return Some("modifier");
        }
        return None;
    }
    let item = items
        .iter()
        .filter(|item| item.state.surface_key.is_some())
        .max_by_key(|item| {
            (item.state.bounds.width.max(0) as i64)
                .saturating_mul(item.state.bounds.height.max(0) as i64)
        })?;
    if item.alpha != u8::MAX || item.alpha_multiplier != u32::MAX || !item.opaque {
        return Some("translucent");
    }
    if item.color.is_some() {
        return Some("color");
    }
    Some("no_dmabuf")
}

pub(super) fn split_scene_for_underlay(
    output_bounds: RectI,
    items: &[super::SceneItem],
    frame_elements: &[super::RecordedFrameElement],
    underlay_idx: usize,
    cutout_clip: crate::state::RootSurfaceClip,
    grow_under_border: bool,
    pending_damage: &DamageRegion,
    core: &super::output_pipeline::OutputPipelineCore,
    extra_overlay_items: &[super::SceneItem],
) -> super::UnderlayOverlayPlan {
    let mut index_map = vec![None; items.len()];
    let mut overlay_items =
        Vec::with_capacity(items.len().saturating_sub(1) + extra_overlay_items.len());
    for (old_idx, item) in items.iter().enumerate() {
        if old_idx == underlay_idx {
            continue;
        }
        index_map[old_idx] = Some(overlay_items.len());
        overlay_items.push(item.clone());
    }

    let mut overlay_frame_elements =
        Vec::with_capacity(frame_elements.len() + extra_overlay_items.len());
    for element in frame_elements {
        match element {
            super::RecordedFrameElement::Texture { phase, item_index } => {
                if *item_index == underlay_idx {
                    overlay_frame_elements.push(super::RecordedFrameElement::Effect {
                        phase: *phase,
                        element: crate::render::EffectElement::TransparentCutout {
                            clip: cutout_clip,
                            grow_under_border,
                        },
                    });
                } else {
                    let new_idx = index_map[*item_index]
                        .expect("overlay texture element references non-underlay item");
                    overlay_frame_elements.push(super::RecordedFrameElement::Texture {
                        phase: *phase,
                        item_index: new_idx,
                    });
                }
            }
            super::RecordedFrameElement::Effect { .. } => {
                overlay_frame_elements.push(element.clone());
            }
        }
    }
    for extra_item in extra_overlay_items {
        let new_idx = overlay_items.len();
        overlay_items.push(extra_item.clone());
        overlay_frame_elements.push(super::RecordedFrameElement::Texture {
            phase: crate::render::FramePhase::Overlay,
            item_index: new_idx,
        });
    }

    let overlay_scene: Vec<super::SceneItemState> = overlay_items
        .iter()
        .map(|item| item.state.clone())
        .collect();
    let overlay_effects = collect_recorded_effects(&overlay_frame_elements);
    let overlay_blurs = collect_blur_bounds(&overlay_frame_elements, output_bounds);

    let overlay_history_damage = compute_history_damage_with_blurs(
        output_bounds,
        &overlay_items,
        core.overlay_last_scene(),
        &overlay_frame_elements,
        &overlay_effects,
        core.overlay_last_effects(),
        pending_damage,
        core.overlay_force_full_redraw(),
        false,
    );

    let overlay_render_damage = if overlay_history_damage.is_empty()
        && !core.overlay_force_full_redraw()
        && core.is_underlay_active()
    {
        for item in &mut overlay_items {
            item.damage.clear();
        }
        DamageRegion::new()
    } else {
        let mut overlay_render_damage =
            core.overlay_accumulate_damage_from_age(&overlay_history_damage, output_bounds);
        expand_render_damage_for_padding_and_blurs(
            &mut overlay_render_damage,
            &overlay_items,
            &overlay_blurs,
            output_bounds,
        );
        overlay_render_damage.intersect_rect(output_bounds);
        overlay_render_damage.coalesce_extents(MAX_DAMAGE_RECTS);
        compute_visible_item_damage(
            output_bounds,
            &overlay_render_damage,
            &mut overlay_items,
            &overlay_frame_elements,
        );
        overlay_render_damage
    };

    super::UnderlayOverlayPlan {
        items: overlay_items,
        frame_elements: overlay_frame_elements,
        scene: overlay_scene,
        effects: overlay_effects,
        history_damage: overlay_history_damage,
        render_damage: overlay_render_damage,
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            clients::{ClientId, Resolved},
            protocol_generated::{WlBufferId, WlSurfaceId},
            region::RectI,
            state::{ObjectId, RootSurfaceClip},
        },
    };

    fn surface_key(id: u32) -> Resolved<WlSurfaceId> {
        Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(id), ObjectId::from(id as usize))
    }

    fn buffer_key(id: u32) -> Resolved<WlBufferId> {
        Resolved::new(ClientId::from_raw(1), WlBufferId::from(id), ObjectId::from(id as usize))
    }

    fn clip(x: i32, y: i32, width: i32, height: i32, radius: i32) -> RootSurfaceClip {
        RootSurfaceClip::new(
            RectI::new(x, y, width, height).unwrap(),
            radius,
            crate::config::RoundingPower::DEFAULT,
        )
    }

    fn cursor_item(bounds: RectI, fingerprint: u64) -> super::super::SceneItem {
        let mut cursor =
            item(fingerprint as u32, bounds, u8::MAX, super::super::SceneItemMask::None, bounds);
        cursor.state.key = super::super::SceneItemKey::Cursor;
        cursor.state.surface_key = None;
        cursor.state.content_key =
            super::super::SceneItemContentKey::NamedCursor(crate::cursor::CursorImageContentKey {
                width: bounds.width,
                height: bounds.height,
                fingerprint,
            });
        cursor.state_has_alpha = true;
        cursor
    }

    fn item(
        id: u32,
        bounds: RectI,
        alpha: u8,
        mask: super::super::SceneItemMask,
        damage: RectI,
    ) -> super::super::SceneItem {
        super::super::SceneItem {
            state: super::super::SceneItemState {
                key: super::super::SceneItemKey::Surface(surface_key(id)),
                surface_key: Some(surface_key(id)),
                content_key: super::super::SceneItemContentKey::Buffer(buffer_key(id)),
                bounds,
                tex_transform: crate::transform::Mat3::identity(),
                alpha,
                alpha_multiplier: u32::MAX,
                mask,
                color_description_id: 0,
                render_intent: crate::color::RenderIntent::Perceptual,
                representation: crate::color::ColorRepresentation::default(),
                anr_dim: false,
            },
            mask,
            texture: crate::render::inert_texture(),
            damage: DamageRegion::from_rect(damage),
            buffer_damage: None,
            sample_damage_padding: 0,
            state_has_alpha: false,
            alpha,
            alpha_multiplier: u32::MAX,
            opaque_region: DamageRegion::new(),
            opaque: false,
            sync: crate::sync::SurfaceSyncState::default(),
            scanout_buffer: None,
            overlay_buffer: None,
            color: None,
            scanout_candidate: false,
            underlay_candidate: false,
            underlay_buffer: None,
            fully_opaque_buffer: false,
            content_revision: 0,
            presentation_feedbacks: Vec::new(),
            release_token: None,
        }
    }

    fn output_bounds() -> RectI {
        RectI::new(0, 0, 200, 100).unwrap()
    }

    fn covers_output(damage: &DamageRegion) -> bool {
        damage.intersects_rect(RectI::new(0, 80, 10, 10).unwrap())
    }

    #[test]
    fn a_moving_secondary_cursor_damages_both_positions() {
        let content_bounds = RectI::new(150, 150, 40, 40).unwrap();
        let content =
            || item(1, content_bounds, 255, super::super::SceneItemMask::None, content_bounds);
        let secondary_cursor = |bounds: RectI| {
            let mut items = [cursor_item(bounds, 7)];
            super::super::assign_seat_cursor_keys(crate::seats::SeatId::from_raw(1), &mut items);
            let [cursor] = items;
            cursor
        };
        let first = vec![content(), secondary_cursor(RectI::new(10, 10, 24, 24).unwrap())];
        let last_scene: Vec<_> = first.iter().map(|item| item.state.clone()).collect();
        let current = vec![content(), secondary_cursor(RectI::new(100, 50, 24, 24).unwrap())];

        let damage = scene_change_damage(output_bounds(), &current, &last_scene, &[], &[], false);

        assert!(damage.intersects_rect(RectI::new(10, 10, 24, 24).unwrap()));
        assert!(damage.intersects_rect(RectI::new(100, 50, 24, 24).unwrap()));
    }

    #[test]
    fn alpha_only_change_damages_previous_and_current_bounds() {
        let bounds = RectI::new(10, 10, 40, 30).unwrap();
        let previous = item(
            1,
            bounds,
            255,
            super::super::SceneItemMask::None,
            RectI::new(0, 0, 0, 0).unwrap_or(bounds),
        );
        let mut current = item(1, bounds, 128, super::super::SceneItemMask::None, bounds);
        current.damage = DamageRegion::new();
        let damage =
            scene_change_damage(output_bounds(), &[current], &[previous.state], &[], &[], false);
        assert!(damage.intersects_rect(bounds));
        assert!(!covers_output(&damage));
    }

    #[test]
    fn alpha_multiplier_only_change_damages_the_item_bounds() {
        let bounds = RectI::new(10, 10, 40, 30).unwrap();
        let previous = item(1, bounds, 255, super::super::SceneItemMask::None, bounds);
        let mut current = item(1, bounds, 255, super::super::SceneItemMask::None, bounds);
        current.damage = DamageRegion::new();
        current.alpha_multiplier = 1;
        current.state.alpha_multiplier = 1;
        let damage =
            scene_change_damage(output_bounds(), &[current], &[previous.state], &[], &[], false);
        assert!(damage.intersects_rect(bounds));
        assert!(!covers_output(&damage));
    }

    #[test]
    fn source_description_change_damages_the_item_bounds() {
        let bounds = RectI::new(10, 10, 40, 30).unwrap();
        let previous = item(1, bounds, 255, super::super::SceneItemMask::None, bounds);
        let mut current = item(1, bounds, 255, super::super::SceneItemMask::None, bounds);
        current.damage = DamageRegion::new();
        current.state.color_description_id = 7;
        let damage =
            scene_change_damage(output_bounds(), &[current], &[previous.state], &[], &[], false);
        assert!(damage.intersects_rect(bounds));
        assert!(!covers_output(&damage));
    }

    #[test]
    fn render_intent_change_damages_the_item_bounds() {
        let bounds = RectI::new(10, 10, 40, 30).unwrap();
        let previous = item(1, bounds, 255, super::super::SceneItemMask::None, bounds);
        let mut current = item(1, bounds, 255, super::super::SceneItemMask::None, bounds);
        current.damage = DamageRegion::new();
        current.state.render_intent = crate::color::RenderIntent::AbsoluteNoAdaptation;
        let damage =
            scene_change_damage(output_bounds(), &[current], &[previous.state], &[], &[], false);
        assert!(damage.intersects_rect(bounds));
        assert!(!covers_output(&damage));
    }

    #[test]
    fn mask_only_change_damages_previous_and_current_bounds() {
        let bounds = RectI::new(10, 10, 40, 30).unwrap();
        let previous = item(
            1,
            bounds,
            255,
            super::super::SceneItemMask::RoundedClip { clip: clip(10, 10, 40, 30, 4) },
            bounds,
        );
        let mut current = item(
            1,
            bounds,
            255,
            super::super::SceneItemMask::RoundedClip { clip: clip(10, 10, 40, 30, 12) },
            bounds,
        );
        current.damage = DamageRegion::new();
        let damage =
            scene_change_damage(output_bounds(), &[current], &[previous.state], &[], &[], false);
        assert!(damage.intersects_rect(bounds));
        assert!(!covers_output(&damage));
    }

    #[test]
    fn anr_dim_only_change_damages_the_item_bounds() {
        let bounds = RectI::new(10, 10, 40, 30).unwrap();
        let previous = item(1, bounds, 255, super::super::SceneItemMask::None, bounds);
        let mut current = item(1, bounds, 255, super::super::SceneItemMask::None, bounds);
        current.damage = DamageRegion::new();
        current.state.anr_dim = true;
        let damage =
            scene_change_damage(output_bounds(), &[current], &[previous.state], &[], &[], false);
        assert!(damage.intersects_rect(bounds));
        assert!(!covers_output(&damage));
    }

    #[test]
    fn moved_visual_state_damages_previous_and_current_bounds() {
        let previous_bounds = RectI::new(10, 10, 40, 30).unwrap();
        let current_bounds = RectI::new(80, 10, 40, 30).unwrap();
        let previous =
            item(1, previous_bounds, 255, super::super::SceneItemMask::None, previous_bounds);
        let mut current =
            item(1, current_bounds, 255, super::super::SceneItemMask::None, current_bounds);
        current.damage = DamageRegion::new();
        let damage =
            scene_change_damage(output_bounds(), &[current], &[previous.state], &[], &[], false);
        assert!(damage.intersects_rect(previous_bounds));
        assert!(damage.intersects_rect(current_bounds));
        assert!(!covers_output(&damage));
    }

    #[test]
    fn unchanged_visual_state_keeps_client_damage_only() {
        let bounds = RectI::new(10, 10, 40, 30).unwrap();
        let client = RectI::new(12, 12, 4, 4).unwrap();
        let previous = item(1, bounds, 200, super::super::SceneItemMask::None, client);
        let current = item(1, bounds, 200, super::super::SceneItemMask::None, client);
        let damage = scene_change_damage(
            output_bounds(),
            &[current],
            &[previous.state.clone()],
            &[],
            &[],
            false,
        );
        assert!(damage.intersects_rect(client));
        assert!(!damage.intersects_rect(RectI::new(30, 30, 10, 8).unwrap()));
        assert!(!covers_output(&damage));
    }

    #[test]
    fn effects_and_direct_scanout_transitions_redraw_the_output() {
        let bounds = RectI::new(10, 10, 40, 30).unwrap();
        let previous = item(1, bounds, 255, super::super::SceneItemMask::None, bounds);
        let mut current = item(1, bounds, 255, super::super::SceneItemMask::None, bounds);
        current.damage = DamageRegion::new();
        let effect = super::super::RecordedEffectState {
            phase: crate::render::FramePhase::Overlay,
            after_texture_count: 1,
            element: crate::render::EffectElement::DimOverlay {
                clip: clip(bounds.x, bounds.y, bounds.width, bounds.height, 0),
                alpha: 64,
            },
        };
        let effects = scene_change_damage(
            output_bounds(),
            &[current],
            &[previous.state.clone()],
            &[effect],
            &[],
            false,
        );
        assert!(effects.intersects_rect(bounds));
        assert!(!covers_output(&effects));
        let scanout = scene_change_damage(
            output_bounds(),
            std::slice::from_ref(&previous),
            &[previous.state.clone()],
            &[],
            &[],
            true,
        );
        assert!(covers_output(&scanout));
    }

    #[test]
    fn scene_order_change_redraws_the_output() {
        let first_bounds = RectI::new(10, 10, 20, 20).unwrap();
        let second_bounds = RectI::new(40, 10, 20, 20).unwrap();
        let first = item(1, first_bounds, 255, super::super::SceneItemMask::None, first_bounds);
        let second = item(2, second_bounds, 255, super::super::SceneItemMask::None, second_bounds);
        let damage = scene_change_damage(
            output_bounds(),
            &[second, first],
            &[
                item(1, first_bounds, 255, super::super::SceneItemMask::None, first_bounds).state,
                item(2, second_bounds, 255, super::super::SceneItemMask::None, second_bounds).state,
            ],
            &[],
            &[],
            false,
        );
        assert!(covers_output(&damage));
    }

    #[test]
    fn software_cursor_is_the_final_overlay_once() {
        let window_bounds = RectI::new(0, 0, 200, 100).unwrap();
        let cursor_bounds = RectI::new(12, 18, 24, 24).unwrap();
        let mut items =
            vec![item(1, window_bounds, u8::MAX, super::super::SceneItemMask::None, window_bounds)];
        let mut software_cursor_items = vec![cursor_item(cursor_bounds, 7)];
        let mut frame_elements = vec![super::super::RecordedFrameElement::Texture {
            phase: crate::render::FramePhase::Content,
            item_index: 0,
        }];

        incorporate_software_cursor(
            &mut items,
            &mut software_cursor_items,
            &mut frame_elements,
            false,
        );

        assert!(software_cursor_items.is_empty());
        assert_eq!(items.len(), 2);
        assert!(matches!(items[1].state.key, super::super::SceneItemKey::Cursor));
        assert_eq!(
            frame_elements,
            vec![
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Content,
                    item_index: 0,
                },
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Overlay,
                    item_index: 1,
                },
            ]
        );
        let overlay_textures = frame_elements
            .iter()
            .filter(|element| {
                matches!(
                    element,
                    super::super::RecordedFrameElement::Texture {
                        phase: crate::render::FramePhase::Overlay,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(overlay_textures, 1);
        let recipe = super::super::build_output_frame_recipe(&items, &frame_elements, None, &[]);
        assert!(matches!(
            recipe.elements.last(),
            Some(crate::render::FrameElement::Texture {
                phase: crate::render::FramePhase::Overlay,
                element,
            }) if element.x == cursor_bounds.x
                && element.y == cursor_bounds.y
                && element.width == cursor_bounds.width
                && element.height == cursor_bounds.height
        ));
    }

    #[test]
    fn hardware_cursor_omits_software_cursor_from_the_recipe() {
        let window_bounds = RectI::new(0, 0, 200, 100).unwrap();
        let mut items =
            vec![item(1, window_bounds, u8::MAX, super::super::SceneItemMask::None, window_bounds)];
        let mut software_cursor_items = vec![cursor_item(RectI::new(12, 18, 24, 24).unwrap(), 7)];
        let mut frame_elements = vec![super::super::RecordedFrameElement::Texture {
            phase: crate::render::FramePhase::Content,
            item_index: 0,
        }];
        let original_elements = frame_elements.clone();

        incorporate_software_cursor(
            &mut items,
            &mut software_cursor_items,
            &mut frame_elements,
            true,
        );

        assert_eq!(items.len(), 1);
        assert_eq!(software_cursor_items.len(), 1);
        assert_eq!(frame_elements, original_elements);
        let recipe = super::super::build_output_frame_recipe(&items, &frame_elements, None, &[]);
        assert!(recipe.elements.iter().all(|element| {
            !matches!(
                element,
                crate::render::FrameElement::Texture {
                    phase: crate::render::FramePhase::Overlay,
                    ..
                }
            )
        }));
    }

    #[test]
    fn retry_fallback_records_the_held_software_cursor_once() {
        let window_bounds = RectI::new(0, 0, 200, 100).unwrap();
        let cursor_bounds = RectI::new(30, 40, 16, 16).unwrap();
        let mut items =
            vec![item(1, window_bounds, u8::MAX, super::super::SceneItemMask::None, window_bounds)];
        let mut software_cursor_items =
            vec![cursor_item(cursor_bounds, 3), cursor_item(cursor_bounds, 4)];
        let mut frame_elements = vec![super::super::RecordedFrameElement::Texture {
            phase: crate::render::FramePhase::Content,
            item_index: 0,
        }];

        incorporate_software_cursor(
            &mut items,
            &mut software_cursor_items,
            &mut frame_elements,
            true,
        );
        assert_eq!(software_cursor_items.len(), 2);
        incorporate_software_cursor(
            &mut items,
            &mut software_cursor_items,
            &mut frame_elements,
            false,
        );
        incorporate_software_cursor(
            &mut items,
            &mut software_cursor_items,
            &mut frame_elements,
            false,
        );

        assert!(software_cursor_items.is_empty());
        assert_eq!(items.len(), 3);
        assert_eq!(
            frame_elements,
            vec![
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Content,
                    item_index: 0,
                },
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Overlay,
                    item_index: 1,
                },
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Overlay,
                    item_index: 2,
                },
            ]
        );
    }

    #[test]
    fn empty_software_cursor_list_leaves_the_recipe_unchanged() {
        let window_bounds = RectI::new(0, 0, 80, 40).unwrap();
        let mut items =
            vec![item(1, window_bounds, u8::MAX, super::super::SceneItemMask::None, window_bounds)];
        let mut software_cursor_items = Vec::new();
        let mut frame_elements = vec![super::super::RecordedFrameElement::Texture {
            phase: crate::render::FramePhase::Content,
            item_index: 0,
        }];
        let original_elements = frame_elements.clone();

        incorporate_software_cursor(
            &mut items,
            &mut software_cursor_items,
            &mut frame_elements,
            false,
        );

        assert_eq!(items.len(), 1);
        assert!(matches!(items[0].state.key, super::super::SceneItemKey::Surface(_)));
        assert_eq!(frame_elements, original_elements);
    }

    #[test]
    fn moved_software_cursor_damages_previous_and_current_bounds() {
        let previous_bounds = RectI::new(10, 10, 24, 24).unwrap();
        let current_bounds = RectI::new(40, 12, 24, 24).unwrap();
        let previous = cursor_item(previous_bounds, 7);
        let mut current = cursor_item(current_bounds, 7);
        current.damage = DamageRegion::new();
        let damage =
            scene_change_damage(output_bounds(), &[current], &[previous.state], &[], &[], false);
        assert!(damage.intersects_rect(previous_bounds));
        assert!(damage.intersects_rect(current_bounds));
        assert!(!covers_output(&damage));
    }

    #[test]
    fn live_workspace_transition_covers_the_output() {
        let mut damage = DamageRegion::from_rect(RectI::new(10, 10, 4, 4).unwrap());
        damage_live_workspace_transition(&mut damage, true, output_bounds());
        assert!(covers_output(&damage));
        let mut steady = DamageRegion::from_rect(RectI::new(10, 10, 4, 4).unwrap());
        damage_live_workspace_transition(&mut steady, false, output_bounds());
        assert!(!covers_output(&steady));
    }

    #[test]
    fn output_scale_maps_logical_scene_items_onto_physical_pixels() {
        let bounds = RectI::new(0, 0, 1920, 1080).unwrap();
        let damage = RectI::new(10, 10, 5, 5).unwrap();
        let mask = super::super::SceneItemMask::RoundedClip { clip: clip(0, 0, 100, 80, 8) };
        let mut items = [item(1, bounds, 255, mask, damage)];
        items[0].sample_damage_padding = 1;
        items[0].opaque_region = DamageRegion::from_rect(RectI::new(-5, -5, 4000, 3000).unwrap());
        super::super::scale_scene_items(&mut items, crate::state::FractionalScale::TWO);

        assert_eq!(items[0].state.bounds, RectI::new(0, 0, 3840, 2160).unwrap());
        assert_eq!(items[0].damage.rects(), &[RectI::new(20, 20, 10, 10).unwrap()]);
        assert_eq!(items[0].sample_damage_padding, 2);
        assert_eq!(items[0].opaque_region.rects(), &[RectI::new(0, 0, 3840, 2160).unwrap()]);
        let scaled_clip = clip(0, 0, 200, 160, 16);
        assert_eq!(items[0].mask, super::super::SceneItemMask::RoundedClip { clip: scaled_clip });
        assert_eq!(items[0].state.mask, items[0].mask);
        assert_eq!(items[0].state.tex_transform, crate::transform::Mat3::identity());
    }

    #[test]
    fn output_scale_one_leaves_scene_items_unchanged() {
        let bounds = RectI::new(10, 20, 30, 40).unwrap();
        let damage = RectI::new(12, 22, 4, 4).unwrap();
        let mask = super::super::SceneItemMask::RoundedClip { clip: clip(10, 20, 30, 40, 6) };
        let mut items = [item(1, bounds, 200, mask, damage)];
        items[0].sample_damage_padding = 3;
        super::super::scale_scene_items(&mut items, crate::state::FractionalScale::ONE);

        assert_eq!(items[0].state.bounds, bounds);
        assert_eq!(items[0].damage.rects(), &[damage]);
        assert_eq!(items[0].sample_damage_padding, 3);
        assert_eq!(items[0].state.mask, mask);
        assert_eq!(items[0].mask, mask);
    }

    #[test]
    fn output_scale_fractional_tiles_keep_a_shared_edge() {
        let scale = crate::state::FractionalScale::try_from_f64(1.25).unwrap();
        let mut items = [
            item(
                1,
                RectI::new(0, 0, 3, 3).unwrap(),
                255,
                super::super::SceneItemMask::None,
                RectI::new(0, 0, 3, 3).unwrap(),
            ),
            item(
                2,
                RectI::new(3, 0, 3, 3).unwrap(),
                255,
                super::super::SceneItemMask::None,
                RectI::new(3, 0, 3, 3).unwrap(),
            ),
        ];
        super::super::scale_scene_items(&mut items, scale);

        assert_eq!(items[0].state.bounds.x2(), items[1].state.bounds.x);
        assert!(items[0].state.bounds.width > 0 && items[1].state.bounds.width > 0);
    }

    #[test]
    fn output_scale_grows_border_shadow_blur_and_dim() {
        let outer = clip(8, 16, 96, 78, 10);
        let inner = clip(14, 22, 84, 66, 8);
        let ring = crate::render::RoundedRing { outer, inner };
        let mut elements = [
            super::super::RecordedFrameElement::Effect {
                phase: crate::render::FramePhase::UnderWindow,
                element: crate::render::EffectElement::WindowBlurBackdrop {
                    ring,
                    style: crate::render::BlurVisualStyle { radius: 12, passes: 2 },
                    alpha: 180,
                },
            },
            super::super::RecordedFrameElement::Effect {
                phase: crate::render::FramePhase::OverWindow,
                element: crate::render::EffectElement::WindowBorder {
                    ring,
                    gradient: crate::render::BorderGradient {
                        start_color: crate::config::RgbaColor::new(1, 2, 3, 4).into(),
                        end_color: crate::config::RgbaColor::new(5, 6, 7, 8).into(),
                        angle_degrees: 45,
                    },
                    alpha: 220,
                },
            },
            super::super::RecordedFrameElement::Effect {
                phase: crate::render::FramePhase::UnderWindow,
                element: crate::render::EffectElement::WindowShadow {
                    clip: outer,
                    style: crate::render::ShadowVisualStyle {
                        radius: 16,
                        offset_x: -4,
                        offset_y: 6,
                        color: crate::config::RgbaColor::new(0, 0, 0, 120).into(),
                        power: crate::config::ShadowPower::DEFAULT,
                    },
                    alpha: 120,
                },
            },
            super::super::RecordedFrameElement::Effect {
                phase: crate::render::FramePhase::Overlay,
                element: crate::render::EffectElement::DimOverlay { clip: outer, alpha: 40 },
            },
        ];

        super::super::scale_recorded_frame_elements(
            &mut elements,
            crate::state::FractionalScale::TWO,
        );

        assert!(matches!(
            elements[0],
            super::super::RecordedFrameElement::Effect {
                element: crate::render::EffectElement::WindowBlurBackdrop { ring, style, alpha },
                ..
            } if ring.outer.outer_rect == RectI::new(16, 32, 192, 156).unwrap()
                && ring.outer.corner_radius == 20
                && ring.inner.outer_rect == RectI::new(28, 44, 168, 132).unwrap()
                && ring.inner.corner_radius == 16
                && style.radius == 24
                && style.passes == 2
                && alpha == 180
        ));
        assert!(matches!(
            elements[1],
            super::super::RecordedFrameElement::Effect {
                element: crate::render::EffectElement::WindowBorder { ring, alpha, .. },
                ..
            } if ring.outer.outer_rect == RectI::new(16, 32, 192, 156).unwrap()
                && ring.outer.corner_radius == 20
                && alpha == 220
        ));
        assert!(matches!(
            elements[2],
            super::super::RecordedFrameElement::Effect {
                element: crate::render::EffectElement::WindowShadow { clip, style, .. },
                ..
            } if clip.outer_rect == RectI::new(16, 32, 192, 156).unwrap()
                && clip.corner_radius == 20
                && style.radius == 32
                && style.offset_x == -8
                && style.offset_y == 12
        ));
        assert!(matches!(
            elements[3],
            super::super::RecordedFrameElement::Effect {
                element: crate::render::EffectElement::DimOverlay { clip, alpha },
                ..
            } if clip.outer_rect == RectI::new(16, 32, 192, 156).unwrap() && alpha == 40
        ));
    }

    #[test]
    fn output_scale_grows_surface_blur_and_it_counts_as_an_effect() {
        let rect = RectI::new(8, 16, 40, 20).unwrap();
        let mut elements = [super::super::RecordedFrameElement::Effect {
            phase: crate::render::FramePhase::UnderWindow,
            element: crate::render::EffectElement::SurfaceBlurBackdrop {
                region: crate::render::BlurRegion {
                    bounds: rect,
                    rects: std::rc::Rc::from([rect]),
                },
                style: crate::render::BlurVisualStyle { radius: 12, passes: 2 },
                alpha: 200,
            },
        }];
        let recipe = super::super::build_output_frame_recipe(&[], &elements, None, &[]);
        assert!(recipe.has_effects());

        super::super::scale_recorded_frame_elements(
            &mut elements,
            crate::state::FractionalScale::TWO,
        );

        assert!(matches!(
            &elements[0],
            super::super::RecordedFrameElement::Effect {
                element: crate::render::EffectElement::SurfaceBlurBackdrop { region, style, alpha },
                ..
            } if region.bounds == RectI::new(16, 32, 80, 40).unwrap()
                && region.rects.as_ref() == [RectI::new(16, 32, 80, 40).unwrap()]
                && style.radius == 24
                && style.passes == 2
                && *alpha == 200
        ));
    }

    #[test]
    fn output_scale_scanout_accepts_a_physical_fullscreen_buffer() {
        let output = RectI::new(1920, 0, 1920, 1080).unwrap();
        let scale = crate::state::FractionalScale::TWO;
        assert_eq!(
            super::super::scaled_destination_size(output, output, scale),
            Some((3840, 2160))
        );
        assert_eq!(
            super::super::sample_damage_padding_for(
                crate::transform::Mat3::identity(),
                output,
                output,
                3840,
                2160,
                scale,
            ),
            0
        );
        assert_eq!(
            super::super::sample_damage_padding_for(
                crate::transform::Mat3::identity(),
                output,
                output,
                1920,
                1080,
                scale,
            ),
            1
        );
    }

    #[test]
    fn output_scale_destination_uses_the_output_local_rect() {
        let output = RectI::new(1, 0, 1, 1).unwrap();
        let scale = crate::state::FractionalScale::ONE_POINT_FIVE;
        assert_eq!(super::super::scaled_destination_size(output, output, scale), Some((2, 2)));
        assert_eq!(output.scaled(scale).unwrap().width, 1);
        let window = RectI::new(10, 20, 100, 80).unwrap();
        let screen = RectI::new(0, 0, 1920, 1080).unwrap();
        assert_eq!(
            super::super::scaled_destination_size(
                window,
                screen,
                crate::state::FractionalScale::TWO
            ),
            Some((200, 160))
        );
        assert_eq!(
            super::super::sample_damage_padding_for(
                crate::transform::Mat3::translation(1.0, 0.0),
                window,
                screen,
                200,
                160,
                crate::state::FractionalScale::TWO,
            ),
            1
        );
    }

    #[test]
    fn logical_render_bounds_stay_logical_when_the_output_leaves_the_layout() {
        let mut state = crate::test_support::state_for_tests();
        let backend = crate::state::BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(crate::test_support::test_output(
            backend, 1, 1920, 0, 3840, 2160, "wide",
        ));
        state.outputs[output_id].scale = crate::state::FractionalScale::TWO;
        state.outputs[output_id].enabled = false;
        assert!(state.output_bounds(output_id).is_none());
        assert_eq!(
            logical_render_bounds(&state, output_id),
            Some(RectI::new(1920, 0, 1920, 1080).unwrap())
        );
    }

    fn submit_composited_and_flip(
        core: &mut super::super::output_pipeline::OutputPipelineCore,
        plan: super::super::FramePlan,
    ) {
        let id = core.allocate_submission_id();
        let buffer_index = core.render_buffer_index();
        let submission = super::super::OutputSubmission {
            id,
            output_id: None,
            scene: plan.scene,
            in_frame_surfaces: plan.in_frame_surfaces,
            surface_revisions: plan.surface_revisions,
            presentation_feedbacks: plan.presentation_feedbacks,
            zero_copy: false,
            effects: plan.effects,
            scene_build_duration: std::time::Duration::ZERO,
            render_submit_duration: std::time::Duration::ZERO,
            commit_duration: std::time::Duration::ZERO,
            submitted_at: std::time::Instant::now(),
            protected: plan.protected,
            async_flip: false,
        };
        core.mark_frame_submitted(super::super::SubmittedFrame::Composited {
            buffer_index,
            damage: plan.history_damage,
            submission,
            damage_blobs: Vec::new(),
            cursor_slot: plan.cursor_plane.map(|cursor| cursor.slot),
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert!(core.finish_page_flip(id).is_some());
    }

    #[test]
    fn damage_history_records_unaccumulated_damage_and_shrinks_after_full_redraw() {
        let mut core = super::super::output_pipeline::OutputPipelineCore::new();
        let bounds = output_bounds();
        let rect_a = RectI::new(10, 10, 10, 10).unwrap();
        let rect_b = RectI::new(60, 10, 10, 10).unwrap();
        let unrelated = RectI::new(150, 70, 10, 10).unwrap();
        let make_frame = |damage: RectI| {
            let elements = vec![super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 0,
            }];
            (vec![item(1, bounds, u8::MAX, super::super::SceneItemMask::None, damage)], elements)
        };

        let (items1, elems1) = make_frame(bounds);
        let plan1 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            items1,
            Vec::new(),
            elems1,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(plan1.history_damage.covers_rect(bounds));
        assert!(plan1.damage.covers_rect(bounds));
        submit_composited_and_flip(&mut core, plan1);

        let (items2, elems2) = make_frame(rect_a);
        let plan2 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            items2,
            Vec::new(),
            elems2,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(plan2.history_damage.covers_rect(rect_a));
        assert!(!plan2.history_damage.intersects_rect(unrelated));
        // Second buffer has never been rendered yet (age is None), so render_damage is full.
        assert!(plan2.damage.covers_rect(bounds));
        submit_composited_and_flip(&mut core, plan2);

        let (items3, elems3) = make_frame(rect_b);
        let plan3 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            items3,
            Vec::new(),
            elems3,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(plan3.history_damage.covers_rect(rect_b));
        assert!(!plan3.history_damage.intersects_rect(rect_a));
        assert!(!plan3.history_damage.intersects_rect(unrelated));
        assert!(plan3.damage.covers_rect(rect_a));
        assert!(plan3.damage.covers_rect(rect_b));
        assert!(!plan3.damage.intersects_rect(unrelated));
    }

    #[test]
    fn hardware_cursor_movement_keeps_scene_unchanged_and_produces_no_full_redraw() {
        let mut core = super::super::output_pipeline::OutputPipelineCore::new();
        let bounds = output_bounds();
        let win_bounds = RectI::new(10, 10, 100, 80).unwrap();
        let make_window = || {
            let mut w = item(1, win_bounds, u8::MAX, super::super::SceneItemMask::None, win_bounds);
            w.damage = DamageRegion::new();
            w
        };
        let make_surface_cursor = |x: i32, y: i32| {
            let rect = RectI::new(x, y, 24, 24).unwrap();
            let mut c = item(99, rect, u8::MAX, super::super::SceneItemMask::None, rect);
            c.damage = DamageRegion::new();
            c.state_has_alpha = true;
            c
        };
        let make_plane = |x: i32, y: i32| {
            Some(super::super::CursorPlaneCandidate {
                x,
                y,
                hotspot_x: 0,
                hotspot_y: 0,
                slot: 0,
                completion: crate::render::RenderCompletion {
                    in_fence_fd: None,
                    used_blocking_fallback: false,
                },
            })
        };
        let elems = || {
            vec![super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 0,
            }]
        };

        let plan1 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            vec![make_window()],
            vec![make_surface_cursor(10, 10)],
            elems(),
            make_plane(10, 10),
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(plan1.scene.len(), 1);
        assert_eq!(plan1.scene[0].key, super::super::SceneItemKey::Surface(surface_key(1)));
        submit_composited_and_flip(&mut core, plan1);

        let plan2 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            vec![make_window()],
            vec![make_surface_cursor(80, 50)],
            elems(),
            make_plane(80, 50),
            false,
            false,
            false,
            false,
            false,
        );
        assert!(plan2.history_damage.is_empty());
        assert_eq!(plan2.scene.len(), 1);
        assert_eq!(plan2.scene[0].key, super::super::SceneItemKey::Surface(surface_key(1)));
        submit_composited_and_flip(&mut core, plan2);

        let plan3 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            vec![make_window()],
            vec![make_surface_cursor(120, 60)],
            elems(),
            make_plane(120, 60),
            false,
            false,
            false,
            false,
            false,
        );
        assert!(plan3.history_damage.is_empty());
        assert!(plan3.damage.is_empty());
    }

    #[test]
    fn effect_add_remove_and_color_change_damage_only_effect_bounds() {
        let mut core = super::super::output_pipeline::OutputPipelineCore::new();
        let bounds = output_bounds();
        let border_rect = RectI::new(10, 10, 40, 30).unwrap();
        let make_window = || {
            let mut w = item(1, bounds, u8::MAX, super::super::SceneItemMask::None, bounds);
            w.damage = DamageRegion::new();
            w
        };
        let make_border =
            |color: crate::config::RgbaColor| super::super::RecordedFrameElement::Effect {
                phase: crate::render::FramePhase::OverWindow,
                element: crate::render::EffectElement::WindowBorder {
                    ring: crate::render::RoundedRing {
                        outer: clip(10, 10, 40, 30, 0),
                        inner: clip(12, 12, 36, 26, 0),
                    },
                    gradient: crate::render::BorderGradient {
                        start_color: color.into(),
                        end_color: color.into(),
                        angle_degrees: 0,
                    },
                    alpha: u8::MAX,
                },
            };
        let base_elems = || {
            vec![super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 0,
            }]
        };

        // Warm both buffers without effects.
        let plan1 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            vec![make_window()],
            Vec::new(),
            base_elems(),
            None,
            false,
            false,
            false,
            false,
            false,
        );
        submit_composited_and_flip(&mut core, plan1);
        let plan2 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            vec![make_window()],
            Vec::new(),
            base_elems(),
            None,
            false,
            false,
            false,
            false,
            false,
        );
        submit_composited_and_flip(&mut core, plan2);

        // Add border effect.
        let mut elems3 = base_elems();
        elems3.push(make_border(crate::config::RgbaColor::new(255, 0, 0, 255)));
        let plan3 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            vec![make_window()],
            Vec::new(),
            elems3,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(plan3.history_damage.covers_rect(border_rect));
        assert!(!covers_output(&plan3.history_damage));
        assert!(plan3.damage.covers_rect(border_rect));
        assert!(!covers_output(&plan3.damage));
        assert!(plan3.preserve_contents);
        submit_composited_and_flip(&mut core, plan3);

        // Recolor border effect.
        let mut elems4 = base_elems();
        elems4.push(make_border(crate::config::RgbaColor::new(0, 255, 0, 255)));
        let plan4 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            vec![make_window()],
            Vec::new(),
            elems4,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(plan4.history_damage.covers_rect(border_rect));
        assert!(!covers_output(&plan4.history_damage));
        assert!(!covers_output(&plan4.damage));
        assert!(plan4.preserve_contents);
        submit_composited_and_flip(&mut core, plan4);

        // Remove border effect.
        let plan5 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            vec![make_window()],
            Vec::new(),
            base_elems(),
            None,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(plan5.history_damage.covers_rect(border_rect));
        assert!(!covers_output(&plan5.history_damage));
        assert!(!covers_output(&plan5.damage));
        assert!(plan5.preserve_contents);
    }

    #[test]
    fn blur_damage_expands_to_fixed_point_and_unculls_backdrop_only_when_intersected() {
        let mut core = super::super::output_pipeline::OutputPipelineCore::new();
        let bounds = RectI::new(0, 0, 400, 300).unwrap();
        let blur_style = crate::render::BlurVisualStyle { radius: 2, passes: 1 };
        let blur1_rect = RectI::new(100, 100, 40, 40).unwrap();
        let blur2_rect = RectI::new(150, 100, 40, 40).unwrap();
        // padding = 2 * 1 * 4 = 8
        let padded_rect1 = RectI::new(92, 92, 56, 56).unwrap();
        let padded_rect2 = RectI::new(142, 92, 56, 56).unwrap();
        let upper_rect = RectI::new(40, 40, 320, 220).unwrap();
        let occluder_rect = RectI::new(90, 90, 120, 30).unwrap();
        let small_rect = RectI::new(0, 0, 30, 30).unwrap();

        let make_scene = |small_damage: Option<RectI>, upper_damage: Option<RectI>| {
            let mut deep = item(1, bounds, u8::MAX, super::super::SceneItemMask::None, bounds);
            deep.damage = DamageRegion::new();
            deep.opaque = true;
            deep.opaque_region = DamageRegion::from_rect(bounds);

            let mut upper =
                item(2, upper_rect, u8::MAX, super::super::SceneItemMask::None, upper_rect);
            upper.damage = upper_damage
                .map(DamageRegion::from_rect)
                .unwrap_or_default();
            upper.opaque = true;
            upper.opaque_region = DamageRegion::from_rect(upper_rect);

            let mut occluder =
                item(3, occluder_rect, u8::MAX, super::super::SceneItemMask::None, occluder_rect);
            occluder.damage = DamageRegion::new();
            occluder.opaque = true;
            occluder.opaque_region = DamageRegion::from_rect(occluder_rect);

            let mut small =
                item(4, small_rect, u8::MAX, super::super::SceneItemMask::None, small_rect);
            small.damage = small_damage
                .map(DamageRegion::from_rect)
                .unwrap_or_default();
            small.sample_damage_padding = 2;

            let elements = vec![
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Content,
                    item_index: 0,
                },
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Content,
                    item_index: 1,
                },
                super::super::RecordedFrameElement::Effect {
                    phase: crate::render::FramePhase::UnderWindow,
                    element: crate::render::EffectElement::WindowBlurBackdrop {
                        ring: crate::render::RoundedRing {
                            outer: clip(
                                blur1_rect.x,
                                blur1_rect.y,
                                blur1_rect.width,
                                blur1_rect.height,
                                0,
                            ),
                            inner: clip(
                                blur1_rect.x,
                                blur1_rect.y,
                                blur1_rect.width,
                                blur1_rect.height,
                                0,
                            ),
                        },
                        style: blur_style,
                        alpha: u8::MAX,
                    },
                },
                super::super::RecordedFrameElement::Effect {
                    phase: crate::render::FramePhase::UnderWindow,
                    element: crate::render::EffectElement::WindowBlurBackdrop {
                        ring: crate::render::RoundedRing {
                            outer: clip(
                                blur2_rect.x,
                                blur2_rect.y,
                                blur2_rect.width,
                                blur2_rect.height,
                                0,
                            ),
                            inner: clip(
                                blur2_rect.x,
                                blur2_rect.y,
                                blur2_rect.width,
                                blur2_rect.height,
                                0,
                            ),
                        },
                        style: blur_style,
                        alpha: u8::MAX,
                    },
                },
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Content,
                    item_index: 2,
                },
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Content,
                    item_index: 3,
                },
            ];

            (vec![deep, upper, occluder, small], elements)
        };

        // Warm both buffers.
        let (items1, elems1) = make_scene(None, None);
        let plan1 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            items1,
            Vec::new(),
            elems1,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        submit_composited_and_flip(&mut core, plan1);
        let (items2, elems2) = make_scene(None, None);
        let plan2 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            items2,
            Vec::new(),
            elems2,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        submit_composited_and_flip(&mut core, plan2);

        // Disjoint damage on item 3: blurs stay inactive, occluder still hides upper backdrop,
        // and sample_damage_padding expands once without compounding.
        let (items3, elems3) = make_scene(Some(RectI::new(14, 14, 4, 4).unwrap()), None);
        let plan3 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            items3,
            Vec::new(),
            elems3,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(plan3
            .history_damage
            .covers_rect(RectI::new(12, 12, 8, 8).unwrap()));
        assert!(!plan3
            .history_damage
            .intersects_rect(RectI::new(10, 10, 2, 2).unwrap()));
        assert!(plan3
            .damage
            .covers_rect(RectI::new(10, 10, 12, 12).unwrap()));
        assert!(!plan3
            .damage
            .intersects_rect(RectI::new(8, 8, 2, 2).unwrap()));
        assert!(!plan3.damage.intersects_rect(padded_rect1));
        assert!(!plan3.damage.intersects_rect(padded_rect2));
        assert!(!plan3.items[1].damage.intersects_rect(occluder_rect));
        submit_composited_and_flip(&mut core, plan3);

        // Damage inside blur1's padding margin on upper (below blur1, outside blur1_rect) expands
        // history_damage to blur1_rect and render_damage to padded_rect1, unculling upper backdrop
        // beneath blur1 while NOT falsely cascading to blur2 (padded_rect1 92..148 does not
        // intersect blur2_rect 150..190).
        let margin_hit = RectI::new(93, 93, 2, 2).unwrap();
        let (items4, elems4) = make_scene(None, Some(margin_hit));
        let plan4 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            items4,
            Vec::new(),
            elems4,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(plan4.history_damage.covers_rect(blur1_rect));
        assert!(!plan4.history_damage.intersects_rect(blur2_rect));
        assert!(plan4.damage.covers_rect(padded_rect1));
        assert!(!plan4.damage.intersects_rect(blur2_rect));
        assert!(plan4.items[1].damage.covers_rect(padded_rect1));
        assert!(!plan4.items[1].damage.intersects_rect(blur2_rect));
        assert!(!plan4.items[0].damage.intersects_rect(padded_rect1));
        assert!(!plan4.items[0].damage.intersects_rect(padded_rect2));

        // When a second blur's effect_rect DOES intersect padded_rect1, fixed-point cascade
        // still activates and unculls both blurs on upper (while upper still occludes deep).
        let mut cascade_core = super::super::output_pipeline::OutputPipelineCore::new();
        let cascade_blur2_style = crate::render::BlurVisualStyle { radius: 1, passes: 1 };
        let cascade_blur2_rect = RectI::new(145, 100, 40, 40).unwrap();
        // padding = 1 * 1 * 4 = 4
        let cascade_padded_rect2 = RectI::new(141, 96, 48, 48).unwrap();
        let make_cascade_scene = |upper_damage: Option<RectI>| {
            let (items, mut elems) = make_scene(None, upper_damage);
            elems[3] = super::super::RecordedFrameElement::Effect {
                phase: crate::render::FramePhase::UnderWindow,
                element: crate::render::EffectElement::WindowBlurBackdrop {
                    ring: crate::render::RoundedRing {
                        outer: clip(
                            cascade_blur2_rect.x,
                            cascade_blur2_rect.y,
                            cascade_blur2_rect.width,
                            cascade_blur2_rect.height,
                            0,
                        ),
                        inner: clip(
                            cascade_blur2_rect.x,
                            cascade_blur2_rect.y,
                            cascade_blur2_rect.width,
                            cascade_blur2_rect.height,
                            0,
                        ),
                    },
                    style: cascade_blur2_style,
                    alpha: u8::MAX,
                },
            };
            (items, elems)
        };
        let (c_items1, c_elems1) = make_cascade_scene(None);
        let c_plan1 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut cascade_core,
            c_items1,
            Vec::new(),
            c_elems1,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        submit_composited_and_flip(&mut cascade_core, c_plan1);
        let (c_items2, c_elems2) = make_cascade_scene(None);
        let c_plan2 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut cascade_core,
            c_items2,
            Vec::new(),
            c_elems2,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        submit_composited_and_flip(&mut cascade_core, c_plan2);
        let (c_items3, c_elems3) = make_cascade_scene(Some(margin_hit));
        let c_plan3 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut cascade_core,
            c_items3,
            Vec::new(),
            c_elems3,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(c_plan3.history_damage.covers_rect(blur1_rect));
        assert!(!c_plan3.history_damage.intersects_rect(cascade_blur2_rect));
        assert!(c_plan3.damage.covers_rect(padded_rect1));
        assert!(c_plan3.damage.covers_rect(cascade_padded_rect2));
        assert!(c_plan3.items[1].damage.covers_rect(padded_rect1));
        assert!(c_plan3.items[1].damage.covers_rect(cascade_padded_rect2));
        assert!(!c_plan3.items[0].damage.intersects_rect(padded_rect1));
        assert!(!c_plan3.items[0]
            .damage
            .intersects_rect(cascade_padded_rect2));
    }

    #[test]
    fn idle_frame_with_nonempty_history_produces_empty_render_damage_for_no_present() {
        let mut core = super::super::output_pipeline::OutputPipelineCore::new();
        let bounds = output_bounds();
        let rect_a = RectI::new(10, 10, 10, 10).unwrap();
        let make_frame = |damage: Option<RectI>| {
            let mut win = item(1, bounds, u8::MAX, super::super::SceneItemMask::None, bounds);
            win.damage = damage.map(DamageRegion::from_rect).unwrap_or_default();
            let elements = vec![super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 0,
            }];
            (vec![win], elements)
        };

        let (items1, elems1) = make_frame(Some(bounds));
        let plan1 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            items1,
            Vec::new(),
            elems1,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        submit_composited_and_flip(&mut core, plan1);

        let (items2, elems2) = make_frame(Some(rect_a));
        let plan2 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            items2,
            Vec::new(),
            elems2,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(plan2.history_damage.covers_rect(rect_a));
        submit_composited_and_flip(&mut core, plan2);

        let (items3, elems3) = make_frame(None);
        let plan3 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            items3,
            Vec::new(),
            elems3,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(plan3.history_damage.is_empty());
        assert!(plan3.damage.is_empty());
    }

    #[test]
    fn surface_blur_and_live_workspace_transition_expand_damage_in_plan() {
        let mut core = super::super::output_pipeline::OutputPipelineCore::new();
        let bounds = RectI::new(0, 0, 400, 300).unwrap();
        let blur_style = crate::render::BlurVisualStyle { radius: 2, passes: 1 };
        let blur_rect = RectI::new(100, 100, 40, 40).unwrap();
        // padding = 2 * 1 * 4 = 8
        let padded_rect = RectI::new(92, 92, 56, 56).unwrap();
        let occluder_rect = RectI::new(92, 92, 56, 28).unwrap();
        let small_rect = RectI::new(0, 0, 30, 30).unwrap();

        let make_scene = |small_damage: Option<RectI>, backdrop_damage: Option<RectI>| {
            let mut backdrop = item(1, bounds, u8::MAX, super::super::SceneItemMask::None, bounds);
            backdrop.damage = backdrop_damage
                .map(DamageRegion::from_rect)
                .unwrap_or_default();
            backdrop.opaque = true;
            backdrop.opaque_region = DamageRegion::from_rect(bounds);

            let mut occluder =
                item(2, occluder_rect, u8::MAX, super::super::SceneItemMask::None, occluder_rect);
            occluder.damage = DamageRegion::new();
            occluder.opaque = true;
            occluder.opaque_region = DamageRegion::from_rect(occluder_rect);

            let mut small =
                item(3, small_rect, u8::MAX, super::super::SceneItemMask::None, small_rect);
            small.damage = small_damage
                .map(DamageRegion::from_rect)
                .unwrap_or_default();

            let elements = vec![
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Content,
                    item_index: 0,
                },
                super::super::RecordedFrameElement::Effect {
                    phase: crate::render::FramePhase::Content,
                    element: crate::render::EffectElement::SurfaceBlurBackdrop {
                        region: crate::render::BlurRegion {
                            bounds: blur_rect,
                            rects: std::rc::Rc::from([blur_rect]),
                        },
                        style: blur_style,
                        alpha: u8::MAX,
                    },
                },
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Content,
                    item_index: 1,
                },
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Content,
                    item_index: 2,
                },
            ];

            (vec![backdrop, occluder, small], elements)
        };

        // Warm both buffers.
        let (items1, elems1) = make_scene(None, None);
        let plan1 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            items1,
            Vec::new(),
            elems1,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        submit_composited_and_flip(&mut core, plan1);
        let (items2, elems2) = make_scene(None, None);
        let plan2 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            items2,
            Vec::new(),
            elems2,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        submit_composited_and_flip(&mut core, plan2);

        // Disjoint damage on item 2: SurfaceBlurBackdrop stays inactive and occluder hides backdrop.
        let (items3, elems3) = make_scene(Some(RectI::new(14, 14, 4, 4).unwrap()), None);
        let plan3 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            items3,
            Vec::new(),
            elems3,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(!plan3.damage.intersects_rect(padded_rect));
        assert!(!plan3.items[0].damage.intersects_rect(occluder_rect));
        assert!(!plan3.items[0].damage.intersects_rect(padded_rect));
        submit_composited_and_flip(&mut core, plan3);

        // Damage inside SurfaceBlurBackdrop's padding margin (outside blur_rect) activates
        // fixed-point padded_rect expansion and unculls backdrop below it.
        let margin_hit = RectI::new(93, 93, 2, 2).unwrap();
        let (items4, elems4) = make_scene(None, Some(margin_hit));
        let plan4 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            items4,
            Vec::new(),
            elems4,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(plan4.history_damage.covers_rect(blur_rect));
        assert!(plan4.damage.covers_rect(padded_rect));
        assert!(plan4.items[0].damage.covers_rect(padded_rect));
        submit_composited_and_flip(&mut core, plan4);

        // live_workspace_transition = true expands history_damage, damage, and item.damage to full output_bounds.
        let (items5, elems5) = make_scene(None, None);
        let plan5 = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            items5,
            Vec::new(),
            elems5,
            None,
            false,
            true,
            false,
            false,
            false,
        );
        assert!(plan5.history_damage.covers_rect(bounds));
        assert!(plan5.damage.covers_rect(bounds));
        assert!(plan5.items[0].damage.covers_rect(bounds));
        assert!(plan5.items[1].damage.covers_rect(occluder_rect));
        assert!(plan5.items[2].damage.covers_rect(small_rect));
    }

    #[test]
    fn damage_above_blur_outside_effect_rect_does_not_trigger_blur_or_cascade_to_neighbor_tile() {
        let bounds = RectI::new(0, 0, 300, 200).unwrap();
        // padding = 4 * 1 * 4 = 16
        let blur_style = crate::render::BlurVisualStyle { radius: 4, passes: 1 };
        let make_blur_elem = |rect: RectI| super::super::RecordedFrameElement::Effect {
            phase: crate::render::FramePhase::UnderWindow,
            element: crate::render::EffectElement::WindowBlurBackdrop {
                ring: crate::render::RoundedRing {
                    outer: clip(rect.x, rect.y, rect.width, rect.height, 0),
                    inner: clip(rect.x, rect.y, rect.width, rect.height, 0),
                },
                style: blur_style,
                alpha: u8::MAX,
            },
        };

        // Case A: 6px gap, 16px padding, opaque-bordered Tile 1 (no WindowBlurBackdrop) + blurred Tile 2.
        {
            let mut core = super::super::output_pipeline::OutputPipelineCore::new();
            let tile1_rect = RectI::new(10, 20, 100, 100).unwrap();
            let tile2_rect = RectI::new(116, 20, 100, 100).unwrap();
            let padded_rect2 = RectI::new(100, 4, 132, 132).unwrap();
            let make_case_a = |tile1_damage: Option<RectI>| {
                let mut wallpaper =
                    item(1, bounds, u8::MAX, super::super::SceneItemMask::None, bounds);
                wallpaper.damage = DamageRegion::new();
                wallpaper.opaque = true;
                wallpaper.opaque_region = DamageRegion::from_rect(bounds);

                let mut tile1 =
                    item(2, tile1_rect, u8::MAX, super::super::SceneItemMask::None, tile1_rect);
                tile1.damage = tile1_damage
                    .map(DamageRegion::from_rect)
                    .unwrap_or_default();

                let mut tile2 =
                    item(3, tile2_rect, u8::MAX, super::super::SceneItemMask::None, tile2_rect);
                tile2.damage = DamageRegion::new();

                let elements = vec![
                    super::super::RecordedFrameElement::Texture {
                        phase: crate::render::FramePhase::Content,
                        item_index: 0,
                    },
                    make_blur_elem(tile2_rect),
                    super::super::RecordedFrameElement::Texture {
                        phase: crate::render::FramePhase::Content,
                        item_index: 2,
                    },
                    super::super::RecordedFrameElement::Texture {
                        phase: crate::render::FramePhase::Content,
                        item_index: 1,
                    },
                ];
                (vec![wallpaper, tile1, tile2], elements)
            };

            for _ in 0..2 {
                let (items, elems) = make_case_a(None);
                let plan = build_frame_plan_with_core(
                    bounds,
                    bounds,
                    false,
                    &mut core,
                    items,
                    Vec::new(),
                    elems,
                    None,
                    false,
                    false,
                    false,
                    false,
                    false,
                );
                submit_composited_and_flip(&mut core, plan);
            }

            // Damage on Tile 1 inside padded_rect2 (100..232) and outside tile2_rect (116..216).
            let tile1_hit = RectI::new(102, 40, 6, 20).unwrap();
            assert!(padded_rect2.intersection(tile1_hit).is_some());
            assert!(tile2_rect.intersection(tile1_hit).is_none());
            let (items3, elems3) = make_case_a(Some(tile1_hit));
            let plan3 = build_frame_plan_with_core(
                bounds,
                bounds,
                false,
                &mut core,
                items3,
                Vec::new(),
                elems3,
                None,
                false,
                false,
                false,
                false,
                false,
            );
            assert!(!plan3.history_damage.intersects_rect(tile2_rect));
            assert!(!plan3.damage.intersects_rect(tile2_rect));
            assert!(plan3.history_damage.covers_rect(tile1_hit));
            assert!(plan3.damage.covers_rect(tile1_hit));
        }

        // Case B: 20px gap, 16px padding on both tiles (margins overlap in 114..126, while
        // padded_rect1 0..126 stays outside Tile 2's effect_rect 130..230).
        {
            let mut core = super::super::output_pipeline::OutputPipelineCore::new();
            let tile1_rect = RectI::new(10, 20, 100, 100).unwrap();
            let tile2_rect = RectI::new(130, 20, 100, 100).unwrap();
            let padded_rect1 = RectI::new(0, 4, 126, 132).unwrap();
            let make_case_b = |tile1_damage: Option<RectI>| {
                let mut wallpaper =
                    item(1, bounds, u8::MAX, super::super::SceneItemMask::None, bounds);
                wallpaper.damage = DamageRegion::new();
                wallpaper.opaque = true;
                wallpaper.opaque_region = DamageRegion::from_rect(bounds);

                let mut tile1 =
                    item(2, tile1_rect, u8::MAX, super::super::SceneItemMask::None, tile1_rect);
                tile1.damage = tile1_damage
                    .map(DamageRegion::from_rect)
                    .unwrap_or_default();

                let mut tile2 =
                    item(3, tile2_rect, u8::MAX, super::super::SceneItemMask::None, tile2_rect);
                tile2.damage = DamageRegion::new();

                let elements = vec![
                    super::super::RecordedFrameElement::Texture {
                        phase: crate::render::FramePhase::Content,
                        item_index: 0,
                    },
                    make_blur_elem(tile2_rect),
                    super::super::RecordedFrameElement::Texture {
                        phase: crate::render::FramePhase::Content,
                        item_index: 2,
                    },
                    make_blur_elem(tile1_rect),
                    super::super::RecordedFrameElement::Texture {
                        phase: crate::render::FramePhase::Content,
                        item_index: 1,
                    },
                ];
                (vec![wallpaper, tile1, tile2], elements)
            };

            for _ in 0..2 {
                let (items, elems) = make_case_b(None);
                let plan = build_frame_plan_with_core(
                    bounds,
                    bounds,
                    false,
                    &mut core,
                    items,
                    Vec::new(),
                    elems,
                    None,
                    false,
                    false,
                    false,
                    false,
                    false,
                );
                submit_composited_and_flip(&mut core, plan);
            }

            let (items3, elems3) = make_case_b(Some(tile1_rect));
            let plan3 = build_frame_plan_with_core(
                bounds,
                bounds,
                false,
                &mut core,
                items3,
                Vec::new(),
                elems3,
                None,
                false,
                false,
                false,
                false,
                false,
            );
            assert_eq!(plan3.history_damage.rects(), &[tile1_rect]);
            assert!(plan3.damage.covers_rect(padded_rect1));
            assert!(!plan3.damage.intersects_rect(tile2_rect));
        }
    }

    #[test]
    fn cull_occluded_elements_drops_covered_wallpaper_enabling_sole_fullscreen_scanout() {
        let mut core = super::super::output_pipeline::OutputPipelineCore::new();
        let bounds = RectI::new(0, 0, 400, 300).unwrap();
        let fb_id = Resolved::new(
            ClientId::from_raw(1),
            crate::protocol_generated::WpPresentationFeedbackId::from(77u32),
            ObjectId::from(77usize),
        );

        let mut wallpaper = item(1, bounds, u8::MAX, super::super::SceneItemMask::None, bounds);
        wallpaper.opaque = true;
        wallpaper.opaque_region = DamageRegion::from_rect(bounds);
        wallpaper.presentation_feedbacks.push(
            crate::wayland_objects::wl_surface::SurfacePresentationFeedback {
                feedback: fb_id,
                version: 1,
                output_id: None,
            },
        );

        let mut fullscreen = item(2, bounds, u8::MAX, super::super::SceneItemMask::None, bounds);
        fullscreen.opaque = true;
        fullscreen.opaque_region = DamageRegion::from_rect(bounds);
        fullscreen.scanout_candidate = true;

        let elements = vec![
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 0,
            },
            super::super::RecordedFrameElement::Effect {
                phase: crate::render::FramePhase::UnderWindow,
                element: crate::render::EffectElement::WindowShadow {
                    clip: clip(20, 20, 100, 80, 4),
                    style: crate::render::ShadowVisualStyle {
                        radius: 12,
                        offset_x: 0,
                        offset_y: 4,
                        color: crate::config::RgbaColor::new(0, 0, 0, 128).into(),
                        power: crate::config::ShadowPower::DEFAULT,
                    },
                    alpha: u8::MAX,
                },
            },
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 1,
            },
        ];

        let plan = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            vec![wallpaper, fullscreen],
            Vec::new(),
            elements,
            None,
            false,
            false,
            false,
            false,
            false,
        );

        assert_eq!(plan.items.len(), 1);
        assert_eq!(plan.items[0].state.surface_key, Some(surface_key(2)));
        assert!(plan.effects.is_empty());
        assert_eq!(plan.scanout_candidate, Some(surface_key(2)));
        assert!(plan.presentation_feedbacks.is_empty());
        assert_eq!(
            plan.culled_presentation_feedbacks,
            vec![super::super::SubmissionPresentationFeedback {
                feedback: fb_id,
                version: 1,
                surface: Some(surface_key(1)),
            }]
        );
    }

    #[test]
    fn cull_occluded_elements_preserves_backdrop_behind_visible_blur() {
        let bounds = RectI::new(0, 0, 400, 300).unwrap();
        let blur_rect = RectI::new(100, 100, 40, 40).unwrap();
        let blur_style = crate::render::BlurVisualStyle { radius: 2, passes: 1 };
        // Covers the top half of `blur_rect` (y = 100..120) and sits inside `padded_rect` (92..148).
        let top_half = RectI::new(92, 92, 56, 28).unwrap();

        let make_blur = || super::super::RecordedFrameElement::Effect {
            phase: crate::render::FramePhase::UnderWindow,
            element: crate::render::EffectElement::WindowBlurBackdrop {
                ring: crate::render::RoundedRing {
                    outer: clip(blur_rect.x, blur_rect.y, blur_rect.width, blur_rect.height, 0),
                    inner: clip(blur_rect.x, blur_rect.y, blur_rect.width, blur_rect.height, 0),
                },
                style: blur_style,
                alpha: u8::MAX,
            },
        };

        // 1. `partial_occluder` covers 100% of `wallpaper` (`top_half`), yet `blur` remains visible
        // at y = 120..140 and subtracts `padded_rect` from `occluded`, preserving `wallpaper`.
        let mut wallpaper = item(1, top_half, u8::MAX, super::super::SceneItemMask::None, top_half);
        wallpaper.opaque = true;
        wallpaper.opaque_region = DamageRegion::from_rect(top_half);

        let mut partial_occluder =
            item(2, top_half, u8::MAX, super::super::SceneItemMask::None, top_half);
        partial_occluder.opaque = true;
        partial_occluder.opaque_region = DamageRegion::from_rect(top_half);

        let mut items_visible_blur = vec![wallpaper, partial_occluder];
        let mut elems_visible_blur = vec![
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 0,
            },
            make_blur(),
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 1,
            },
        ];
        let culled =
            super::cull_occluded_elements(bounds, &mut items_visible_blur, &mut elems_visible_blur);
        assert!(culled.is_empty());
        assert_eq!(items_visible_blur.len(), 2);
        assert_eq!(elems_visible_blur.len(), 3);

        // 2. When an opaque fullscreen item covers the blur completely, both blur and wallpaper are culled.
        let mut wallpaper2 =
            item(1, top_half, u8::MAX, super::super::SceneItemMask::None, top_half);
        wallpaper2.opaque = true;
        wallpaper2.opaque_region = DamageRegion::from_rect(top_half);

        let mut fullscreen = item(4, bounds, u8::MAX, super::super::SceneItemMask::None, bounds);
        fullscreen.opaque = true;
        fullscreen.opaque_region = DamageRegion::from_rect(bounds);

        let mut items_covered_blur = vec![wallpaper2, fullscreen];
        let mut elems_covered_blur = vec![
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 0,
            },
            make_blur(),
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 1,
            },
        ];
        let culled2 =
            super::cull_occluded_elements(bounds, &mut items_covered_blur, &mut elems_covered_blur);
        assert!(culled2.is_empty());
        assert_eq!(items_covered_blur.len(), 1);
        assert_eq!(items_covered_blur[0].state.surface_key, Some(surface_key(4)));
        assert_eq!(elems_covered_blur.len(), 1);
    }

    #[test]
    fn cull_occluded_elements_keeps_items_beneath_translucent_fullscreen() {
        let mut core = super::super::output_pipeline::OutputPipelineCore::new();
        let bounds = RectI::new(0, 0, 400, 300).unwrap();

        let mut wallpaper = item(1, bounds, u8::MAX, super::super::SceneItemMask::None, bounds);
        wallpaper.opaque = true;
        wallpaper.opaque_region = DamageRegion::from_rect(bounds);

        let mut fullscreen = item(2, bounds, u8::MAX, super::super::SceneItemMask::None, bounds);
        fullscreen.opaque = false;
        fullscreen.opaque_region = DamageRegion::new();
        fullscreen.scanout_candidate = true;

        let elements = vec![
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 0,
            },
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 1,
            },
        ];

        let plan = build_frame_plan_with_core(
            bounds,
            bounds,
            false,
            &mut core,
            vec![wallpaper, fullscreen],
            Vec::new(),
            elements,
            None,
            false,
            false,
            false,
            false,
            false,
        );

        assert_eq!(plan.items.len(), 2);
        assert_eq!(plan.scanout_candidate, None);
        assert!(plan.culled_presentation_feedbacks.is_empty());
    }

    #[test]
    fn cull_occluded_elements_remaps_texture_indices_correctly() {
        let bounds = RectI::new(0, 0, 400, 300).unwrap();
        let rect0 = RectI::new(10, 10, 100, 100).unwrap();
        let rect1 = RectI::new(10, 10, 100, 100).unwrap();
        let rect2 = RectI::new(200, 10, 50, 50).unwrap();

        let item0 = item(1, rect0, u8::MAX, super::super::SceneItemMask::None, rect0);
        let mut item1 = item(2, rect1, u8::MAX, super::super::SceneItemMask::None, rect1);
        item1.opaque = true;
        item1.opaque_region = DamageRegion::from_rect(rect1);
        let item2 = item(3, rect2, u8::MAX, super::super::SceneItemMask::None, rect2);

        let mut items = vec![item0, item1, item2];
        let mut elements = vec![
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 0,
            },
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 1,
            },
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Overlay,
                item_index: 2,
            },
        ];

        let culled = super::cull_occluded_elements(bounds, &mut items, &mut elements);
        assert!(culled.is_empty());
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].state.surface_key, Some(surface_key(2)));
        assert_eq!(items[1].state.surface_key, Some(surface_key(3)));
        assert_eq!(
            elements,
            vec![
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Content,
                    item_index: 0,
                },
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Overlay,
                    item_index: 1,
                },
            ]
        );
    }

    #[test]
    fn gpu_supersample_preserves_contents_and_emits_partial_damage() {
        let mut core = super::super::output_pipeline::OutputPipelineCore::new();
        // 1.5x output: 3840x2160 physical -> 5120x2880 2x render bounds.
        let render_bounds = RectI::new(0, 0, 5120, 2880).unwrap();
        let crtc_bounds = RectI::new(0, 0, 3840, 2160).unwrap();
        let make_frame = |damage: RectI| {
            let win = item(1, render_bounds, u8::MAX, super::super::SceneItemMask::None, damage);
            let elements = vec![super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 0,
            }];
            (vec![win], elements)
        };

        // Frame 1: initial full frame warms buffer 0.
        let (items1, elems1) = make_frame(render_bounds);
        let plan1 = build_frame_plan_with_core(
            render_bounds,
            crtc_bounds,
            false,
            &mut core,
            items1,
            Vec::new(),
            elems1,
            None,
            false,
            false,
            true,
            false,
            false,
        );
        assert!(!plan1.preserve_contents);
        submit_composited_and_flip(&mut core, plan1);

        // Frame 2: small damage rect warms buffer 1 without recording full history_damage.
        let rect_a = RectI::new(200, 150, 20, 20).unwrap();
        let (items2, elems2) = make_frame(rect_a);
        let plan2 = build_frame_plan_with_core(
            render_bounds,
            crtc_bounds,
            false,
            &mut core,
            items2,
            Vec::new(),
            elems2,
            None,
            false,
            false,
            true,
            false,
            false,
        );
        assert!(!plan2.preserve_contents);
        submit_composited_and_flip(&mut core, plan2);

        // Frame 3: small damage rect preserves contents and emits partial halo-expanded damage.
        let rect_b = RectI::new(400, 300, 40, 40).unwrap();
        let (items3, elems3) = make_frame(rect_b);
        let plan3 = build_frame_plan_with_core(
            render_bounds,
            crtc_bounds,
            false,
            &mut core,
            items3,
            Vec::new(),
            elems3,
            None,
            false,
            false,
            true,
            false,
            false,
        );
        assert!(plan3.preserve_contents);
        let ss = plan3
            .supersample_damage
            .as_ref()
            .expect("supersample_damage");
        assert!(!ss.phys_damage.is_empty());
        assert!(!ss.phys_damage.covers_rect(crtc_bounds));
        assert!(!ss.scene_damage.covers_rect(render_bounds));
        assert_eq!(plan3.damage, ss.scene_damage);
    }

    #[test]
    fn rounded_clip_subtracts_four_corner_squares_and_clamps_to_outer_rect() {
        let outer = RectI::new(10, 20, 100, 80).unwrap();
        let radius = 10;
        let side = radius + super::ROUNDED_OCCLUSION_AA_MARGIN_PX;
        let root_clip = clip(outer.x, outer.y, outer.width, outer.height, radius);
        let overhanging = RectI::new(0, 10, 130, 110).unwrap();

        for mask in [
            super::super::SceneItemMask::RoundedClip { clip: root_clip },
            super::super::SceneItemMask::RoundedClipUnderBorder { clip: root_clip },
            super::super::SceneItemMask::CornerRoundedClip { clip: root_clip },
        ] {
            let mut region = DamageRegion::from_rect(overhanging);
            super::clip_opaque_region_for_mask(&mut region, &mask);

            // Clamped strictly inside `outer_rect`.
            for rect in region.rects() {
                assert!(outer.contains(rect.x, rect.y));
                assert!(rect.x2() <= outer.x2());
                assert!(rect.y2() <= outer.y2());
            }
            // All four `(r + 1) x (r + 1)` corner AA squares are excluded.
            let tl = RectI::new(outer.x, outer.y, side, side).unwrap();
            let tr = RectI::new(outer.x2() - side, outer.y, side, side).unwrap();
            let bl = RectI::new(outer.x, outer.y2() - side, side, side).unwrap();
            let br = RectI::new(outer.x2() - side, outer.y2() - side, side, side).unwrap();
            for corner in [tl, tr, bl, br] {
                assert!(!region.intersects_rect(corner));
            }
            // Interior center and non-corner edge strips remain opaque.
            assert!(region.covers_rect(
                RectI::new(outer.x + side, outer.y, outer.width - 2 * side, outer.height).unwrap()
            ));
            assert!(region.covers_rect(
                RectI::new(outer.x, outer.y + side, outer.width, outer.height - 2 * side).unwrap()
            ));
            assert!(region.rects().len() <= MAX_DAMAGE_RECTS);
        }

        // Tiny window where `width <= 2 * (r + 1)` and `height <= 2 * (r + 1)` becomes empty.
        let tiny = clip(0, 0, 20, 20, 12);
        let mut tiny_region = DamageRegion::from_rect(tiny.outer_rect);
        super::clip_opaque_region_for_mask(
            &mut tiny_region,
            &super::super::SceneItemMask::RoundedClip { clip: tiny },
        );
        assert!(tiny_region.is_empty());

        // Zero-radius rounded clip only clamps to `outer_rect`.
        let sharp = clip(10, 20, 50, 40, 0);
        let mut sharp_region = DamageRegion::from_rect(overhanging);
        super::clip_opaque_region_for_mask(
            &mut sharp_region,
            &super::super::SceneItemMask::RoundedClip { clip: sharp },
        );
        assert_eq!(sharp_region.rects(), &[sharp.outer_rect]);

        // FrameRing clears `opaque_region`.
        let mut ring_region = DamageRegion::from_rect(outer);
        super::clip_opaque_region_for_mask(
            &mut ring_region,
            &super::super::SceneItemMask::FrameRing {
                ring: crate::render::RoundedRing { outer: root_clip, inner: root_clip },
            },
        );
        assert!(ring_region.is_empty());
    }

    #[test]
    fn rounded_window_culls_covered_interior_items_and_subtracts_visible_damage() {
        for scale in [
            crate::state::FractionalScale::ONE,
            crate::state::FractionalScale::try_from_f64(1.5).unwrap(),
        ] {
            let mut core = super::super::output_pipeline::OutputPipelineCore::new();
            let logical_bounds = RectI::new(0, 0, 800, 600).unwrap();
            let physical_bounds = logical_bounds.scaled(scale).unwrap();
            let win_bounds = RectI::new(100, 100, 400, 300).unwrap();
            let covered_bounds = RectI::new(150, 150, 300, 200).unwrap();
            let radius = 12;

            let mut wallpaper =
                item(1, logical_bounds, u8::MAX, super::super::SceneItemMask::None, logical_bounds);
            wallpaper.opaque = true;
            wallpaper.opaque_region = DamageRegion::from_rect(logical_bounds);

            let mut covered =
                item(2, covered_bounds, u8::MAX, super::super::SceneItemMask::None, covered_bounds);
            covered.opaque = true;
            covered.opaque_region = DamageRegion::from_rect(covered_bounds);

            let win_mask = super::super::SceneItemMask::RoundedClip {
                clip: clip(win_bounds.x, win_bounds.y, win_bounds.width, win_bounds.height, radius),
            };
            let mut rounded = item(3, win_bounds, u8::MAX, win_mask, win_bounds);
            rounded.opaque = true;
            rounded.opaque_region = DamageRegion::from_rect(win_bounds);

            let mut items = vec![wallpaper, covered, rounded];
            super::super::scale_scene_items(&mut items, scale);

            let phys_win = items[2].state.bounds;
            let phys_radius = match items[2].mask {
                super::super::SceneItemMask::RoundedClip { clip } => clip.corner_radius,
                _ => unreachable!(),
            };
            let side = phys_radius + super::ROUNDED_OCCLUSION_AA_MARGIN_PX;

            let elements = vec![
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Content,
                    item_index: 0,
                },
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Content,
                    item_index: 1,
                },
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Content,
                    item_index: 2,
                },
            ];

            let plan = build_frame_plan_with_core(
                physical_bounds,
                physical_bounds,
                false,
                &mut core,
                items,
                Vec::new(),
                elements,
                None,
                false,
                false,
                false,
                false,
                false,
            );

            // Interior covered item is culled; wallpaper and rounded window remain.
            assert_eq!(plan.items.len(), 2);
            assert_eq!(plan.items[0].state.surface_key, Some(surface_key(1)));
            assert_eq!(plan.items[1].state.surface_key, Some(surface_key(3)));

            // Wallpaper damage excludes the interior of the rounded window, while preserving
            // both outside pixels and the 4 physical `(r + 1) x (r + 1)` AA corner squares.
            let wp_damage = &plan.items[0].damage;
            let interior = RectI::new(
                phys_win.x + side,
                phys_win.y + side,
                phys_win.width - 2 * side,
                phys_win.height - 2 * side,
            )
            .unwrap();
            assert!(!wp_damage.intersects_rect(interior));
            let tl_corner = RectI::new(phys_win.x, phys_win.y, side, side).unwrap();
            let br_corner =
                RectI::new(phys_win.x2() - side, phys_win.y2() - side, side, side).unwrap();
            assert!(wp_damage.covers_rect(tl_corner));
            assert!(wp_damage.covers_rect(br_corner));
        }
    }

    #[test]
    fn rounded_clip_preserves_partial_csd_opaque_region_and_skips_translucent_windows() {
        let mut core = super::super::output_pipeline::OutputPipelineCore::new();
        let output_bounds = RectI::new(0, 0, 800, 600).unwrap();
        let win_bounds = RectI::new(100, 100, 400, 300).unwrap();
        // Partial CSD opaque region: translucent 40px headerbar at top, opaque body below.
        let body_opaque = RectI::new(100, 140, 400, 260).unwrap();
        let behind_header = RectI::new(150, 110, 100, 20).unwrap();
        let behind_body = RectI::new(150, 180, 100, 100).unwrap();

        let item_header =
            item(1, behind_header, u8::MAX, super::super::SceneItemMask::None, behind_header);
        let item_body =
            item(2, behind_body, u8::MAX, super::super::SceneItemMask::None, behind_body);
        let csd_mask = super::super::SceneItemMask::RoundedClipUnderBorder {
            clip: clip(win_bounds.x, win_bounds.y, win_bounds.width, win_bounds.height, 10),
        };
        let mut csd_win = item(3, win_bounds, u8::MAX, csd_mask, win_bounds);
        csd_win.opaque = true;
        csd_win.opaque_region = DamageRegion::from_rect(body_opaque);

        let elements = (0..3)
            .map(|item_index| super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index,
            })
            .collect();
        let plan = build_frame_plan_with_core(
            output_bounds,
            output_bounds,
            false,
            &mut core,
            vec![item_header, item_body, csd_win],
            Vec::new(),
            elements,
            None,
            false,
            false,
            false,
            false,
            false,
        );

        // Item behind translucent CSD headerbar survives; item behind opaque body is culled.
        assert_eq!(plan.items.len(), 2);
        assert_eq!(plan.items[0].state.surface_key, Some(surface_key(1)));
        assert_eq!(plan.items[1].state.surface_key, Some(surface_key(3)));

        // Verify `push_scene_items_from_snapshots_with` preserves opaque_region for opaque
        // rounded windows across all 3 WindowClip variants and clears it when translucent.
        let mut state = crate::test_support::state_for_tests();
        let obj_id = state.insert_object(crate::wayland_objects::wl_surface::WlSurface::new(
            WlSurfaceId::from(10u32),
            ClientId::from_raw(1),
            6,
        ));
        let key = Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(10u32), obj_id);
        state
            .objects
            .try_ref_object_mut::<crate::wayland_objects::wl_surface::WlSurface>(obj_id)
            .unwrap()
            .test_map(ObjectId::from(100usize), 100, 100, 400, 300);
        let mut snaps = Vec::new();
        super::super::collect_surface_snapshots(&mut state, key, 0, 0, true, &mut snaps);
        let mut snap = snaps.pop().expect("mapped snapshot");
        snap.opaque_region = DamageRegion::from_rect(body_opaque);

        let frame_clip = crate::render::WindowClip::Frame(clip(100, 100, 400, 300, 10));
        let corner_clip = crate::render::WindowClip::Corners(clip(100, 100, 400, 300, 10));
        for (root_clip, under_border, alpha, mult, expected_opaque) in [
            (Some(frame_clip), false, u8::MAX, u32::MAX, true),
            (Some(frame_clip), true, u8::MAX, u32::MAX, true),
            (Some(corner_clip), false, u8::MAX, u32::MAX, true),
            (Some(frame_clip), false, 200, u32::MAX, false),
            (Some(frame_clip), false, u8::MAX, u32::MAX / 2, false),
        ] {
            let mut s = snap.clone();
            s.alpha_multiplier = mult;
            let mut collected = Vec::new();
            super::super::push_scene_items_from_snapshots_with(
                &mut collected,
                &mut state.objects,
                output_bounds,
                vec![s],
                false,
                root_clip,
                under_border,
                alpha,
                None,
                crate::state::FractionalScale::ONE,
                crate::state::FractionalScale::ONE,
                None,
                false,
                None,
                false,
                false,
                |_| None,
                |_, _| Some(crate::render::inert_texture()),
                |_, _| false,
                |_| false,
                false,
            );
            assert_eq!(collected.len(), 1);
            assert_eq!(collected[0].opaque, expected_opaque);
            if expected_opaque {
                assert_eq!(collected[0].opaque_region.rects(), &[body_opaque]);
            } else {
                assert!(collected[0].opaque_region.is_empty());
            }
        }
    }

    #[test]
    fn fullscreen_scaled_direct_scanout_emits_crtc_bounds_when_gpu_supersample_active() {
        let mut core = super::super::output_pipeline::OutputPipelineCore::new();
        let output_bounds = RectI::new(0, 0, 2880, 1800).unwrap();
        let direct_scanout_bounds = RectI::new(0, 0, 1920, 1200).unwrap();

        let fd = std::os::fd::OwnedFd::from(std::fs::File::open("/dev/null").unwrap());
        let dmabuf = crate::dmabuf::DmaBuf {
            id: crate::dmabuf::DmaBufId::next(),
            width: 1280,
            height: 800,
            format: super::super::XRGB8888,
            modifier: super::super::Modifier::LINEAR,
            planes: Box::new([crate::dmabuf::DmaBufPlane { offset: 0, stride: 1280 * 4, fd }]),
            sampling_device: None,
        };
        let mut fullscreen =
            item(1, output_bounds, u8::MAX, super::super::SceneItemMask::None, output_bounds);
        fullscreen.opaque = true;
        fullscreen.opaque_region = DamageRegion::from_rect(output_bounds);
        fullscreen.scanout_candidate = true;
        fullscreen.scanout_buffer =
            Some(crate::buffer_content::BufferContent::new_dmabuf(dmabuf, false, false));

        let elements = vec![super::super::RecordedFrameElement::Texture {
            phase: crate::render::FramePhase::Content,
            item_index: 0,
        }];

        let plan = build_frame_plan_with_core(
            output_bounds,
            direct_scanout_bounds,
            false,
            &mut core,
            vec![fullscreen],
            Vec::new(),
            elements,
            None,
            false,
            false,
            true,
            false,
            false,
        );

        assert_eq!(plan.scanout_candidate, Some(surface_key(1)));
        let pending = plan
            .direct_scanout
            .expect("gpu_supersample_active must still emit fullscreen scaled direct scanout");
        assert_eq!(pending.bounds, direct_scanout_bounds);
        assert!(plan.supersample_damage.is_some());
    }

    #[test]
    fn transparent_cutout_damage_bounds_and_non_blur() {
        let output_bounds = RectI::new(0, 0, 1920, 1080).unwrap();
        let cutout_rect = RectI::new(100, 80, 640, 480).unwrap();
        let cutout_clip = clip(100, 80, 640, 480, 12);
        for grow_under_border in [false, true] {
            let cutout = crate::render::EffectElement::TransparentCutout {
                clip: cutout_clip,
                grow_under_border,
            };
            assert_eq!(super::effect_damage_bounds(&cutout), Some(cutout_rect));
            assert_eq!(super::blur_padded_bounds(&cutout, output_bounds), None);
        }
    }

    fn make_dmabuf_buffer_with_format(
        format: &'static super::super::Format,
    ) -> std::rc::Rc<crate::buffer_content::BufferContent> {
        let open_null = || std::os::fd::OwnedFd::from(std::fs::File::open("/dev/null").unwrap());
        let stride = 1280 * format.bpp.max(1);
        let planes: Box<[crate::dmabuf::DmaBufPlane]> = match format.kind {
            super::super::FormatKind::Yuv { planes: 2, .. } => Box::new([
                crate::dmabuf::DmaBufPlane { offset: 0, stride, fd: open_null() },
                crate::dmabuf::DmaBufPlane { offset: stride * 720, stride, fd: open_null() },
            ]),
            _ => Box::new([crate::dmabuf::DmaBufPlane { offset: 0, stride, fd: open_null() }]),
        };
        let dmabuf = crate::dmabuf::DmaBuf {
            id: crate::dmabuf::DmaBufId::next(),
            width: 1280,
            height: 720,
            format,
            modifier: super::super::Modifier::LINEAR,
            planes,
            sampling_device: None,
        };
        crate::buffer_content::BufferContent::new_dmabuf(dmabuf, false, false)
    }

    fn make_dmabuf_buffer() -> std::rc::Rc<crate::buffer_content::BufferContent> {
        make_dmabuf_buffer_with_format(super::super::XRGB8888)
    }

    fn submit_underlay_and_flip(
        core: &mut super::super::output_pipeline::OutputPipelineCore,
        underlay_identity: (super::super::SurfaceKey, RectI),
        overlay: Option<&super::super::UnderlayOverlayPlan>,
        buffer_index: usize,
        surface_revisions: Vec<(super::super::SurfaceKey, u64)>,
    ) {
        let id = core.allocate_submission_id();
        let submission = super::super::OutputSubmission {
            id,
            output_id: None,
            scene: Vec::new(),
            in_frame_surfaces: Vec::new(),
            surface_revisions,
            presentation_feedbacks: Vec::new(),
            zero_copy: false,
            effects: Vec::new(),
            scene_build_duration: std::time::Duration::ZERO,
            render_submit_duration: std::time::Duration::ZERO,
            commit_duration: std::time::Duration::ZERO,
            submitted_at: std::time::Instant::now(),
            protected: false,
            async_flip: false,
        };
        let overlay_redraw = overlay.map(|plan| super::super::UnderlayOverlayRedraw {
            buffer_index,
            damage: plan.history_damage.clone(),
            scene: plan.scene.clone(),
            effects: plan.effects.clone(),
        });
        core.mark_frame_submitted(super::super::SubmittedFrame::Underlay {
            submission,
            underlay_identity,
            underlay_scanout: None,
            overlay_redraw,
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
        });
        assert!(core.finish_page_flip(id).is_some());
    }

    #[test]
    fn underlay_cutout_rejects_oversized_clip_and_frame_ring() {
        let bounds = RectI::new(100, 80, 640, 480).unwrap();
        let full_clip = clip(100, 80, 640, 480, 12);
        let inset_clip = clip(110, 90, 620, 460, 12);
        let oversized_clip = clip(90, 80, 660, 480, 12);

        assert_eq!(
            underlay_cutout_for_item(bounds, &super::super::SceneItemMask::None),
            Some((RootSurfaceClip::new(bounds, 0, crate::config::RoundingPower::DEFAULT), false,))
        );
        assert_eq!(
            underlay_cutout_for_item(
                bounds,
                &super::super::SceneItemMask::RoundedClip { clip: inset_clip }
            ),
            Some((inset_clip, false))
        );
        assert_eq!(
            underlay_cutout_for_item(
                bounds,
                &super::super::SceneItemMask::RoundedClip { clip: oversized_clip }
            ),
            None
        );
        assert_eq!(
            underlay_cutout_for_item(
                bounds,
                &super::super::SceneItemMask::RoundedClipUnderBorder { clip: full_clip }
            ),
            Some((full_clip, true))
        );
        assert_eq!(
            underlay_cutout_for_item(
                bounds,
                &super::super::SceneItemMask::RoundedClipUnderBorder { clip: oversized_clip }
            ),
            None
        );
        assert_eq!(
            underlay_cutout_for_item(
                bounds,
                &super::super::SceneItemMask::CornerRoundedClip { clip: full_clip }
            ),
            Some((full_clip, false))
        );
        assert_eq!(
            underlay_cutout_for_item(
                bounds,
                &super::super::SceneItemMask::CornerRoundedClip { clip: inset_clip }
            ),
            None
        );
        assert_eq!(
            underlay_cutout_for_item(
                bounds,
                &super::super::SceneItemMask::FrameRing {
                    ring: crate::render::RoundedRing { outer: full_clip, inner: inset_clip },
                }
            ),
            None
        );
    }

    #[test]
    fn select_underlay_candidate_prefers_active_window_and_rejects_blur_or_small_area() {
        let output_bounds = RectI::new(0, 0, 1000, 1000).unwrap();
        let mut core = super::super::output_pipeline::OutputPipelineCore::new();

        // Exact 25% area (500x500 = 250_000 out of 1_000_000) passes; 499x500 fails.
        let mut small = item(
            1,
            RectI::new(0, 0, 499, 500).unwrap(),
            u8::MAX,
            super::super::SceneItemMask::None,
            RectI::new(0, 0, 499, 500).unwrap(),
        );
        small.underlay_candidate = true;
        small.underlay_buffer = Some(make_dmabuf_buffer());

        let mut exact_quarter = item(
            2,
            RectI::new(0, 0, 500, 500).unwrap(),
            u8::MAX,
            super::super::SceneItemMask::None,
            RectI::new(0, 0, 500, 500).unwrap(),
        );
        exact_quarter.underlay_candidate = true;
        exact_quarter.underlay_buffer = Some(make_dmabuf_buffer());

        assert_eq!(
            select_underlay_candidate_index(output_bounds, &[small.clone()], &[], &core, true),
            None
        );
        assert_eq!(
            select_underlay_candidate_index(
                output_bounds,
                &[small, exact_quarter.clone()],
                &[],
                &core,
                true,
            ),
            Some(1)
        );

        // Offscreen or FrameRing or blur-overlapping candidates are rejected.
        let mut offscreen = exact_quarter.clone();
        offscreen.state.bounds = RectI::new(600, 0, 500, 500).unwrap();
        let mut frame_ring = exact_quarter.clone();
        frame_ring.state.mask = super::super::SceneItemMask::FrameRing {
            ring: crate::render::RoundedRing {
                outer: clip(0, 0, 500, 500, 8),
                inner: clip(4, 4, 492, 492, 6),
            },
        };
        assert_eq!(
            select_underlay_candidate_index(
                output_bounds,
                &[offscreen, frame_ring],
                &[],
                &core,
                true,
            ),
            None
        );
        assert_eq!(
            select_underlay_candidate_index(
                output_bounds,
                &[exact_quarter.clone()],
                &[true],
                &core,
                true,
            ),
            None
        );

        // Missing underlay_buffer is rejected when require_buffer == true, allowed when false.
        let mut no_buf = exact_quarter.clone();
        no_buf.underlay_buffer = None;
        assert_eq!(
            select_underlay_candidate_index(output_bounds, &[no_buf.clone()], &[], &core, true),
            None
        );
        assert_eq!(
            select_underlay_candidate_index(output_bounds, &[no_buf], &[], &core, false),
            Some(0)
        );

        // Actively updating smaller window (id 3, 500x500) beats larger idle window (id 4, 800x800).
        let mut active_small = item(
            3,
            RectI::new(0, 0, 500, 500).unwrap(),
            u8::MAX,
            super::super::SceneItemMask::None,
            RectI::new(10, 10, 20, 20).unwrap(),
        );
        active_small.underlay_candidate = true;
        active_small.underlay_buffer = Some(make_dmabuf_buffer());
        active_small.content_revision = 5;

        let mut idle_large = item(
            4,
            RectI::new(200, 200, 800, 800).unwrap(),
            u8::MAX,
            super::super::SceneItemMask::None,
            RectI::new(0, 0, 1, 1).unwrap(),
        );
        idle_large.damage.clear();
        idle_large.underlay_candidate = true;
        idle_large.underlay_buffer = Some(make_dmabuf_buffer());
        idle_large.content_revision = 2;

        // Seed core so id 4 is already the active underlay with matching revision 2.
        // Without preemption, a single active commit on id 3 does NOT steal from id 4.
        submit_underlay_and_flip(
            &mut core,
            (surface_key(4), idle_large.state.bounds),
            None,
            1,
            vec![(surface_key(4), 2)],
        );
        assert_eq!(
            select_underlay_candidate_index(
                output_bounds,
                &[idle_large.clone(), active_small.clone()],
                &[],
                &core,
                true,
            ),
            Some(0)
        );
        core.set_underlay_preempt_surface(Some(surface_key(3)));
        assert_eq!(
            select_underlay_candidate_index(
                output_bounds,
                &[idle_large.clone(), active_small.clone()],
                &[],
                &core,
                true,
            ),
            Some(1)
        );
        core.set_underlay_preempt_surface(None);

        // Once both are idle (damage cleared, revisions match), current underlay (id 3, smaller
        // and lower Z-order at index 0) stays preferred over larger idle window (id 4 at index 1),
        // preventing split-screen flapping on overlay-only frames.
        active_small.damage.clear();
        submit_underlay_and_flip(
            &mut core,
            (surface_key(3), active_small.state.bounds),
            None,
            0,
            vec![(surface_key(3), 5), (surface_key(4), 2)],
        );
        assert_eq!(
            select_underlay_candidate_index(
                output_bounds,
                &[active_small, idle_large],
                &[],
                &core,
                true,
            ),
            Some(0)
        );
    }

    #[test]
    fn compute_blur_above_items_allows_window_blur_behind_and_blocks_blur_above() {
        let output_bounds = RectI::new(0, 0, 1000, 1000).unwrap();
        let core = super::super::output_pipeline::OutputPipelineCore::new();
        let blur_style = crate::render::BlurVisualStyle { radius: 4, passes: 1 };

        let win_a_bounds = RectI::new(0, 0, 500, 500).unwrap();
        let mut win_a =
            item(1, win_a_bounds, u8::MAX, super::super::SceneItemMask::None, win_a_bounds);
        win_a.underlay_candidate = true;
        win_a.underlay_buffer = Some(make_dmabuf_buffer());

        let win_a_backdrop = super::super::RecordedFrameElement::Effect {
            phase: crate::render::FramePhase::UnderWindow,
            element: crate::render::EffectElement::WindowBlurBackdrop {
                ring: crate::render::RoundedRing {
                    outer: clip(0, 0, 500, 500, 0),
                    inner: clip(0, 0, 500, 500, 0),
                },
                style: blur_style,
                alpha: u8::MAX,
            },
        };
        let win_a_texture = super::super::RecordedFrameElement::Texture {
            phase: crate::render::FramePhase::Content,
            item_index: 0,
        };

        // 1. WindowBlurBackdrop behind (UnderWindow) the candidate -> blocked[0] == false (Underlay allowed).
        let blocked_behind = compute_blur_above_items(
            output_bounds,
            std::slice::from_ref(&win_a),
            &[win_a_backdrop.clone(), win_a_texture.clone()],
        );
        assert_eq!(blocked_behind, vec![false]);
        assert_eq!(
            select_underlay_candidate_index(
                output_bounds,
                std::slice::from_ref(&win_a),
                &blocked_behind,
                &core,
                true,
            ),
            Some(0)
        );

        // 2. SurfaceBlurBackdrop after (above) the candidate overlapping its bounds -> blocked[0] == true ("blur").
        let overlap_rect = RectI::new(400, 400, 100, 100).unwrap();
        let overlap_surface_blur = super::super::RecordedFrameElement::Effect {
            phase: crate::render::FramePhase::Overlay,
            element: crate::render::EffectElement::SurfaceBlurBackdrop {
                region: crate::render::BlurRegion {
                    bounds: overlap_rect,
                    rects: std::rc::Rc::from([overlap_rect]),
                },
                style: blur_style,
                alpha: u8::MAX,
            },
        };
        let blocked_above = compute_blur_above_items(
            output_bounds,
            std::slice::from_ref(&win_a),
            &[win_a_backdrop.clone(), win_a_texture.clone(), overlap_surface_blur],
        );
        assert_eq!(blocked_above, vec![true]);
        assert_eq!(
            select_underlay_candidate_index(
                output_bounds,
                std::slice::from_ref(&win_a),
                &blocked_above,
                &core,
                true,
            ),
            None
        );
        assert_eq!(
            diagnose_underlay_rejection(
                output_bounds,
                std::slice::from_ref(&win_a),
                &blocked_above,
            ),
            Some("blur")
        );

        // 3. SurfaceBlurBackdrop above whose padded rect is disjoint from the candidate -> blocked[0] == false.
        let disjoint_rect = RectI::new(600, 600, 100, 100).unwrap();
        let disjoint_surface_blur = super::super::RecordedFrameElement::Effect {
            phase: crate::render::FramePhase::Overlay,
            element: crate::render::EffectElement::SurfaceBlurBackdrop {
                region: crate::render::BlurRegion {
                    bounds: disjoint_rect,
                    rects: std::rc::Rc::from([disjoint_rect]),
                },
                style: blur_style,
                alpha: u8::MAX,
            },
        };
        let blocked_disjoint = compute_blur_above_items(
            output_bounds,
            std::slice::from_ref(&win_a),
            &[win_a_backdrop.clone(), win_a_texture.clone(), disjoint_surface_blur],
        );
        assert_eq!(blocked_disjoint, vec![false]);

        // 4. Two windows: Window A below Window B, where Window B's WindowBlurBackdrop overlaps Window A
        // -> blocked[A] == true and blocked[B] == false.
        let win_b_bounds = RectI::new(400, 0, 500, 500).unwrap();
        let mut win_b =
            item(2, win_b_bounds, u8::MAX, super::super::SceneItemMask::None, win_b_bounds);
        win_b.underlay_candidate = true;
        win_b.underlay_buffer = Some(make_dmabuf_buffer());

        let win_b_backdrop = super::super::RecordedFrameElement::Effect {
            phase: crate::render::FramePhase::UnderWindow,
            element: crate::render::EffectElement::WindowBlurBackdrop {
                ring: crate::render::RoundedRing {
                    outer: clip(400, 0, 500, 500, 0),
                    inner: clip(400, 0, 500, 500, 0),
                },
                style: blur_style,
                alpha: u8::MAX,
            },
        };
        let win_b_texture = super::super::RecordedFrameElement::Texture {
            phase: crate::render::FramePhase::Content,
            item_index: 1,
        };
        let blocked_two = compute_blur_above_items(
            output_bounds,
            &[win_a, win_b],
            &[win_a_backdrop, win_a_texture, win_b_backdrop, win_b_texture],
        );
        assert_eq!(blocked_two, vec![true, false]);
    }

    #[test]
    fn select_underlay_candidate_keeps_current_underlay_on_single_blink_and_switches_on_preempt() {
        let output_bounds = RectI::new(0, 0, 1000, 1000).unwrap();
        let mut core = super::super::output_pipeline::OutputPipelineCore::new();

        let mut win_a = item(
            10,
            RectI::new(0, 0, 600, 600).unwrap(),
            u8::MAX,
            super::super::SceneItemMask::None,
            RectI::new(0, 0, 1, 1).unwrap(),
        );
        win_a.damage.clear();
        win_a.underlay_candidate = true;
        win_a.underlay_buffer = Some(make_dmabuf_buffer());
        win_a.content_revision = 1;

        let mut win_b = item(
            11,
            RectI::new(500, 0, 500, 500).unwrap(),
            u8::MAX,
            super::super::SceneItemMask::None,
            RectI::new(10, 10, 20, 20).unwrap(),
        );
        win_b.underlay_candidate = true;
        win_b.underlay_buffer = Some(make_dmabuf_buffer());
        win_b.content_revision = 2;

        // While idle, feedback selection (require_buffer = false) ignores single-frame
        // `actively_updating`, so a 1 Hz cursor blink in smaller win_b does not flap feedback.
        assert_eq!(
            select_underlay_candidate_index(
                output_bounds,
                &[win_a.clone(), win_b.clone()],
                &[],
                &core,
                false,
            ),
            Some(0)
        );

        // Once win_a is active underlay, a single blink in win_b does not steal underlay or
        // feedback, and `build_frame_plan_with_core` reports win_b as `competing_underlay_commit`.
        submit_underlay_and_flip(
            &mut core,
            (surface_key(10), win_a.state.bounds),
            None,
            0,
            vec![(surface_key(10), 1)],
        );
        assert_eq!(
            select_underlay_candidate_index(
                output_bounds,
                &[win_a.clone(), win_b.clone()],
                &[],
                &core,
                true,
            ),
            Some(0)
        );
        assert_eq!(
            select_underlay_candidate_index(
                output_bounds,
                &[win_a.clone(), win_b.clone()],
                &[],
                &core,
                false,
            ),
            Some(0)
        );
        let elements = vec![
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 0,
            },
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 1,
            },
        ];
        let plan_no_preempt = build_frame_plan_with_core(
            output_bounds,
            output_bounds,
            false,
            &mut core,
            vec![win_a.clone(), win_b.clone()],
            Vec::new(),
            elements.clone(),
            None,
            false,
            false,
            false,
            true,
            false,
        );
        assert_eq!(plan_no_preempt.underlay.as_ref().map(|u| u.surface_key), Some(surface_key(10)));
        assert_eq!(plan_no_preempt.competing_underlay_commit, Some(surface_key(11)));

        // Setting preempt surface to win_b switches both selection and feedback cleanly to win_b.
        core.set_underlay_preempt_surface(Some(surface_key(11)));
        assert_eq!(
            select_underlay_candidate_index(
                output_bounds,
                &[win_a.clone(), win_b.clone()],
                &[],
                &core,
                true,
            ),
            Some(1)
        );
        assert_eq!(
            select_underlay_candidate_index(
                output_bounds,
                &[win_a.clone(), win_b.clone()],
                &[],
                &core,
                false,
            ),
            Some(1)
        );
        let plan_preempt = build_frame_plan_with_core(
            output_bounds,
            output_bounds,
            false,
            &mut core,
            vec![win_a, win_b],
            Vec::new(),
            elements,
            None,
            false,
            false,
            false,
            true,
            false,
        );
        assert_eq!(plan_preempt.underlay.as_ref().map(|u| u.surface_key), Some(surface_key(11)));
        assert_eq!(plan_preempt.competing_underlay_commit, None);
    }

    #[test]
    fn split_scene_for_underlay_emits_cutout_and_zero_overlay_damage_on_content_only_commit() {
        let output_bounds = RectI::new(0, 0, 1920, 1080).unwrap();
        let underlay_bounds = RectI::new(100, 80, 1280, 720).unwrap();
        let cutout_clip = clip(100, 80, 1280, 720, 12);
        let border_ring =
            crate::render::RoundedRing { outer: clip(96, 76, 1288, 728, 14), inner: cutout_clip };
        let border_element = crate::render::EffectElement::WindowBorder {
            ring: border_ring,
            gradient: crate::render::BorderGradient {
                start_color: crate::config::RgbaColor::new(255, 255, 255, 255).into(),
                end_color: crate::config::RgbaColor::new(128, 128, 128, 255).into(),
                angle_degrees: 0,
            },
            alpha: u8::MAX,
        };

        let mut wallpaper =
            item(1, output_bounds, u8::MAX, super::super::SceneItemMask::None, output_bounds);
        wallpaper.damage.clear();

        let mut underlay_win = item(
            2,
            underlay_bounds,
            u8::MAX,
            super::super::SceneItemMask::RoundedClipUnderBorder { clip: cutout_clip },
            underlay_bounds,
        );
        underlay_win.underlay_candidate = true;
        underlay_win.underlay_buffer = Some(make_dmabuf_buffer());

        let mut top_bar = item(
            3,
            RectI::new(0, 0, 1920, 32).unwrap(),
            u8::MAX,
            super::super::SceneItemMask::None,
            RectI::new(0, 0, 1920, 32).unwrap(),
        );
        top_bar.damage.clear();

        let mut sw_cursor = cursor_item(RectI::new(1500, 400, 24, 24).unwrap(), 11);
        sw_cursor.damage.clear();

        let items =
            vec![wallpaper.clone(), underlay_win.clone(), top_bar.clone(), sw_cursor.clone()];
        let elements = vec![
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::UnderWindow,
                item_index: 0,
            },
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 1,
            },
            super::super::RecordedFrameElement::Effect {
                phase: crate::render::FramePhase::OverWindow,
                element: border_element.clone(),
            },
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Overlay,
                item_index: 2,
            },
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Overlay,
                item_index: 3,
            },
        ];

        let mut core = super::super::output_pipeline::OutputPipelineCore::new();
        let pending_empty = DamageRegion::new();
        let identity = (surface_key(2), underlay_bounds);

        // 1. Initial underlay split: TransparentCutout sits between wallpaper (0) and border/bar/cursor.
        let plan1 = split_scene_for_underlay(
            output_bounds,
            &items,
            &elements,
            1,
            cutout_clip,
            true,
            &pending_empty,
            &core,
            &[],
        );
        assert_eq!(plan1.items.len(), 3);
        assert_eq!(plan1.items[0].state.surface_key, Some(surface_key(1)));
        assert_eq!(plan1.items[1].state.surface_key, Some(surface_key(3)));
        assert_eq!(plan1.items[2].state.key, super::super::SceneItemKey::Cursor);
        assert_eq!(plan1.frame_elements.len(), 5);
        assert_eq!(
            plan1.frame_elements[0],
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::UnderWindow,
                item_index: 0,
            }
        );
        assert_eq!(
            plan1.frame_elements[1],
            super::super::RecordedFrameElement::Effect {
                phase: crate::render::FramePhase::Content,
                element: crate::render::EffectElement::TransparentCutout {
                    clip: cutout_clip,
                    grow_under_border: true,
                },
            }
        );
        assert_eq!(
            plan1.frame_elements[2],
            super::super::RecordedFrameElement::Effect {
                phase: crate::render::FramePhase::OverWindow,
                element: border_element.clone(),
            }
        );
        assert_eq!(
            plan1.frame_elements[3],
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Overlay,
                item_index: 1,
            }
        );
        assert_eq!(
            plan1.frame_elements[4],
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Overlay,
                item_index: 2,
            }
        );
        assert_eq!(plan1.render_damage.rects(), &[output_bounds]);

        // Complete two overlay redraws (buffer 1 then buffer 0) so age tracking is warmed up.
        submit_underlay_and_flip(&mut core, identity, Some(&plan1), 1, Vec::new());
        let plan_warm = split_scene_for_underlay(
            output_bounds,
            &items,
            &elements,
            1,
            cutout_clip,
            true,
            &pending_empty,
            &core,
            &[],
        );
        submit_underlay_and_flip(&mut core, identity, Some(&plan_warm), 0, Vec::new());
        assert!(core.is_underlay_active());
        assert!(!core.overlay_force_full_redraw());
        assert_eq!(core.overlay_buffer_age(), Some(2));

        // 2. Underlay-only content commit: new buffer/content_key + damage on underlay_win -> 0 overlay damage!
        let mut updated_underlay = underlay_win;
        updated_underlay.state.content_key =
            super::super::SceneItemContentKey::Buffer(buffer_key(99));
        updated_underlay.damage = DamageRegion::from_rect(RectI::new(200, 150, 320, 240).unwrap());
        let items_underlay_only =
            vec![wallpaper.clone(), updated_underlay.clone(), top_bar.clone(), sw_cursor.clone()];
        let plan2 = split_scene_for_underlay(
            output_bounds,
            &items_underlay_only,
            &elements,
            1,
            cutout_clip,
            true,
            &pending_empty,
            &core,
            &[],
        );
        assert!(plan2.history_damage.is_empty());
        assert!(plan2.render_damage.is_empty());
        assert!(plan2.items.iter().all(|item| item.damage.is_empty()));

        // 3. Overlay-only update (software cursor moves): targeted overlay damage, not full output.
        let old_cursor_rect = sw_cursor.state.bounds;
        let new_cursor_rect = RectI::new(1600, 500, 24, 24).unwrap();
        let mut moved_cursor = cursor_item(new_cursor_rect, 11);
        moved_cursor.damage = DamageRegion::from_rect(new_cursor_rect);
        let items_cursor_moved = vec![wallpaper, updated_underlay, top_bar, moved_cursor];
        let plan3 = split_scene_for_underlay(
            output_bounds,
            &items_cursor_moved,
            &elements,
            1,
            cutout_clip,
            true,
            &pending_empty,
            &core,
            &[],
        );
        assert!(plan3.history_damage.intersects_rect(old_cursor_rect));
        assert!(plan3.history_damage.intersects_rect(new_cursor_rect));
        assert!(plan3.render_damage.intersects_rect(old_cursor_rect));
        assert!(plan3.render_damage.intersects_rect(new_cursor_rect));
        assert!(!plan3
            .render_damage
            .intersects_rect(RectI::new(0, 900, 50, 50).unwrap()));
        assert!(plan3.items[1].damage.is_empty());
        assert!(!plan3.items[2].damage.is_empty());
    }

    #[test]
    fn build_frame_plan_emits_pending_underlay_and_steady_scanout_candidate() {
        let output_bounds = RectI::new(0, 0, 1920, 1080).unwrap();
        let underlay_bounds = RectI::new(100, 80, 1280, 720).unwrap();
        let cutout_clip = clip(100, 80, 1280, 720, 12);
        let border_ring =
            crate::render::RoundedRing { outer: clip(96, 76, 1288, 728, 14), inner: cutout_clip };
        let border_element = crate::render::EffectElement::WindowBorder {
            ring: border_ring,
            gradient: crate::render::BorderGradient {
                start_color: crate::config::RgbaColor::new(255, 255, 255, 255).into(),
                end_color: crate::config::RgbaColor::new(128, 128, 128, 255).into(),
                angle_degrees: 0,
            },
            alpha: u8::MAX,
        };

        let make_scene = |underlay_content_id: u32,
                          underlay_rev: u64,
                          underlay_damage: Option<RectI>,
                          with_underlay_buffer: bool,
                          cursor_pos: (i32, i32),
                          cursor_damaged: bool| {
            let mut wallpaper =
                item(1, output_bounds, u8::MAX, super::super::SceneItemMask::None, output_bounds);
            wallpaper.damage.clear();
            wallpaper.opaque = true;
            wallpaper.opaque_region = DamageRegion::from_rect(output_bounds);

            let mut underlay_win = item(
                2,
                underlay_bounds,
                u8::MAX,
                super::super::SceneItemMask::RoundedClipUnderBorder { clip: cutout_clip },
                underlay_bounds,
            );
            underlay_win.state.content_key =
                super::super::SceneItemContentKey::Buffer(buffer_key(underlay_content_id));
            underlay_win.content_revision = underlay_rev;
            underlay_win.damage = underlay_damage
                .map(DamageRegion::from_rect)
                .unwrap_or_default();
            underlay_win.underlay_candidate = true;
            underlay_win.underlay_buffer = with_underlay_buffer.then(make_dmabuf_buffer);
            underlay_win.opaque = true;
            underlay_win.opaque_region = DamageRegion::from_rect(underlay_bounds);

            let mut top_bar = item(
                3,
                RectI::new(0, 0, 1920, 32).unwrap(),
                u8::MAX,
                super::super::SceneItemMask::None,
                RectI::new(0, 0, 1920, 32).unwrap(),
            );
            top_bar.damage.clear();

            let cursor_rect = RectI::new(cursor_pos.0, cursor_pos.1, 24, 24).unwrap();
            let mut sw_cursor = cursor_item(cursor_rect, 11);
            if !cursor_damaged {
                sw_cursor.damage.clear();
            }

            let elements = vec![
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::UnderWindow,
                    item_index: 0,
                },
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Content,
                    item_index: 1,
                },
                super::super::RecordedFrameElement::Effect {
                    phase: crate::render::FramePhase::OverWindow,
                    element: border_element.clone(),
                },
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Overlay,
                    item_index: 2,
                },
            ];
            (vec![wallpaper, underlay_win, top_bar], vec![sw_cursor], elements)
        };

        let submit_plan_underlay =
            |core: &mut super::super::output_pipeline::OutputPipelineCore,
             plan: &super::super::FramePlan,
             buffer_index: usize| {
                let pending = plan.underlay.as_ref().expect("pending underlay");
                let id = core.allocate_submission_id();
                let submission = super::super::OutputSubmission {
                    id,
                    output_id: None,
                    scene: plan.scene.clone(),
                    in_frame_surfaces: plan.in_frame_surfaces.clone(),
                    surface_revisions: plan.surface_revisions.clone(),
                    presentation_feedbacks: Vec::new(),
                    zero_copy: false,
                    effects: plan.effects.clone(),
                    scene_build_duration: std::time::Duration::ZERO,
                    render_submit_duration: std::time::Duration::ZERO,
                    commit_duration: std::time::Duration::ZERO,
                    submitted_at: std::time::Instant::now(),
                    protected: false,
                    async_flip: false,
                };
                let overlay_redraw = (!pending.overlay.render_damage.is_empty()).then(|| {
                    super::super::UnderlayOverlayRedraw {
                        buffer_index,
                        damage: pending.overlay.history_damage.clone(),
                        scene: pending.overlay.scene.clone(),
                        effects: pending.overlay.effects.clone(),
                    }
                });
                core.mark_frame_submitted(super::super::SubmittedFrame::Underlay {
                    submission,
                    underlay_identity: (pending.surface_key, pending.bounds),
                    underlay_scanout: None,
                    overlay_redraw,
                    damage_blobs: Vec::new(),
                    cursor_slot: None,
                    release_tokens: Vec::new(),
                });
                id
            };

        // 1. Disqualified when underlay_allowed == false.
        {
            let mut core = super::super::output_pipeline::OutputPipelineCore::new();
            let (items, sw_cursor, elements) =
                make_scene(2, 1, Some(underlay_bounds), true, (1500, 400), false);
            let plan = build_frame_plan_with_core(
                output_bounds,
                output_bounds,
                false,
                &mut core,
                items,
                sw_cursor,
                elements,
                None,
                false,
                false,
                false,
                false,
                false,
            );
            assert!(plan.underlay.is_none());
            assert_eq!(plan.scanout_candidate, None);
        }

        // 2. Direct scanout takes precedence over underlay on sole fullscreen surfaces.
        {
            let mut core = super::super::output_pipeline::OutputPipelineCore::new();
            let mut fullscreen =
                item(10, output_bounds, u8::MAX, super::super::SceneItemMask::None, output_bounds);
            fullscreen.scanout_candidate = true;
            fullscreen.scanout_buffer = Some(make_dmabuf_buffer());
            fullscreen.underlay_candidate = true;
            fullscreen.underlay_buffer = Some(make_dmabuf_buffer());
            let elements = vec![super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 0,
            }];
            let plan = build_frame_plan_with_core(
                output_bounds,
                output_bounds,
                false,
                &mut core,
                vec![fullscreen],
                Vec::new(),
                elements,
                None,
                false,
                false,
                false,
                true,
                false,
            );
            assert!(plan.direct_scanout.is_some());
            assert!(plan.underlay.is_none());
            assert_eq!(plan.scanout_candidate, Some(surface_key(10)));
        }

        // 3. Steady scanout_candidate across in-flight flips, 0-GPU underlay-only commit, and
        //    content_changed == false on overlay-only update even while core.force_full_redraw().
        let mut core = super::super::output_pipeline::OutputPipelineCore::new();
        let (items1, sw1, elems1) =
            make_scene(2, 1, Some(underlay_bounds), true, (1500, 400), false);
        let plan1 = build_frame_plan_with_core(
            output_bounds,
            output_bounds,
            false,
            &mut core,
            items1,
            sw1,
            elems1,
            None,
            false,
            false,
            false,
            true,
            false,
        );
        assert_eq!(plan1.scanout_candidate, Some(surface_key(2)));
        let pending1 = plan1.underlay.as_ref().expect("frame 1 pending underlay");
        assert!(pending1.content_changed);
        assert!(pending1.overlay.frame_elements.iter().any(|el| matches!(
            el,
            super::super::RecordedFrameElement::Effect {
                element: crate::render::EffectElement::TransparentCutout {
                    clip,
                    grow_under_border: true,
                },
                ..
            } if *clip == cutout_clip
        )));

        // Submit frame 1 without finishing flip: scanout_candidate remains steady even with no buffer.
        let id1 = submit_plan_underlay(&mut core, &plan1, 1);
        assert!(core.is_waiting_for_flip());
        let (items_inflight, sw_inflight, elems_inflight) =
            make_scene(2, 1, None, false, (1500, 400), false);
        let plan_inflight = build_frame_plan_with_core(
            output_bounds,
            output_bounds,
            false,
            &mut core,
            items_inflight,
            sw_inflight,
            elems_inflight,
            None,
            false,
            false,
            false,
            true,
            false,
        );
        assert!(plan_inflight.underlay.is_none());
        assert_eq!(plan_inflight.scanout_candidate, Some(surface_key(2)));

        // Complete frame 1 flip and warm second overlay buffer (buffer 0).
        assert!(core.finish_page_flip(id1).is_some());
        let (items2, sw2, elems2) = make_scene(2, 1, None, true, (1500, 400), false);
        let plan2 = build_frame_plan_with_core(
            output_bounds,
            output_bounds,
            false,
            &mut core,
            items2,
            sw2,
            elems2,
            None,
            false,
            false,
            false,
            true,
            false,
        );
        let id2 = submit_plan_underlay(&mut core, &plan2, 0);
        assert!(core.finish_page_flip(id2).is_some());
        assert!(core.force_full_redraw());
        assert!(core.is_underlay_active());
        assert!(!core.overlay_force_full_redraw());

        // Underlay-only content commit -> overlay.render_damage.is_empty() and content_changed == true.
        let (items3, sw3, elems3) = make_scene(
            99,
            2,
            Some(RectI::new(200, 150, 320, 240).unwrap()),
            true,
            (1500, 400),
            false,
        );
        let plan3 = build_frame_plan_with_core(
            output_bounds,
            output_bounds,
            false,
            &mut core,
            items3,
            sw3,
            elems3,
            None,
            false,
            false,
            false,
            true,
            false,
        );
        assert_eq!(plan3.scanout_candidate, Some(surface_key(2)));
        let pending3 = plan3.underlay.as_ref().expect("frame 3 pending underlay");
        assert!(pending3.overlay.render_damage.is_empty());
        assert!(pending3.content_changed);
        let id3 = submit_plan_underlay(&mut core, &plan3, 1);
        assert!(core.finish_page_flip(id3).is_some());

        // Overlay-only update (unchanged underlay, software cursor moves) ->
        // !overlay.render_damage.is_empty() and content_changed == false.
        let (items4, sw4, elems4) = make_scene(99, 2, None, true, (1600, 500), true);
        let plan4 = build_frame_plan_with_core(
            output_bounds,
            output_bounds,
            false,
            &mut core,
            items4,
            sw4,
            elems4,
            None,
            false,
            false,
            false,
            true,
            false,
        );
        assert_eq!(plan4.scanout_candidate, Some(surface_key(2)));
        let pending4 = plan4.underlay.as_ref().expect("frame 4 pending underlay");
        assert!(!pending4.overlay.render_damage.is_empty());
        assert!(!pending4.content_changed);
    }

    #[test]
    fn pending_underlay_candidate_committed_is_false_when_only_other_items_update() {
        let output_bounds = RectI::new(0, 0, 1920, 1080).unwrap();
        let underlay_bounds = RectI::new(100, 80, 1280, 720).unwrap();
        let cutout_clip = clip(100, 80, 1280, 720, 12);
        let border_ring =
            crate::render::RoundedRing { outer: clip(96, 76, 1288, 728, 14), inner: cutout_clip };
        let border_element = crate::render::EffectElement::WindowBorder {
            ring: border_ring,
            gradient: crate::render::BorderGradient {
                start_color: crate::config::RgbaColor::new(255, 255, 255, 255).into(),
                end_color: crate::config::RgbaColor::new(128, 128, 128, 255).into(),
                angle_degrees: 0,
            },
            alpha: u8::MAX,
        };

        let mut core = super::super::output_pipeline::OutputPipelineCore::new();

        // Commit a composited frame containing surface_key(2) at revision 1 so
        // core.last_surface_revision(surface_key(2)) == Some(1) while !core.is_underlay_active().
        let comp_id = core.allocate_submission_id();
        core.mark_frame_submitted(super::super::SubmittedFrame::Composited {
            buffer_index: 0,
            damage: DamageRegion::from_rect(output_bounds),
            submission: super::super::OutputSubmission {
                id: comp_id,
                output_id: None,
                scene: Vec::new(),
                in_frame_surfaces: vec![surface_key(2)],
                surface_revisions: vec![(surface_key(2), 1)],
                presentation_feedbacks: Vec::new(),
                zero_copy: false,
                effects: Vec::new(),
                scene_build_duration: std::time::Duration::ZERO,
                render_submit_duration: std::time::Duration::ZERO,
                commit_duration: std::time::Duration::ZERO,
                submitted_at: std::time::Instant::now(),
                protected: false,
                async_flip: false,
            },
            damage_blobs: Vec::new(),
            cursor_slot: None,
            release_tokens: Vec::new(),
            overlay_fbs: Vec::new(),
        });
        assert!(core.finish_page_flip(comp_id).is_some());
        assert!(!core.is_underlay_active());

        let mut wallpaper =
            item(1, output_bounds, u8::MAX, super::super::SceneItemMask::None, output_bounds);
        wallpaper.damage.clear();
        wallpaper.opaque = true;
        wallpaper.opaque_region = DamageRegion::from_rect(output_bounds);

        let mut underlay_win = item(
            2,
            underlay_bounds,
            u8::MAX,
            super::super::SceneItemMask::RoundedClipUnderBorder { clip: cutout_clip },
            underlay_bounds,
        );
        underlay_win.state.content_key = super::super::SceneItemContentKey::Buffer(buffer_key(10));
        underlay_win.content_revision = 1;
        underlay_win.damage.clear();
        underlay_win.underlay_candidate = true;
        underlay_win.underlay_buffer = Some(make_dmabuf_buffer());
        underlay_win.opaque = true;
        underlay_win.opaque_region = DamageRegion::from_rect(underlay_bounds);

        // Only the software cursor updates.
        let sw_cursor = cursor_item(RectI::new(1550, 450, 24, 24).unwrap(), 11);
        let elements = vec![
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::UnderWindow,
                item_index: 0,
            },
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 1,
            },
            super::super::RecordedFrameElement::Effect {
                phase: crate::render::FramePhase::OverWindow,
                element: border_element,
            },
        ];

        let plan = build_frame_plan_with_core(
            output_bounds,
            output_bounds,
            false,
            &mut core,
            vec![wallpaper, underlay_win],
            vec![sw_cursor],
            elements,
            None,
            false,
            false,
            false,
            true,
            false,
        );
        let pending = plan.underlay.as_ref().expect("pending underlay");
        assert!(!pending.candidate_committed);
        assert!(pending.content_changed);
    }

    #[test]
    fn underlay_with_borrowed_cursor_includes_software_cursor_in_overlay_and_keeps_frame_items_cursor_free(
    ) {
        let output_bounds = RectI::new(0, 0, 1920, 1080).unwrap();
        let underlay_bounds = RectI::new(100, 80, 1280, 720).unwrap();
        let cutout_clip = clip(100, 80, 1280, 720, 12);

        let mut wallpaper =
            item(1, output_bounds, u8::MAX, super::super::SceneItemMask::None, output_bounds);
        wallpaper.opaque = true;
        wallpaper.opaque_region = DamageRegion::from_rect(output_bounds);

        let mut underlay_win = item(
            2,
            underlay_bounds,
            u8::MAX,
            super::super::SceneItemMask::RoundedClipUnderBorder { clip: cutout_clip },
            underlay_bounds,
        );
        underlay_win.state.content_key = super::super::SceneItemContentKey::Buffer(buffer_key(10));
        underlay_win.content_revision = 1;
        underlay_win.underlay_candidate = true;
        underlay_win.underlay_buffer = Some(make_dmabuf_buffer());
        underlay_win.opaque = true;
        underlay_win.opaque_region = DamageRegion::from_rect(underlay_bounds);

        let top_bar = item(
            3,
            RectI::new(0, 0, 1920, 32).unwrap(),
            u8::MAX,
            super::super::SceneItemMask::None,
            RectI::new(0, 0, 1920, 32).unwrap(),
        );
        let sw_cursor = cursor_item(RectI::new(1500, 400, 24, 24).unwrap(), 11);
        let cursor_plane = Some(super::super::CursorPlaneCandidate {
            x: 1500,
            y: 400,
            hotspot_x: 0,
            hotspot_y: 0,
            slot: 0,
            completion: crate::render::RenderCompletion {
                in_fence_fd: None,
                used_blocking_fallback: false,
            },
        });
        let elements = vec![
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::UnderWindow,
                item_index: 0,
            },
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 1,
            },
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Overlay,
                item_index: 2,
            },
        ];

        let mut core = super::super::output_pipeline::OutputPipelineCore::new();
        let plan = build_frame_plan_with_core(
            output_bounds,
            output_bounds,
            false,
            &mut core,
            vec![wallpaper, underlay_win, top_bar],
            vec![sw_cursor],
            elements,
            cursor_plane,
            false,
            false,
            false,
            true,
            true,
        );

        assert!(plan.cursor_plane.is_some());
        assert!(
            plan.items
                .iter()
                .all(|item| item.state.key != super::super::SceneItemKey::Cursor),
            "frame.items must stay cursor-free so composited fallback keeps hw cursor"
        );
        assert_eq!(plan.software_cursor_items.len(), 1);
        let pending = plan.underlay.as_ref().expect("pending underlay");
        assert_eq!(pending.overlay.items.len(), 3);
        assert_eq!(pending.overlay.items[2].state.key, super::super::SceneItemKey::Cursor);
        assert_eq!(
            pending.overlay.frame_elements.last(),
            Some(&super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Overlay,
                item_index: 2,
            })
        );
    }

    #[test]
    fn underlay_with_dedicated_cursor_does_not_duplicate_software_cursor_in_overlay() {
        let output_bounds = RectI::new(0, 0, 1920, 1080).unwrap();
        let underlay_bounds = RectI::new(100, 80, 1280, 720).unwrap();
        let cutout_clip = clip(100, 80, 1280, 720, 12);

        let mut wallpaper =
            item(1, output_bounds, u8::MAX, super::super::SceneItemMask::None, output_bounds);
        wallpaper.opaque = true;
        wallpaper.opaque_region = DamageRegion::from_rect(output_bounds);

        let mut underlay_win = item(
            2,
            underlay_bounds,
            u8::MAX,
            super::super::SceneItemMask::RoundedClipUnderBorder { clip: cutout_clip },
            underlay_bounds,
        );
        underlay_win.state.content_key = super::super::SceneItemContentKey::Buffer(buffer_key(10));
        underlay_win.content_revision = 1;
        underlay_win.underlay_candidate = true;
        underlay_win.underlay_buffer = Some(make_dmabuf_buffer());
        underlay_win.opaque = true;
        underlay_win.opaque_region = DamageRegion::from_rect(underlay_bounds);

        let top_bar = item(
            3,
            RectI::new(0, 0, 1920, 32).unwrap(),
            u8::MAX,
            super::super::SceneItemMask::None,
            RectI::new(0, 0, 1920, 32).unwrap(),
        );
        let sw_cursor = cursor_item(RectI::new(1500, 400, 24, 24).unwrap(), 11);
        let cursor_plane = Some(super::super::CursorPlaneCandidate {
            x: 1500,
            y: 400,
            hotspot_x: 0,
            hotspot_y: 0,
            slot: 0,
            completion: crate::render::RenderCompletion {
                in_fence_fd: None,
                used_blocking_fallback: false,
            },
        });
        let elements = vec![
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::UnderWindow,
                item_index: 0,
            },
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 1,
            },
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Overlay,
                item_index: 2,
            },
        ];

        let mut core = super::super::output_pipeline::OutputPipelineCore::new();
        let plan = build_frame_plan_with_core(
            output_bounds,
            output_bounds,
            false,
            &mut core,
            vec![wallpaper, underlay_win, top_bar],
            vec![sw_cursor],
            elements,
            cursor_plane,
            false,
            false,
            false,
            true,
            false,
        );

        assert!(plan.cursor_plane.is_some());
        assert!(plan
            .items
            .iter()
            .all(|item| item.state.key != super::super::SceneItemKey::Cursor));
        let pending = plan.underlay.as_ref().expect("pending underlay");
        assert!(pending
            .overlay
            .items
            .iter()
            .all(|item| item.state.key != super::super::SceneItemKey::Cursor));
    }

    #[test]
    fn underlay_with_borrowed_cursor_tracks_cursor_motion_as_overlay_damage() {
        let output_bounds = RectI::new(0, 0, 1920, 1080).unwrap();
        let underlay_bounds = RectI::new(100, 80, 1280, 720).unwrap();
        let cutout_clip = clip(100, 80, 1280, 720, 12);

        let make_scene = |cursor_pos: (i32, i32), cursor_damaged: bool| {
            let mut wallpaper =
                item(1, output_bounds, u8::MAX, super::super::SceneItemMask::None, output_bounds);
            wallpaper.damage.clear();
            wallpaper.opaque = true;
            wallpaper.opaque_region = DamageRegion::from_rect(output_bounds);

            let mut underlay_win = item(
                2,
                underlay_bounds,
                u8::MAX,
                super::super::SceneItemMask::RoundedClipUnderBorder { clip: cutout_clip },
                underlay_bounds,
            );
            underlay_win.state.content_key =
                super::super::SceneItemContentKey::Buffer(buffer_key(10));
            underlay_win.content_revision = 1;
            underlay_win.damage.clear();
            underlay_win.underlay_candidate = true;
            underlay_win.underlay_buffer = Some(make_dmabuf_buffer());
            underlay_win.opaque = true;
            underlay_win.opaque_region = DamageRegion::from_rect(underlay_bounds);

            let mut top_bar = item(
                3,
                RectI::new(0, 0, 1920, 32).unwrap(),
                u8::MAX,
                super::super::SceneItemMask::None,
                RectI::new(0, 0, 1920, 32).unwrap(),
            );
            top_bar.damage.clear();

            let cursor_rect = RectI::new(cursor_pos.0, cursor_pos.1, 24, 24).unwrap();
            let mut sw_cursor = cursor_item(cursor_rect, 11);
            if !cursor_damaged {
                sw_cursor.damage.clear();
            }
            let cursor_plane = Some(super::super::CursorPlaneCandidate {
                x: cursor_pos.0,
                y: cursor_pos.1,
                hotspot_x: 0,
                hotspot_y: 0,
                slot: 0,
                completion: crate::render::RenderCompletion {
                    in_fence_fd: None,
                    used_blocking_fallback: false,
                },
            });

            let elements = vec![
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::UnderWindow,
                    item_index: 0,
                },
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Content,
                    item_index: 1,
                },
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Overlay,
                    item_index: 2,
                },
            ];
            (vec![wallpaper, underlay_win, top_bar], vec![sw_cursor], elements, cursor_plane)
        };

        let mut core = super::super::output_pipeline::OutputPipelineCore::new();
        let submit_plan = |core: &mut super::super::output_pipeline::OutputPipelineCore,
                           plan: &super::super::FramePlan,
                           buffer_index: usize| {
            let pending = plan.underlay.as_ref().expect("pending underlay");
            let id = core.allocate_submission_id();
            let submission = super::super::OutputSubmission {
                id,
                output_id: None,
                scene: plan.scene.clone(),
                in_frame_surfaces: plan.in_frame_surfaces.clone(),
                surface_revisions: plan.surface_revisions.clone(),
                presentation_feedbacks: Vec::new(),
                zero_copy: false,
                effects: plan.effects.clone(),
                scene_build_duration: std::time::Duration::ZERO,
                render_submit_duration: std::time::Duration::ZERO,
                commit_duration: std::time::Duration::ZERO,
                submitted_at: std::time::Instant::now(),
                protected: false,
                async_flip: false,
            };
            let overlay_redraw = (!pending.overlay.render_damage.is_empty()).then(|| {
                super::super::UnderlayOverlayRedraw {
                    buffer_index,
                    damage: pending.overlay.history_damage.clone(),
                    scene: pending.overlay.scene.clone(),
                    effects: pending.overlay.effects.clone(),
                }
            });
            core.mark_frame_submitted(super::super::SubmittedFrame::Underlay {
                submission,
                underlay_identity: (pending.surface_key, pending.bounds),
                underlay_scanout: None,
                overlay_redraw,
                damage_blobs: Vec::new(),
                cursor_slot: None,
                release_tokens: Vec::new(),
            });
            assert!(core.finish_page_flip(id).is_some());
        };

        let start_cursor_rect = RectI::new(1500, 400, 24, 24).unwrap();
        let old_cursor_rect = RectI::new(1550, 450, 24, 24).unwrap();
        let new_cursor_rect = RectI::new(1600, 500, 24, 24).unwrap();

        // Warm both overlay swapchain buffers (frame 1 draws buffer 1, frame 2 warms buffer 0).
        let (items1, sw1, elems1, cp1) = make_scene((1500, 400), false);
        let plan1 = build_frame_plan_with_core(
            output_bounds,
            output_bounds,
            false,
            &mut core,
            items1,
            sw1,
            elems1,
            cp1,
            false,
            false,
            false,
            true,
            true,
        );
        submit_plan(&mut core, &plan1, 1);

        let (items2, sw2, elems2, cp2) = make_scene((1550, 450), true);
        let plan2 = build_frame_plan_with_core(
            output_bounds,
            output_bounds,
            false,
            &mut core,
            items2,
            sw2,
            elems2,
            cp2,
            false,
            false,
            false,
            true,
            true,
        );
        assert!(plan2
            .underlay
            .as_ref()
            .unwrap()
            .overlay
            .history_damage
            .intersects_rect(start_cursor_rect));
        submit_plan(&mut core, &plan2, 0);
        assert!(core.is_underlay_active());
        assert!(!core.overlay_force_full_redraw());

        // Stationary cursor produces zero overlay damage.
        let (items3, sw3, elems3, cp3) = make_scene((1550, 450), false);
        let plan3 = build_frame_plan_with_core(
            output_bounds,
            output_bounds,
            false,
            &mut core,
            items3,
            sw3,
            elems3,
            cp3,
            false,
            false,
            false,
            true,
            true,
        );
        let pending3 = plan3.underlay.as_ref().expect("frame 3 pending underlay");
        assert!(pending3.overlay.history_damage.is_empty());
        assert!(pending3.overlay.render_damage.is_empty());

        // Moving the borrowed cursor produces targeted overlay damage covering old + new cursor rects.
        let (items4, sw4, elems4, cp4) = make_scene((1600, 500), true);
        let plan4 = build_frame_plan_with_core(
            output_bounds,
            output_bounds,
            false,
            &mut core,
            items4,
            sw4,
            elems4,
            cp4,
            false,
            false,
            false,
            true,
            true,
        );
        let pending4 = plan4.underlay.as_ref().expect("frame 4 pending underlay");
        assert!(pending4
            .overlay
            .history_damage
            .intersects_rect(old_cursor_rect));
        assert!(pending4
            .overlay
            .history_damage
            .intersects_rect(new_cursor_rect));
        assert!(pending4
            .overlay
            .render_damage
            .intersects_rect(old_cursor_rect));
        assert!(pending4
            .overlay
            .render_damage
            .intersects_rect(new_cursor_rect));
        assert!(!pending4
            .overlay
            .render_damage
            .intersects_rect(RectI::new(0, 900, 50, 50).unwrap()));
        assert!(!pending4.content_changed);
    }

    #[test]
    fn double_buffered_swap_with_subrect_damage_preserves_partial_damage() {
        let mut core = super::super::output_pipeline::OutputPipelineCore::new();
        let out_bounds = RectI::new(0, 0, 800, 600).unwrap();
        let win_bounds = RectI::new(0, 0, 400, 300).unwrap();
        let sub_rect = RectI::new(50, 60, 16, 16).unwrap();
        let untouched = RectI::new(0, 0, 40, 40).unwrap();
        let make_frame = |buf_id: u32, damage: DamageRegion| {
            let mut win =
                item(1, win_bounds, u8::MAX, super::super::SceneItemMask::None, win_bounds);
            win.state.content_key = super::super::SceneItemContentKey::Buffer(buffer_key(buf_id));
            win.damage = damage;
            let elements = vec![super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 0,
            }];
            (vec![win], elements)
        };

        let (items1, elems1) = make_frame(1, DamageRegion::from_rect(win_bounds));
        let plan1 = build_frame_plan_with_core(
            out_bounds,
            out_bounds,
            false,
            &mut core,
            items1,
            Vec::new(),
            elems1,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        submit_composited_and_flip(&mut core, plan1);

        let (items2, elems2) = make_frame(2, DamageRegion::from_rect(sub_rect));
        let plan2 = build_frame_plan_with_core(
            out_bounds,
            out_bounds,
            false,
            &mut core,
            items2,
            Vec::new(),
            elems2,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(plan2.history_damage.covers_rect(sub_rect));
        assert!(!plan2.history_damage.intersects_rect(untouched));
    }

    #[test]
    fn double_buffered_swap_with_empty_damage_falls_back_to_full_bounds() {
        let mut core = super::super::output_pipeline::OutputPipelineCore::new();
        let out_bounds = RectI::new(0, 0, 800, 600).unwrap();
        let win_bounds = RectI::new(0, 0, 400, 300).unwrap();
        let make_frame = |buf_id: u32, damage: DamageRegion| {
            let mut win =
                item(1, win_bounds, u8::MAX, super::super::SceneItemMask::None, win_bounds);
            win.state.content_key = super::super::SceneItemContentKey::Buffer(buffer_key(buf_id));
            win.damage = damage;
            let elements = vec![super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 0,
            }];
            (vec![win], elements)
        };

        let (items1, elems1) = make_frame(1, DamageRegion::from_rect(win_bounds));
        let plan1 = build_frame_plan_with_core(
            out_bounds,
            out_bounds,
            false,
            &mut core,
            items1,
            Vec::new(),
            elems1,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        submit_composited_and_flip(&mut core, plan1);

        let (items2, elems2) = make_frame(2, DamageRegion::new());
        let plan2 = build_frame_plan_with_core(
            out_bounds,
            out_bounds,
            false,
            &mut core,
            items2,
            Vec::new(),
            elems2,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(plan2.history_damage.covers_rect(win_bounds));
    }

    #[test]
    fn named_cursor_content_key_change_still_damages_full_bounds() {
        let mut core = super::super::output_pipeline::OutputPipelineCore::new();
        let out_bounds = RectI::new(0, 0, 800, 600).unwrap();
        let cursor_bounds = RectI::new(100, 100, 32, 32).unwrap();
        let sub_rect = RectI::new(104, 104, 4, 4).unwrap();
        let make_frame = |fingerprint: u64, damage: DamageRegion| {
            let mut cursor = cursor_item(cursor_bounds, fingerprint);
            cursor.damage = damage;
            let elements = vec![super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Overlay,
                item_index: 0,
            }];
            (vec![cursor], elements)
        };

        let (items1, elems1) = make_frame(1, DamageRegion::from_rect(cursor_bounds));
        let plan1 = build_frame_plan_with_core(
            out_bounds,
            out_bounds,
            false,
            &mut core,
            items1,
            Vec::new(),
            elems1,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        submit_composited_and_flip(&mut core, plan1);

        let (items2, elems2) = make_frame(2, DamageRegion::from_rect(sub_rect));
        let plan2 = build_frame_plan_with_core(
            out_bounds,
            out_bounds,
            false,
            &mut core,
            items2,
            Vec::new(),
            elems2,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(plan2.history_damage.covers_rect(cursor_bounds));
    }

    #[test]
    fn underlay_exit_back_to_composited_clears_cutout_and_damages_full_output() {
        let out_bounds = RectI::new(0, 0, 1920, 1080).unwrap();
        let underlay_bounds = RectI::new(100, 80, 1280, 720).unwrap();
        let cutout_clip = clip(100, 80, 1280, 720, 12);
        let identity = (surface_key(2), underlay_bounds);

        let make_scene = |with_blur_above: bool| {
            let mut wallpaper =
                item(1, out_bounds, u8::MAX, super::super::SceneItemMask::None, out_bounds);
            wallpaper.damage.clear();
            wallpaper.opaque = true;
            wallpaper.opaque_region = DamageRegion::from_rect(out_bounds);

            let mut underlay_win = item(
                2,
                underlay_bounds,
                u8::MAX,
                super::super::SceneItemMask::RoundedClip { clip: cutout_clip },
                underlay_bounds,
            );
            underlay_win.state.content_key =
                super::super::SceneItemContentKey::Buffer(buffer_key(10));
            underlay_win.content_revision = 1;
            underlay_win.damage.clear();
            underlay_win.underlay_candidate = true;
            underlay_win.underlay_buffer = Some(make_dmabuf_buffer());
            underlay_win.opaque = true;
            underlay_win.opaque_region = DamageRegion::from_rect(underlay_bounds);

            let mut top_bar = item(
                3,
                RectI::new(0, 0, 1920, 32).unwrap(),
                u8::MAX,
                super::super::SceneItemMask::None,
                RectI::new(0, 0, 1920, 32).unwrap(),
            );
            top_bar.damage.clear();

            let mut elements = vec![
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::UnderWindow,
                    item_index: 0,
                },
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Content,
                    item_index: 1,
                },
            ];
            if with_blur_above {
                let blur_rect = RectI::new(200, 150, 200, 200).unwrap();
                elements.push(super::super::RecordedFrameElement::Effect {
                    phase: crate::render::FramePhase::OverWindow,
                    element: crate::render::EffectElement::SurfaceBlurBackdrop {
                        region: crate::render::BlurRegion {
                            bounds: blur_rect,
                            rects: std::rc::Rc::from([blur_rect]),
                        },
                        style: crate::render::BlurVisualStyle { radius: 8, passes: 2 },
                        alpha: u8::MAX,
                    },
                });
            }
            elements.push(super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Overlay,
                item_index: 2,
            });

            (vec![wallpaper, underlay_win, top_bar], elements)
        };

        let warm_underlay = || {
            let mut core = super::super::output_pipeline::OutputPipelineCore::new();
            for buffer_index in [1usize, 0usize] {
                let (items, elems) = make_scene(false);
                let plan = build_frame_plan_with_core(
                    out_bounds,
                    out_bounds,
                    false,
                    &mut core,
                    items,
                    Vec::new(),
                    elems,
                    None,
                    false,
                    false,
                    false,
                    true,
                    false,
                );
                let pending = plan.underlay.as_ref().expect("warm underlay");
                submit_underlay_and_flip(
                    &mut core,
                    identity,
                    Some(&pending.overlay),
                    buffer_index,
                    vec![(surface_key(2), 1)],
                );
            }
            assert!(core.is_underlay_active());
            assert_eq!(core.overlay_buffer_age(), Some(2));
            core
        };

        let assert_composited_exit = |plan: &super::super::FramePlan| {
            assert!(plan.underlay.is_none());
            assert!(!plan.frame_elements.iter().any(|el| matches!(
                el,
                super::super::RecordedFrameElement::Effect {
                    element: crate::render::EffectElement::TransparentCutout { .. },
                    ..
                }
            )));
            let mut remaining = DamageRegion::from_rect(out_bounds);
            remaining.subtract_region(&plan.damage);
            assert!(remaining.is_empty());
        };

        // Sub-case 1: underlay_allowed = false forces clean composited exit.
        let mut core_disallowed = warm_underlay();
        let (items_a, elems_a) = make_scene(false);
        let plan_a = build_frame_plan_with_core(
            out_bounds,
            out_bounds,
            false,
            &mut core_disallowed,
            items_a,
            Vec::new(),
            elems_a,
            None,
            false,
            false,
            false,
            false,
            false,
        );
        assert_composited_exit(&plan_a);

        // Sub-case 2: SurfaceBlurBackdrop above underlay with underlay_allowed = true forces exit.
        let mut core_blur = warm_underlay();
        let (items_b, elems_b) = make_scene(true);
        let plan_b = build_frame_plan_with_core(
            out_bounds,
            out_bounds,
            false,
            &mut core_blur,
            items_b,
            Vec::new(),
            elems_b,
            None,
            false,
            false,
            false,
            true,
            false,
        );
        assert_composited_exit(&plan_b);
    }

    #[test]
    fn underlay_switch_between_windows_invalidates_overlay_for_new_cutout() {
        let out_bounds = output_bounds();
        let rect_a = RectI::new(10, 10, 80, 80).unwrap();
        let rect_b = RectI::new(110, 10, 80, 80).unwrap();
        let clip_a = clip(10, 10, 80, 80, 0);
        let clip_b = clip(110, 10, 80, 80, 0);

        let make_scene = |win_b_has_buffer: bool| {
            let mut wallpaper =
                item(1, out_bounds, u8::MAX, super::super::SceneItemMask::None, out_bounds);
            wallpaper.damage.clear();
            wallpaper.opaque = true;
            wallpaper.opaque_region = DamageRegion::from_rect(out_bounds);

            let mut win_a = item(10, rect_a, u8::MAX, super::super::SceneItemMask::None, rect_a);
            win_a.state.content_key = super::super::SceneItemContentKey::Buffer(buffer_key(10));
            win_a.content_revision = 1;
            win_a.damage.clear();
            win_a.underlay_candidate = true;
            win_a.underlay_buffer = Some(make_dmabuf_buffer());
            win_a.opaque = true;
            win_a.opaque_region = DamageRegion::from_rect(rect_a);

            let mut win_b = item(11, rect_b, u8::MAX, super::super::SceneItemMask::None, rect_b);
            win_b.state.content_key = super::super::SceneItemContentKey::Buffer(buffer_key(11));
            win_b.content_revision = 1;
            win_b.damage.clear();
            win_b.underlay_candidate = true;
            win_b.underlay_buffer = win_b_has_buffer.then(make_dmabuf_buffer);
            win_b.opaque = true;
            win_b.opaque_region = DamageRegion::from_rect(rect_b);

            let elements = vec![
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::UnderWindow,
                    item_index: 0,
                },
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Content,
                    item_index: 1,
                },
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Content,
                    item_index: 2,
                },
            ];
            (vec![wallpaper, win_a, win_b], elements)
        };

        let mut core = super::super::output_pipeline::OutputPipelineCore::new();
        for buffer_index in [1usize, 0usize] {
            let (items, elems) = make_scene(false);
            let plan = build_frame_plan_with_core(
                out_bounds,
                out_bounds,
                false,
                &mut core,
                items,
                Vec::new(),
                elems,
                None,
                false,
                false,
                false,
                true,
                false,
            );
            let pending = plan.underlay.as_ref().expect("win_a underlay");
            assert_eq!(pending.surface_key, surface_key(10));
            submit_underlay_and_flip(
                &mut core,
                (surface_key(10), rect_a),
                Some(&pending.overlay),
                buffer_index,
                vec![(surface_key(10), 1), (surface_key(11), 1)],
            );
        }
        assert!(core.is_underlay_active());
        assert_eq!(core.overlay_buffer_age(), Some(2));

        core.set_underlay_preempt_surface(Some(surface_key(11)));
        let (items_switch, elems_switch) = make_scene(true);
        let plan_switch = build_frame_plan_with_core(
            out_bounds,
            out_bounds,
            false,
            &mut core,
            items_switch,
            Vec::new(),
            elems_switch,
            None,
            false,
            false,
            false,
            true,
            false,
        );
        let Some(underlay) = plan_switch.underlay else {
            panic!("expected win_b underlay on preempt switch");
        };
        assert_eq!(underlay.surface_key, surface_key(11));
        let cutouts: Vec<_> = underlay
            .overlay
            .frame_elements
            .iter()
            .filter_map(|el| match el {
                super::super::RecordedFrameElement::Effect {
                    element: crate::render::EffectElement::TransparentCutout { clip, .. },
                    ..
                } => Some(*clip),
                _ => None,
            })
            .collect();
        assert_eq!(cutouts, vec![clip_b]);
        assert!(!cutouts.contains(&clip_a));
        assert!(underlay.overlay.render_damage.covers_rect(rect_a));
        assert!(underlay.overlay.render_damage.covers_rect(rect_b));
    }

    #[test]
    fn blur_damage_at_all_four_screen_edges_clamps_to_output_bounds() {
        let out_bounds = output_bounds();
        let blur_style = crate::render::BlurVisualStyle { radius: 8, passes: 2 };
        let tl_rect = RectI::new(0, 0, 20, 20).unwrap();
        let br_rect = RectI::new(out_bounds.width - 20, out_bounds.height - 20, 20, 20).unwrap();

        let make_scene = |backdrop_damage: Option<RectI>| {
            let mut backdrop =
                item(1, out_bounds, u8::MAX, super::super::SceneItemMask::None, out_bounds);
            backdrop.damage = backdrop_damage
                .map(DamageRegion::from_rect)
                .unwrap_or_default();

            let elements = vec![
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Content,
                    item_index: 0,
                },
                super::super::RecordedFrameElement::Effect {
                    phase: crate::render::FramePhase::Content,
                    element: crate::render::EffectElement::SurfaceBlurBackdrop {
                        region: crate::render::BlurRegion {
                            bounds: tl_rect,
                            rects: std::rc::Rc::from([tl_rect]),
                        },
                        style: blur_style,
                        alpha: u8::MAX,
                    },
                },
                super::super::RecordedFrameElement::Effect {
                    phase: crate::render::FramePhase::Content,
                    element: crate::render::EffectElement::SurfaceBlurBackdrop {
                        region: crate::render::BlurRegion {
                            bounds: br_rect,
                            rects: std::rc::Rc::from([br_rect]),
                        },
                        style: blur_style,
                        alpha: u8::MAX,
                    },
                },
            ];
            (vec![backdrop], elements)
        };

        let mut core = super::super::output_pipeline::OutputPipelineCore::new();
        for _ in 0..2 {
            let (items, elems) = make_scene(None);
            let plan = build_frame_plan_with_core(
                out_bounds,
                out_bounds,
                false,
                &mut core,
                items,
                Vec::new(),
                elems,
                None,
                false,
                false,
                false,
                false,
                false,
            );
            submit_composited_and_flip(&mut core, plan);
        }

        for corner_damage in [
            RectI::new(2, 2, 4, 4).unwrap(),
            RectI::new(out_bounds.width - 6, out_bounds.height - 6, 4, 4).unwrap(),
        ] {
            let (items, elems) = make_scene(Some(corner_damage));
            let plan = build_frame_plan_with_core(
                out_bounds,
                out_bounds,
                false,
                &mut core,
                items,
                Vec::new(),
                elems,
                None,
                false,
                false,
                false,
                false,
                false,
            );
            assert!(!plan.damage.is_empty());
            for rect in plan.damage.rects() {
                assert!(rect.x >= 0);
                assert!(rect.y >= 0);
                assert!(rect.x + rect.width <= out_bounds.width);
                assert!(rect.y + rect.height <= out_bounds.height);
            }
        }
    }

    #[test]
    fn zero_radius_or_zero_passes_blur_uses_clamped_minimum_halo() {
        let out_bounds = output_bounds();
        let blur_rect = RectI::new(80, 30, 40, 40).unwrap();

        let run_case = |style: crate::render::BlurVisualStyle, backdrop_damage: RectI| {
            let make_scene = |damage: Option<RectI>| {
                let mut backdrop =
                    item(1, out_bounds, u8::MAX, super::super::SceneItemMask::None, out_bounds);
                backdrop.damage = damage.map(DamageRegion::from_rect).unwrap_or_default();

                let elements = vec![
                    super::super::RecordedFrameElement::Texture {
                        phase: crate::render::FramePhase::Content,
                        item_index: 0,
                    },
                    super::super::RecordedFrameElement::Effect {
                        phase: crate::render::FramePhase::Content,
                        element: crate::render::EffectElement::SurfaceBlurBackdrop {
                            region: crate::render::BlurRegion {
                                bounds: blur_rect,
                                rects: std::rc::Rc::from([blur_rect]),
                            },
                            style,
                            alpha: u8::MAX,
                        },
                    },
                ];
                (vec![backdrop], elements)
            };

            let mut core = super::super::output_pipeline::OutputPipelineCore::new();
            for _ in 0..2 {
                let (items, elems) = make_scene(None);
                let plan = build_frame_plan_with_core(
                    out_bounds,
                    out_bounds,
                    false,
                    &mut core,
                    items,
                    Vec::new(),
                    elems,
                    None,
                    false,
                    false,
                    false,
                    false,
                    false,
                );
                submit_composited_and_flip(&mut core, plan);
            }

            let (items, elems) = make_scene(Some(backdrop_damage));
            build_frame_plan_with_core(
                out_bounds,
                out_bounds,
                false,
                &mut core,
                items,
                Vec::new(),
                elems,
                None,
                false,
                false,
                false,
                false,
                false,
            )
        };

        // radius: 0, passes: 2 -> clamped halo = 1 * 2 * 4 = 8px (padded x: 72..128, y: 22..78).
        let zero_radius_style = crate::render::BlurVisualStyle { radius: 0, passes: 2 };
        let inside_8px = run_case(zero_radius_style, RectI::new(70, 20, 10, 10).unwrap());
        assert!(inside_8px.damage.covers_rect(blur_rect));
        let outside_8px = run_case(zero_radius_style, RectI::new(60, 20, 10, 10).unwrap());
        assert!(!outside_8px.damage.intersects_rect(blur_rect));

        // radius: 8, passes: 0 -> clamped halo = 8 * 1 * 4 = 32px (padded x: 48..152, y: 0..100).
        let zero_passes_style = crate::render::BlurVisualStyle { radius: 8, passes: 0 };
        let inside_32px = run_case(zero_passes_style, RectI::new(50, 40, 10, 10).unwrap());
        assert!(inside_32px.damage.covers_rect(blur_rect));
        let outside_32px = run_case(zero_passes_style, RectI::new(20, 40, 10, 10).unwrap());
        assert!(!outside_32px.damage.intersects_rect(blur_rect));
    }

    #[test]
    fn opaque_item_with_alpha_multiplier_below_max_does_not_occlude_backdrop() {
        let out_bounds = output_bounds();
        let mut wallpaper =
            item(1, out_bounds, u8::MAX, super::super::SceneItemMask::None, out_bounds);
        wallpaper.opaque = true;
        wallpaper.opaque_region = DamageRegion::from_rect(out_bounds);

        let mut faded_overlay =
            item(2, out_bounds, u8::MAX, super::super::SceneItemMask::None, out_bounds);
        faded_overlay.opaque = true;
        faded_overlay.opaque_region = DamageRegion::from_rect(out_bounds);
        faded_overlay.alpha_multiplier = u32::MAX / 2;

        let elements = vec![
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::UnderWindow,
                item_index: 0,
            },
            super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 1,
            },
        ];

        let mut core = super::super::output_pipeline::OutputPipelineCore::new();
        let plan = build_frame_plan_with_core(
            out_bounds,
            out_bounds,
            false,
            &mut core,
            vec![wallpaper, faded_overlay],
            Vec::new(),
            elements,
            None,
            false,
            false,
            false,
            false,
            false,
        );

        assert_eq!(plan.items.len(), 2);
        assert_eq!(plan.frame_elements.len(), 2);
        assert_eq!(plan.items[0].state.surface_key, Some(surface_key(1)));
        assert!(!plan.items[1].opaque);
        assert!(plan.items[1].opaque_region.is_empty());
    }

    #[test]
    fn midstream_format_transitions_invalidate_underlay_and_collapse_on_translucent_argb() {
        let out_bounds = RectI::new(0, 0, 1920, 1080).unwrap();
        let underlay_bounds = RectI::new(100, 80, 1280, 720).unwrap();
        let cutout_clip = clip(100, 80, 1280, 720, 12);
        let identity = (surface_key(2), underlay_bounds);

        let has_cutout = |elements: &[super::super::RecordedFrameElement]| {
            elements.iter().any(|el| {
                matches!(
                    el,
                    super::super::RecordedFrameElement::Effect {
                        element: crate::render::EffectElement::TransparentCutout { .. },
                        ..
                    }
                )
            })
        };

        let make_scene =
            |buf_id: u32,
             rev: u64,
             opaque: bool,
             format: Option<&'static super::super::Format>,
             representation: crate::color::ColorRepresentation| {
                let mut wallpaper =
                    item(1, out_bounds, u8::MAX, super::super::SceneItemMask::None, out_bounds);
                wallpaper.damage.clear();
                wallpaper.opaque = true;
                wallpaper.opaque_region = DamageRegion::from_rect(out_bounds);

                let mut win = item(
                    2,
                    underlay_bounds,
                    u8::MAX,
                    super::super::SceneItemMask::RoundedClip { clip: cutout_clip },
                    underlay_bounds,
                );
                win.state.content_key =
                    super::super::SceneItemContentKey::Buffer(buffer_key(buf_id));
                win.state.representation = representation;
                win.content_revision = rev;
                win.opaque = opaque;
                win.opaque_region = if opaque {
                    DamageRegion::from_rect(underlay_bounds)
                } else {
                    DamageRegion::new()
                };
                win.fully_opaque_buffer = opaque;
                win.underlay_candidate = opaque;
                win.underlay_buffer = format.map(make_dmabuf_buffer_with_format);

                let mut top_bar = item(
                    3,
                    RectI::new(0, 0, 1920, 32).unwrap(),
                    u8::MAX,
                    super::super::SceneItemMask::None,
                    RectI::new(0, 0, 1920, 32).unwrap(),
                );
                top_bar.damage.clear();

                let elements = vec![
                    super::super::RecordedFrameElement::Texture {
                        phase: crate::render::FramePhase::UnderWindow,
                        item_index: 0,
                    },
                    super::super::RecordedFrameElement::Texture {
                        phase: crate::render::FramePhase::Content,
                        item_index: 1,
                    },
                    super::super::RecordedFrameElement::Texture {
                        phase: crate::render::FramePhase::Overlay,
                        item_index: 2,
                    },
                ];
                (vec![wallpaper, win, top_bar], elements)
            };

        // 1. Warm an active underlay window with an opaque XRGB8888 dmabuf (age == Some(2)).
        let mut core = super::super::output_pipeline::OutputPipelineCore::new();
        for buffer_index in [1usize, 0usize] {
            let (items, elems) = make_scene(
                10,
                1,
                true,
                Some(super::super::XRGB8888),
                crate::color::ColorRepresentation::default(),
            );
            let plan = build_frame_plan_with_core(
                out_bounds,
                out_bounds,
                false,
                &mut core,
                items,
                Vec::new(),
                elems,
                None,
                false,
                false,
                false,
                true,
                false,
            );
            let pending = plan.underlay.as_ref().expect("warm XRGB8888 underlay");
            submit_underlay_and_flip(
                &mut core,
                identity,
                Some(&pending.overlay),
                buffer_index,
                plan.surface_revisions,
            );
        }
        assert!(core.is_underlay_active());
        assert_eq!(core.overlay_buffer_age(), Some(2));

        // 2. Switch mid-stream to NV12: underlay stays active with candidate_committed == true.
        let nv12_repr = crate::color::ColorRepresentation {
            alpha_mode: None,
            coefficients: Some(crate::color::Coefficients {
                kind: crate::color::yuv::CoefficientKind::Bt709,
                range: crate::color::yuv::VideoRange::Limited,
            }),
            chroma: Some(crate::color::ChromaSite::Type0),
        };
        let (items_nv12, elems_nv12) = make_scene(20, 2, true, Some(super::super::NV12), nv12_repr);
        let plan_nv12 = build_frame_plan_with_core(
            out_bounds,
            out_bounds,
            false,
            &mut core,
            items_nv12,
            Vec::new(),
            elems_nv12,
            None,
            false,
            false,
            false,
            true,
            false,
        );
        let pending_nv12 = plan_nv12
            .underlay
            .as_ref()
            .expect("underlay stays active on NV12 switch");
        assert!(pending_nv12.candidate_committed);
        assert_eq!(pending_nv12.representation, nv12_repr);
        submit_underlay_and_flip(
            &mut core,
            identity,
            (!pending_nv12.overlay.render_damage.is_empty()).then_some(&pending_nv12.overlay),
            1,
            plan_nv12.surface_revisions,
        );

        // 3. Switch to translucent ARGB8888: underlay collapses, no TransparentCutout, full output damaged.
        let (items_argb, elems_argb) =
            make_scene(30, 3, false, None, crate::color::ColorRepresentation::default());
        let plan_argb = build_frame_plan_with_core(
            out_bounds,
            out_bounds,
            false,
            &mut core,
            items_argb,
            Vec::new(),
            elems_argb,
            None,
            false,
            false,
            false,
            true,
            false,
        );
        assert!(plan_argb.underlay.is_none());
        assert!(!has_cutout(&plan_argb.frame_elements));
        let mut remaining = DamageRegion::from_rect(out_bounds);
        remaining.subtract_region(&plan_argb.damage);
        assert!(remaining.is_empty());
        submit_composited_and_flip(&mut core, plan_argb);
        assert!(!core.is_underlay_active());

        // 4. Switch back to opaque XRGB2101010: underlay re-enters cleanly with full overlay damage.
        let (items_hdr, elems_hdr) = make_scene(
            40,
            4,
            true,
            Some(super::super::XRGB2101010),
            crate::color::ColorRepresentation::default(),
        );
        let plan_hdr = build_frame_plan_with_core(
            out_bounds,
            out_bounds,
            false,
            &mut core,
            items_hdr,
            Vec::new(),
            elems_hdr,
            None,
            false,
            false,
            false,
            true,
            false,
        );
        let pending_hdr = plan_hdr
            .underlay
            .as_ref()
            .expect("underlay re-enters on opaque XRGB2101010");
        assert!(pending_hdr.candidate_committed);
        assert!(has_cutout(&pending_hdr.overlay.frame_elements));
        assert_eq!(pending_hdr.overlay.render_damage.rects(), &[out_bounds]);
    }

    #[test]
    fn rapid_direct_scanout_underlay_composited_transitions_preserve_damage_and_clear_cutout() {
        let out_bounds = RectI::new(0, 0, 1920, 1080).unwrap();
        let has_cutout = |elements: &[super::super::RecordedFrameElement]| {
            elements.iter().any(|el| {
                matches!(
                    el,
                    super::super::RecordedFrameElement::Effect {
                        element: crate::render::EffectElement::TransparentCutout { .. },
                        ..
                    }
                )
            })
        };

        let make_fullscreen = |rev: u64| {
            let mut win =
                item(1, out_bounds, u8::MAX, super::super::SceneItemMask::None, out_bounds);
            win.state.content_key =
                super::super::SceneItemContentKey::Buffer(buffer_key(10 + rev as u32));
            win.content_revision = rev;
            win.opaque = true;
            win.opaque_region = DamageRegion::from_rect(out_bounds);
            win.fully_opaque_buffer = true;
            win.scanout_candidate = true;
            win.scanout_buffer = Some(make_dmabuf_buffer());
            win.underlay_candidate = true;
            win.underlay_buffer = Some(make_dmabuf_buffer());
            win
        };

        let mut core = super::super::output_pipeline::OutputPipelineCore::new();

        // Frame 1: Sole fullscreen opaque window -> DirectScanout.
        let plan1 = build_frame_plan_with_core(
            out_bounds,
            out_bounds,
            false,
            &mut core,
            vec![make_fullscreen(1)],
            Vec::new(),
            vec![super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 0,
            }],
            None,
            false,
            false,
            false,
            true,
            false,
        );
        assert!(plan1.direct_scanout.is_some());
        assert!(plan1.underlay.is_none());
        let id1 = core.allocate_submission_id();
        core.mark_frame_submitted(super::super::SubmittedFrame::DirectScanout {
            submission: super::super::OutputSubmission {
                id: id1,
                output_id: None,
                scene: plan1.scene,
                in_frame_surfaces: plan1.in_frame_surfaces,
                surface_revisions: plan1.surface_revisions,
                presentation_feedbacks: plan1.presentation_feedbacks,
                zero_copy: true,
                effects: plan1.effects,
                scene_build_duration: std::time::Duration::ZERO,
                render_submit_duration: std::time::Duration::ZERO,
                commit_duration: std::time::Duration::ZERO,
                submitted_at: std::time::Instant::now(),
                protected: plan1.protected,
                async_flip: false,
            },
            scanout: super::super::ExternalScanoutFb::test_dummy(None),
            damage_blobs: Vec::new(),
            cursor_slot: None,
            cursor_release_tokens: Vec::new(),
        });
        assert!(core.finish_page_flip(id1).is_some());

        // Frame 2: Add an overlay/bar item above it -> Underlay with TransparentCutout.
        let top_bar = item(
            2,
            RectI::new(0, 0, 1920, 32).unwrap(),
            u8::MAX,
            super::super::SceneItemMask::None,
            RectI::new(0, 0, 1920, 32).unwrap(),
        );
        let plan2 = build_frame_plan_with_core(
            out_bounds,
            out_bounds,
            false,
            &mut core,
            vec![make_fullscreen(2), top_bar.clone()],
            Vec::new(),
            vec![
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Content,
                    item_index: 0,
                },
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Overlay,
                    item_index: 1,
                },
            ],
            None,
            false,
            false,
            false,
            true,
            false,
        );
        assert!(plan2.direct_scanout.is_none());
        let pending2 = plan2.underlay.as_ref().expect("frame 2 underlay");
        assert!(has_cutout(&pending2.overlay.frame_elements));
        submit_underlay_and_flip(
            &mut core,
            (surface_key(1), out_bounds),
            Some(&pending2.overlay),
            1,
            plan2.surface_revisions,
        );

        // Frame 3: Add SurfaceBlurBackdrop above it -> Composited, full output damaged, no TransparentCutout.
        let blur_rect = RectI::new(200, 150, 200, 200).unwrap();
        let plan3 = build_frame_plan_with_core(
            out_bounds,
            out_bounds,
            false,
            &mut core,
            vec![make_fullscreen(3), top_bar],
            Vec::new(),
            vec![
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Content,
                    item_index: 0,
                },
                super::super::RecordedFrameElement::Effect {
                    phase: crate::render::FramePhase::OverWindow,
                    element: crate::render::EffectElement::SurfaceBlurBackdrop {
                        region: crate::render::BlurRegion {
                            bounds: blur_rect,
                            rects: std::rc::Rc::from([blur_rect]),
                        },
                        style: crate::render::BlurVisualStyle { radius: 8, passes: 2 },
                        alpha: u8::MAX,
                    },
                },
                super::super::RecordedFrameElement::Texture {
                    phase: crate::render::FramePhase::Overlay,
                    item_index: 1,
                },
            ],
            None,
            false,
            false,
            false,
            true,
            false,
        );
        assert!(plan3.underlay.is_none());
        assert!(plan3.direct_scanout.is_none());
        assert!(!has_cutout(&plan3.frame_elements));
        let mut remaining = DamageRegion::from_rect(out_bounds);
        remaining.subtract_region(&plan3.damage);
        assert!(remaining.is_empty());
        submit_composited_and_flip(&mut core, plan3);

        // Frame 4: Remove bar + blur -> returns to DirectScanout cleanly.
        let plan4 = build_frame_plan_with_core(
            out_bounds,
            out_bounds,
            false,
            &mut core,
            vec![make_fullscreen(4)],
            Vec::new(),
            vec![super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 0,
            }],
            None,
            false,
            false,
            false,
            true,
            false,
        );
        assert!(plan4.direct_scanout.is_some());
        assert!(plan4.underlay.is_none());
        assert_eq!(plan4.scanout_candidate, Some(surface_key(1)));
    }

    #[test]
    fn cursor_hw_sw_hw_handoff_tracks_software_cursor_and_damages_old_position() {
        let out_bounds = output_bounds();
        let cursor_bounds = RectI::new(80, 40, 24, 24).unwrap();
        let make_hw_cursor = || super::super::CursorPlaneCandidate {
            x: cursor_bounds.x,
            y: cursor_bounds.y,
            hotspot_x: 0,
            hotspot_y: 0,
            slot: 0,
            completion: crate::render::RenderCompletion {
                in_fence_fd: None,
                used_blocking_fallback: false,
            },
        };

        let make_scene = |bg_damaged: bool| {
            let mut bg =
                item(1, out_bounds, u8::MAX, super::super::SceneItemMask::None, out_bounds);
            bg.opaque = true;
            bg.opaque_region = DamageRegion::from_rect(out_bounds);
            if !bg_damaged {
                bg.damage.clear();
            }
            let sw_cursor = cursor_item(cursor_bounds, 11);
            let elements = vec![super::super::RecordedFrameElement::Texture {
                phase: crate::render::FramePhase::Content,
                item_index: 0,
            }];
            (vec![bg], vec![sw_cursor], elements)
        };

        let mut core = super::super::output_pipeline::OutputPipelineCore::new();

        // Frame 1: hardware cursor active -> software cursor omitted from frame_elements.
        let (items1, sw1, elems1) = make_scene(true);
        let plan1 = build_frame_plan_with_core(
            out_bounds,
            out_bounds,
            false,
            &mut core,
            items1,
            sw1,
            elems1,
            Some(make_hw_cursor()),
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(plan1.frame_elements.len(), 1);
        assert!(plan1
            .items
            .iter()
            .all(|i| i.state.key != super::super::SceneItemKey::Cursor));
        submit_composited_and_flip(&mut core, plan1);
        assert!(!core.last_presented_has_software_cursor());

        // Frame 2: hardware cursor unavailable -> software cursor incorporated and its bounds damaged.
        let (items2, sw2, elems2) = make_scene(false);
        let plan2 = build_frame_plan_with_core(
            out_bounds, out_bounds, false, &mut core, items2, sw2, elems2, None, false, false,
            false, false, false,
        );
        assert_eq!(plan2.frame_elements.len(), 2);
        assert_eq!(plan2.items[1].state.key, super::super::SceneItemKey::Cursor);
        assert!(plan2.damage.covers_rect(cursor_bounds));
        submit_composited_and_flip(&mut core, plan2);
        assert!(core.last_presented_has_software_cursor());

        // Frame 3: hardware cursor returns -> software cursor omitted again and old SW bounds damaged.
        let (items3, sw3, elems3) = make_scene(false);
        let plan3 = build_frame_plan_with_core(
            out_bounds,
            out_bounds,
            false,
            &mut core,
            items3,
            sw3,
            elems3,
            Some(make_hw_cursor()),
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(plan3.frame_elements.len(), 1);
        assert!(plan3
            .items
            .iter()
            .all(|i| i.state.key != super::super::SceneItemKey::Cursor));
        assert!(plan3.damage.covers_rect(cursor_bounds));
        submit_composited_and_flip(&mut core, plan3);
        assert!(!core.last_presented_has_software_cursor());
    }
}
