# Plan: M4a — Scene Correctness, Animation Damage & Partial Damage Tracking

## Summary

Fixes all remaining masked scene/animation/scaling damage bugs (`1-#6`, `2-#4`, `2-#3`, `7-#12`, `2-#11d`, `2-#11e`) first per **D3**, and then activates real partial damage tracking end-to-end (`1-#1`, `2-#1`, `2-#5`) across `OutputPipeline`, `render_planner`, `wl_surface`, `state`, `visual`, `output_scale`, and `drm`. `ENABLE_DAMAGE` is already `true` (`src/main.rs:235`), so landing the masked correctness fixes in Phases P1–P3 before activating unaccumulated damage history, cursor-invariant scene diffing, prior-frame effect diffing, fixed-point blur backdrop expansion, and `preserve_contents` in Phase P4 guarantees every intermediate commit stays visually artifact-free.

## Prerequisites
- M1, M2a, M2b, M2c, M2d, M3a, M3b, and M3c committed and green on `render-review`.
- Runs in its own git worktree (e.g. `.claude/worktrees/rr-m4a`) in Wave 1 in parallel with M6a (or sequentially on `render-review`).

## Read First
- `RENDER_REVIEW_DESIGN.md` — Architecture §5, Decisions **D3**, Milestone **M4a**.
- `RENDER_REVIEW/1-frame-submission.md` — Findings `1-#1`, `1-#6`.
- `RENDER_REVIEW/2-scene-planning.md` — Findings `2-#1`, `2-#3`, `2-#4`, `2-#5`, `2-#11d`, `2-#11e`.
- `RENDER_REVIEW/7-animations.md` — Finding `7-#12`.
- `src/drm/output_pipeline.rs` (`OutputPipelineCore`, `accumulate_damage_from_age`, `finish_page_flip`, `mark_render_failed`, `snapshot_pending_damage`).
- `src/drm/render_planner.rs` (`collect_output_render_plan`, `build_frame_plan`, `incorporate_software_cursor`, `scene_change_damage`, `damage_live_workspace_transition`).
- `src/drm.rs` (`FramePlan`, `OutputSubmission`, `SubmittedFrame`, `push_scene_items_from_snapshots`, `collect_submission_metadata`, `scale_scene_items`, `render_frame`, `submit_render_buffer`).
- `src/wayland_objects/wl_surface.rs` (`OnScreen`, `SurfaceRenderState`, `apply_surface_payload`, `render_state_at`, `take_render_state_at`, `activate_mapped_state`, `retire_current`, `force_unmap_for_role_dismissal`).
- `src/state.rs` (`geometry_sample_influence`, `root_surface_motion_bounds`, `window_render_mapping_with_logical_fallback`, `root_surface_visual_damage_rect`, `advance_visual_animations_filtered`, `popup_child_surfaces`, `surface_scene_bounds_with_ref`).
- `src/render/visual.rs` (`map_layout_rect`), `src/output_scale.rs` (`RectI::scaled`, `RectI::scaled_out`, `DamageRegion`).

## What It Is, and What It Is Not
- **What works when done:**
  - `force_full_redraw` requests arriving while a flip is in flight are generation-tracked and never dropped by the completing flip (`1-#6`).
  - Translucent windows (`alpha < 255` or `alpha_multiplier < u32::MAX`) never occlude underlying items and always mark `state_has_alpha = true` (`2-#4`).
  - Subsurface/popup layout-to-visual mapping rounds edges consistently without 1px seams (`2-#11d`), and scaled opaque regions round strictly inward so fractional-scale edge pixels are never falsely occluded (`2-#11e`).
  - Surface damage is tracked per output via a bounded commit-damage ring keyed by `content_revision`, and `wp_presentation_feedback` is drained only after visibility culling and texture import succeed (`2-#3`).
  - Animation damage covers active posed bounds (including alpha-only changes, settling back to logical bounds, and attached popups/subsurfaces outside the frame rect) (`7-#12`).
  - `damage_history` records unaccumulated frame damage (shrinking back to local damage after a full redraw), `live_workspace_transition` applies inside `build_frame_plan`, hardware-cursor movement never triggers full-output restack redraws, and effect changes diff prior vs. current `RecordedEffectState` with fixed-point blur `padded_blur_rect` expansion, blur-aware occlusion, and `preserve_contents = true` (`1-#1`, `2-#1`, `2-#5`).
- **What is out of scope:**
  - Fullscreen `Top`-layer suppression, occlusion-aware direct scanout, `TimelinePoint` `IN_FENCE_FD`, and KMS framebuffer caching -> **M4b**.
  - Color/HDR transforms and unquantized `f32` effect colors -> **M6a**.
  - Interactive `Warp` lag, `target_present` animation sampling, and workspace transition pointer picking -> **M7**.
  - Cached SHM uploads and `DamageRegion` rect-count cap -> **M8a**.

## Decisions This Plan Relies On
| ID | Summary |
|---|---|
| **D3** | Fix all masked correctness bugs (`1-#6`, `2-#4`, `2-#11d/e`, `2-#3`, `7-#12`) in Phases P1–P3 *before* activating partial damage (`1-#1`, `2-#1`, `2-#5`) in Phase P4. |

## Versions
No new dependencies.

## Phase Dependency Graph
- `M4a-P1` (`output_pipeline.rs`, `visual.rs`, `output_scale.rs`, `drm.rs`) -> independent of `M4a-P3`.
- `M4a-P2` (`wl_surface.rs`, `output_pipeline.rs`, `kms_submit.rs`, `render_planner.rs`, `drm.rs`) -> depends on `M4a-P1` (`output_pipeline.rs`, `drm.rs`).
- `M4a-P3` (`state.rs`) -> independent of `M4a-P1`/`M4a-P2` (disjoint file `src/state.rs`; can run sequentially or right after P2).
- `M4a-P4` (`output_pipeline.rs`, `kms_submit.rs`, `render_planner.rs`, `drm.rs`) -> depends on `M4a-P1`, `M4a-P2`, and `M4a-P3` (strict D3 gate!).

---

## Phase M4a-P1: Generation-Tracked `force_full_redraw`, Opacity Occlusion, Edge Mapping & Inward Opaque Scaling (`1-#6`, `2-#4`, `2-#11d`, `2-#11e`)

**Goal:** Fix four masked rendering/occlusion bugs so later partial-damage activation never drops full-redraw requests, falsely occludes behind translucent or fractionally scaled surfaces, or introduces 1px subsurface seams during window animations.

**Edit:**
- `src/drm/output_pipeline.rs`
- `src/render/visual.rs`
- `src/output_scale.rs`
- `src/drm.rs`

**Contracts:**

1. **Generation-tracked `force_full_redraw` (`1-#6`, `src/drm/output_pipeline.rs`):**
   - Replace `force_full_redraw: bool` on `OutputPipelineCore` with:
     ```rust
     force_full_redraw_generation: u64,
     completed_full_redraw_generation: u64,
     planned_full_redraw_generation: Option<u64>,
     submitted_full_redraw_generation: Option<u64>,
     ```
   - `OutputPipeline::new` sets `force_full_redraw_generation: 1`, `completed_full_redraw_generation: 0`, `planned_full_redraw_generation: None`, `submitted_full_redraw_generation: None`.
   - `OutputPipelineCore::Default` has all 4 fields `0`/`None` (`force_full_redraw() == false`); update existing `OutputPipelineCore` test struct literals in `output_pipeline.rs` that set `force_full_redraw: true` to set `force_full_redraw_generation: 1, completed_full_redraw_generation: 0` (and `false` -> `0, 0`).
   - Methods on `OutputPipelineCore` (and delegated on `OutputPipeline`):
     ```rust
     fn force_full_redraw(&self) -> bool {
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
     ```
   - In `snapshot_pending_damage(&mut self)` (called once per frame plan in `build_frame_plan`): also record `self.planned_full_redraw_generation = Some(self.force_full_redraw_generation);`.
   - In `mark_frame_submitted(&mut self, frame: SubmittedFrame)`: latch `self.submitted_full_redraw_generation = Some(self.planned_full_redraw_generation.unwrap_or(self.force_full_redraw_generation));` (so both planned submissions and unit tests that construct a `SubmittedFrame` directly capture the generation at submit time, and any `set_force_full_redraw(true)` called *after* `mark_frame_submitted` bumps the generation above `submitted_full_redraw_generation` and survives `finish_page_flip`).
   - In `mark_frame_idle(&mut self)`: clear `self.planned_full_redraw_generation = None;`.
   - In `take_in_flight_presentation_feedbacks_for_discard(&mut self)`: clear `self.submitted_full_redraw_generation = None;`.
   - In `mark_render_failed(&mut self)` (`OutputPipelineCore`): call `self.set_force_full_redraw(true)`, clear `self.planned_full_redraw_generation = None` and `self.submitted_full_redraw_generation = None`.
   - In `restore_buffers(&mut self, ...)` (`OutputPipeline`): call `self.core.set_force_full_redraw(true)`, clear `self.core.planned_full_redraw_generation = None` and `self.core.submitted_full_redraw_generation = None`.
   - In `finish_page_flip`:
     - `SubmittedFrame::Composited` arm: take `let submitted_gen = self.submitted_full_redraw_generation.take();` and if `let Some(gen) = submitted_gen`, set `self.completed_full_redraw_generation = self.completed_full_redraw_generation.max(gen);` and if `self.planned_full_redraw_generation.is_some_and(|planned| planned <= gen)` clear `self.planned_full_redraw_generation = None`.
     - `SubmittedFrame::DirectScanout` arm: clear `submitted_full_redraw_generation = None`, `planned_full_redraw_generation = None`, and call `self.set_force_full_redraw(true)`.
   - In `preserve_render_buffer_contents`: check `!self.core.force_full_redraw()` instead of `!self.core.force_full_redraw`.
   - In `accumulate_damage_from_age`: check `self.force_full_redraw()` instead of `self.force_full_redraw`.
   - Update `stopping_commits_blocks_render_and_marks_a_full_redraw` (`output_pipeline.rs:592, 596`) to use `core.set_force_full_redraw(false)` and `assert!(core.force_full_redraw())`.

2. **Opacity-aware occlusion & `state_has_alpha` (`2-#4`, `src/drm.rs:10175-10185, 10698-10722`):**
   - Replace `multiplier_hides_opaque_region` (and update test import at `src/drm.rs:15536`) with:
     ```rust
     fn opacity_hides_opaque_region(
         opaque_region: DamageRegion,
         opaque: bool,
         alpha: u8,
         alpha_multiplier: u32,
     ) -> (DamageRegion, bool) {
         if alpha < u8::MAX || alpha_multiplier < u32::MAX {
             (DamageRegion::new(), false)
         } else {
             (opaque_region, opaque)
         }
     }
     ```
   - In `push_scene_items_from_snapshots` (`src/drm.rs:10698-10722`):
     - Call `opacity_hides_opaque_region(opaque_region, opaque, alpha, surface_state.alpha_multiplier)`.
     - Set `state_has_alpha: buffer.format().has_alpha || alpha < u8::MAX || surface_state.alpha_multiplier < u32::MAX`.
   - Update existing test `alpha_multiplier_below_one_is_not_opaque` (`src/drm.rs:16923`) to call `opacity_hides_opaque_region` and add a check for `alpha < u8::MAX`.

3. **Edge-based `map_layout_rect` (`2-#11d`, `src/render/visual.rs:430-445`):**
   ```rust
   pub fn map_layout_rect(logical: RectI, visual: RectI, rect: RectI) -> RectI {
       if logical.width <= 0 || logical.height <= 0 || rect == logical {
           return if rect == logical { visual } else { rect };
       }
       let scale_x = f64::from(visual.width) / f64::from(logical.width);
       let scale_y = f64::from(visual.height) / f64::from(logical.height);
       let x1 = round_to_i32(f64::from(visual.x) + (f64::from(rect.x) - f64::from(logical.x)) * scale_x);
       let y1 = round_to_i32(f64::from(visual.y) + (f64::from(rect.y) - f64::from(logical.y)) * scale_y);
       let x2 = round_to_i32(f64::from(visual.x) + (f64::from(rect.x2()) - f64::from(logical.x)) * scale_x);
       let y2 = round_to_i32(f64::from(visual.y) + (f64::from(rect.y2()) - f64::from(logical.y)) * scale_y);
       RectI::from_extents(x1, y1, x2.max(x1), y2.max(y1)).unwrap_or(rect)
   }
   ```

4. **Inward opaque region scaling (`2-#11e`, `src/output_scale.rs`, `src/drm.rs:12337-12353`):**
   - In `src/output_scale.rs` on `RectI` (matching `pub(crate) fn` visibility of `scaled` / `scaled_out`):
     ```rust
     /// Map a logical opaque rectangle strictly inside the covered physical pixels.
     ///
     /// Returns `None` when rounding inward collapses the rectangle to zero width or height.
     pub(crate) fn scaled_in(self, scale: FractionalScale) -> Option<Self> {
         if scale.is_one() {
             return Some(self);
         }
         let x1 = scale.scale_edge_ceil(self.x);
         let y1 = scale.scale_edge_ceil(self.y);
         let x2 = scale.scale_edge_floor(self.x2());
         let y2 = scale.scale_edge_floor(self.y2());
         if x2 <= x1 || y2 <= y1 {
             return None;
         }
         RectI::from_extents(x1, y1, x2, y2)
     }
     ```
   - In `src/output_scale.rs` on `DamageRegion` (reusing `scale_region` at `output_scale.rs:121`):
     ```rust
     pub(crate) fn scaled_in(&self, scale: FractionalScale) -> Self {
         if scale.is_one() {
             return self.clone();
         }
         scale_region(self, |rect| rect.scaled_in(scale))
     }
     ```
   - In `scale_scene_items` (`src/drm.rs:12346-12348`):
     - Replace `item.opaque_region = item.opaque_region.scaled(scale);` with `item.opaque_region = item.opaque_region.scaled_in(scale);`.
     - After `item.opaque_region.intersect_rect(bounds);`, if `item.opaque_region.is_empty()` set `item.opaque = false;`.

**Steps:**
1. Update `OutputPipelineCore` and `OutputPipeline` in `src/drm/output_pipeline.rs` for generation-tracked `force_full_redraw`, and adapt existing `OutputPipelineCore` test literals.
2. Update `multiplier_hides_opaque_region` -> `opacity_hides_opaque_region` and `push_scene_items_from_snapshots` (`state_has_alpha`) in `src/drm.rs`.
3. Update `map_layout_rect` in `src/render/visual.rs` to edge-based rounding.
4. Add `RectI::scaled_in` and `DamageRegion::scaled_in` in `src/output_scale.rs` and use `scaled_in` + empty-region `item.opaque = false` in `scale_scene_items` (`src/drm.rs`).

**Tests:**
- `src/drm/output_pipeline.rs`:
  - `force_full_redraw_queued_during_in_flight_flip_survives_flip_completion`: plans & submits frame 1 while `force_full_redraw()` is true, calls `set_force_full_redraw(true)` while flip 1 is in flight, completes flip 1 -> asserts `force_full_redraw()` is STILL `true`; then plans, submits, and completes flip 2 -> asserts `force_full_redraw()` becomes `false`.
- `src/drm.rs`:
  - Update `alpha_multiplier_below_one_is_not_opaque` (or add `window_alpha_below_max_clears_opaque_region`): asserts `alpha = 200, alpha_multiplier = u32::MAX` clears `opaque_region` and returns `opaque == false`.
  - `scale_scene_items_rounds_opaque_region_inward_at_fractional_scale`: builds an opaque item at `(1, 1, 3, 3)` scaled at `1.25` (`v120 = 150`) and asserts `item.opaque_region` stays strictly inside fractional edges (`x1 = ceil(1.25) = 2`, `x2 = floor(5.0) = 5`) and a 1px-wide item whose inward rect collapses clears `item.opaque` to `false`.
- `src/render/visual.rs`:
  - `map_layout_rect_preserves_shared_edge_between_adjacent_subsurfaces`: maps two adjacent subsurfaces `(0, 0, 10, 10)` and `(10, 0, 10, 10)` with a fractional visual scale (e.g. `logical = 0..20`, `visual = 0..13`) and asserts `mapped_a.x2() == mapped_b.x` (zero seam, zero overlap).
- `src/output_scale.rs`:
  - `rect_scaled_in_rounds_edges_inward_and_collapses_tiny_rects`: tests `1.25x` (`v120 = 150`) on a normal rect and a 1px rect at fractional offset that collapses to `None`.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- output_pipeline visual::tests output_scale drm::`

**Commit:** `Fix force_full_redraw generation tracking, opacity occlusion, edge mapping, and inward opaque scaling`

---

## Phase M4a-P2: Per-Output Surface Damage Ring & Deferred Presentation Feedback (`2-#3`)

**Goal:** Track committed surface damage per output using a bounded `(content_revision, DamageRegion)` ring on `WlSurface` + `last_surface_revisions` per `OutputPipelineCore`, and defer draining `wp_presentation_feedback` until visibility culling and texture import succeed.

**Edit:**
- `src/wayland_objects/wl_surface.rs`
- `src/drm/output_pipeline.rs`
- `src/drm/kms_submit.rs`
- `src/drm/render_planner.rs`
- `src/drm.rs`

**Contracts:**

1. **Bounded commit-damage ring & feedback drain on `WlSurface` (`src/wayland_objects/wl_surface.rs`):**
   - Constant: `const SURFACE_DAMAGE_HISTORY_CAP: usize = 32;`
   - Invariant: *whenever `on_screen.logical_size.is_some()`, every revision `r` in `(damage_history_evicted_revision, content_revision]` is present in `damage_history`.*
   - Add two fields to `OnScreen` (keeping existing `damage: DamageRegion` populated as today so existing unit tests at `wl_surface.rs:8755, 8890` keep passing unchanged):
     ```rust
     damage_history: std::collections::VecDeque<(u64, DamageRegion)>,
     damage_history_evicted_revision: u64,
     ```
   - Initialize both in `OnScreen::default()` (`VecDeque::new()`, `0`) and every `OnScreen { .. }` struct literal (`wl_surface.rs:2377, 3149, 4416, 4499, 5029`):
     - Unmap paths `unmap_due_to_parent_loss` (`2377`) and `Some(None)` unmap in `apply_surface_payload` (`3149`): set `damage_history: VecDeque::new()`, `damage_history_evicted_revision: content_revision` (the newly bumped `rev`).
     - Mapped paths `activate_mapped_state` (`4499`) and `test_map` (`4416`): compute `let rev = self.next_content_revision();` and `let initial_damage = Self::full_damage_for_logical_size(...);`, and initialize `damage_history: VecDeque::from([(rev, initial_damage.clone())])`, `damage_history_evicted_revision: rev.saturating_sub(1)`.
     - Test helper `make_surface` (`5029`): has `content_revision: 1`, `logical_size: Some(...)`, empty `damage` -> set `damage_history: VecDeque::new()`, `damage_history_evicted_revision: 1` (so any `last_revision < 1` falls back to full bounds instead of returning empty!).
     - `retire_current` (`4528`, also called by `force_unmap_for_role_dismissal` at `4321`): `self.on_screen.damage_history.clear(); self.on_screen.damage_history_evicted_revision = self.on_screen.content_revision;`.
     - In `apply_surface_payload` (`3265-3267`):
       - When `matches!(payload.buffer, Some(Some(_)))`, `activate_mapped_state` ALREADY bumped `content_revision` and initialized `damage_history = [(rev, full_damage)]` — do NOT bump `content_revision` a second time or push a duplicate entry!
       - Otherwise, if `self.on_screen.logical_size.is_some() && (changes.buffer_changed || changes.mapping_changed || !committed_damage.is_empty())`:
         - Bump `self.on_screen.content_revision = self.next_content_revision();`
         - Push `(self.on_screen.content_revision, committed_damage.clone())` to `self.on_screen.damage_history`; while `self.on_screen.damage_history.len() > SURFACE_DAMAGE_HISTORY_CAP`, pop front `(evicted_rev, _)` and set `self.on_screen.damage_history_evicted_revision = self.on_screen.damage_history_evicted_revision.max(evicted_rev);`.
   - Add `pub content_revision: u64` to `SurfaceRenderState`, populated from `self.on_screen.content_revision` in `render_state_at`.
   - Add two public methods on `WlSurface`:
     ```rust
     /// Surface damage in global coordinates since `last_revision` was presented on an output,
     /// given the surface's already-resolved global top-left `(origin_x, origin_y)`.
     ///
     /// Returns an empty region when `last_revision` matches the current revision, the union of
     /// committed damage entries since `last_revision` when still in the ring, or the full surface
     /// bounds when the surface is new to this output or older revisions were evicted.
     pub fn damage_since_at_origin(
         &self,
         last_revision: Option<u64>,
         origin_x: i32,
         origin_y: i32,
     ) -> DamageRegion {
         let Some(logical_size) = self.on_screen.logical_size else {
             return DamageRegion::new();
         };
         let current = self.on_screen.content_revision;
         if last_revision == Some(current) {
             return DamageRegion::new();
         }
         if let Some(last) = last_revision {
             if last < current && last >= self.on_screen.damage_history_evicted_revision {
                 let mut region = DamageRegion::new();
                 for (rev, entry) in &self.on_screen.damage_history {
                     if *rev > last {
                         region.add_region(entry);
                     }
                 }
                 return region.translated(origin_x, origin_y);
             }
         }
         RectI::new(origin_x, origin_y, logical_size.width, logical_size.height)
             .map(DamageRegion::from_rect)
             .unwrap_or_default()
     }

     pub fn take_presentation_feedbacks(&mut self) -> Vec<SurfacePresentationFeedback> {
         std::mem::take(&mut self.on_screen.presentation_feedbacks)
     }
     ```
   - Keep `take_render_state_at` intact for existing unit tests (`wl_surface.rs:9592`, `color_management/tests.rs:1316,1394`, `wp_alpha_modifier_v1.rs:256`).

2. **Per-output `last_surface_revisions` (`src/drm/output_pipeline.rs`, `src/drm/kms_submit.rs`, `src/drm/render_planner.rs`, `src/drm.rs`):**
   - Import `BTreeMap` in `src/drm/output_pipeline.rs:1` (`use std::{collections::{BTreeMap, VecDeque}, time::Instant};`).
   - On `OutputPipelineCore`: add `last_surface_revisions: BTreeMap<SurfaceKey, u64>` (default empty).
   - Expose `OutputPipeline::last_surface_revision(&self, surface: SurfaceKey) -> Option<u64>` (reads `self.core.last_surface_revisions.get(&surface).copied()`).
   - Add `pub(crate) content_revision: u64` on `SceneItem` (NOT on `SceneItemState` — keeping `scene_change_damage`'s full-bounds branch unchanged so same-buffer partial SHM damage still takes the `else { base_damage.add_region(&current.damage) }` path! Update all 15 `SceneItem {` literals in `src/drm.rs`: `9842, 10241, 10700, 11789, 13889, 14658, 14713, 14808, 14964, 15036, 15198, 15234, 15425, 15601, 18115`, plus `render_planner.rs:479`, using `0` for non-surface / test items).
   - Add `surface_revisions: Vec<(SurfaceKey, u64)>` on `FramePlan` and `OutputSubmission` (returned as a 4th tuple element from `collect_submission_metadata(&items, &software_cursor_items)` whenever `item.state.surface_key == Some(key)` — update its 3 test call sites in `src/drm.rs:16529, 16572, 16700`).
   - Thread `surface_revisions` through `OutputPipeline::build_submission`, `DrmOutput::build_submission`, `kms_submit::submit_render_buffer`, `kms_submit::submit_direct_scanout`, `Drm::submit_render_buffer` (**both** async `:4786` and sync `:5044` paths), `Drm::submit_direct_scanout` (**both** async `:5186` and sync `:5316` paths), and `render_frame` (passing `surface_revisions.clone()` into `kms_submit::submit_direct_scanout` alongside `scene.clone()` / `in_frame_surfaces.clone()` so direct-scanout failure fallthrough still owns `surface_revisions`, and reassigning `surface_revisions = fallback_plan.surface_revisions;` at `src/drm.rs:8557-8565`!).
   - In `OutputPipelineCore::finish_page_flip`: for BOTH `SubmittedFrame::Composited` and `SubmittedFrame::DirectScanout`, replace `self.last_surface_revisions` with `submission.surface_revisions.iter().copied().collect()`. (Replacing rather than merging ensures a surface that leaves an output and later returns gets full damage on re-entry!)
   - In `OutputPipelineCore::mark_render_failed` and `restore_buffers`: leave `last_surface_revisions` alone on `mark_render_failed` (the previous on-screen frame is still displayed; `force_full_redraw` already forces a full repaint), and clear `last_surface_revisions.clear()` in `restore_buffers`.

3. **Read-only snapshot traversal + deferred damage & feedback drain (`src/drm.rs`):**
   - In `collect_lock_surface_snapshots_bounded` (`src/drm.rs:9899`) and `collect_surface_snapshots_bounded` (`src/drm.rs:9966`):
     - Replace `surface_obj.take_render_state_at(surface, base_x, base_y)` with `let mut surface_state = surface_obj.render_state_at(base_x, base_y)?; surface_state.surface = Some(surface);` (no mutation of `wl_surface` during traversal!).
   - **CRITICAL offscreen-capture distinction (`render_prepared_toplevels` at `src/drm.rs:8077`):**
     - Add `consume_for_output: bool` parameter to `push_scene_items_from_snapshots`:
       - Pass `consume_for_output = false` at `src/drm.rs:8077` (`render_prepared_toplevels` offscreen toplevel capture): sets `damage = DamageRegion::from_rect(bounds)` intersected with `output_bounds`, sets `presentation_feedbacks = Vec::new()`, and NEVER mutates `WlSurface` (preventing blank offscreen captures and preventing stolen presentation feedbacks!).
       - Pass `consume_for_output = true` at the 5 output-presentation call sites (`src/drm.rs:9818, 10959, 12067, 12130, 12585`).
   - Extract `fn import_client_texture_parts(single_pixel_textures: &mut crate::render::single_pixel::SinglePixelTextures, renderer: &mut dyn Renderer, buffer: &crate::buffer_content::BufferContent) -> Option<Rc<dyn Texture>>` (called by `import_client_texture(drm: &mut Drm, buffer)` so `push_scene_items_from_snapshots` can split `drm` into disjoint field borrows without `E0502`!).
   - Factor the per-snapshot body into a testable helper:
     ```rust
     fn push_scene_items_from_snapshots_with(
         items: &mut Vec<SceneItem>,
         objects: &mut Box<crate::state::IndexMap<ObjectId, Box<dyn Object>>>,
         output_bounds: RectI,
         snapshots: Vec<crate::wayland_objects::wl_surface::SurfaceRenderState>,
         allow_direct_scanout: bool,
         root_clip: Option<WindowClip>,
         root_clip_under_border: bool,
         alpha: u8,
         content_mapping: Option<crate::render::RectMapping>,
         output_scale: crate::state::FractionalScale,
         output_color: Option<&ImageDescription>,
         consume_for_output: bool,
         primary_has_in_fence_fd: bool,
         mut last_surface_revision: impl FnMut(SurfaceKey) -> Option<u64>,
         mut import_texture: impl FnMut(&crate::buffer_content::BufferContent) -> Option<Rc<dyn Texture>>,
         mut make_direct_scanout: impl FnMut(&crate::buffer_content::DmaBufContent) -> Option<DrmFrameBuffer>,
     )
     ```
     - In `push_scene_items_from_snapshots`, split `let Drm { outputs, single_pixel_textures, renderer, .. } = drm;`, borrow `let output = outputs.get(&drm_crtc_id);` once (shared immutable `Option<&DrmOutput>` for `primary_has_in_fence_fd`, `last_surface_revision`, and `make_direct_scanout`), and pass `|buffer| import_client_texture_parts(single_pixel_textures, renderer.as_mut(), buffer)` as `import_texture` (disjoint borrows, zero `E0502`!).
     - Inside the loop, **ONLY AFTER** `RectI::new`, `bounds_visible_on_output`, AND `import_texture(buffer)` ALL succeed:
       - If `consume_for_output`:
         - Look up `let last_rev = last_surface_revision(surface);`
         - Compute `let mut damage = objects.try_ref_object::<WlSurface>(surface.object_id()).map(|wl| wl.damage_since_at_origin(last_rev, surface_state.x, surface_state.y)).unwrap_or_else(|| DamageRegion::from_rect(bounds));`
         - Intersect `damage` with `bounds` and `output_bounds`.
         - Drain `let presentation_feedbacks = objects.try_ref_object_mut::<WlSurface>(surface.object_id()).map(|wl| wl.take_presentation_feedbacks()).unwrap_or_default();`.
       - Else (`consume_for_output == false`):
         - `let mut damage = DamageRegion::from_rect(bounds); damage.intersect_rect(output_bounds);`
         - `let presentation_feedbacks = Vec::new();`
       - Store `content_revision: surface_state.content_revision` and `presentation_feedbacks` on the pushed `SceneItem`.
   - Note on `build_surface_cursor_plane_request` (`src/drm.rs:11030`): when seat0 uses a hardware cursor plane, `collect_software_cursor_items` STILL runs (`drm.rs:11963-11976`) with `consume_for_output = true`, so cursor surface feedbacks and `surface_revisions` are collected into `software_cursor_items` -> `collect_submission_metadata` -> `OutputSubmission`.

**Steps:**
1. Update `OnScreen`, `SurfaceRenderState`, `apply_surface_payload`, `activate_mapped_state`, `test_map`, `make_surface`, `retire_current`, unmap sites, and add `damage_since_at_origin` + `take_presentation_feedbacks` in `src/wayland_objects/wl_surface.rs`.
2. Add `last_surface_revisions` and `surface_revisions` plumbing in `src/drm/output_pipeline.rs`, `src/drm/kms_submit.rs`, `src/drm/render_planner.rs`, and `src/drm.rs` (including all 15 `SceneItem` literals, async+sync submit paths, `fallback_plan`, and 3 `collect_submission_metadata` test sites).
3. Switch `collect_lock_surface_snapshots_bounded` and `collect_surface_snapshots_bounded` to read-only `render_state_at`, extract `push_scene_items_from_snapshots_with`, and wire `consume_for_output` (`false` in `render_prepared_toplevels`, `true` at the 5 output-presentation call sites).
4. Update `output_pipeline::tests::test_submission` and `render_planner::tests::item` for `surface_revisions` / `content_revision`.

**Tests:**
- `src/wayland_objects/wl_surface.rs`:
  - `damage_since_at_origin_tracks_independent_outputs_and_handles_eviction`: commits 2 distinct partial-damage updates (rev 2 at `(0,0,10,10)`, rev 3 at `(20,20,5,5)`):
    - Output A at `Some(1)` sees union of both rects; Output B at `Some(2)` sees only `(20,20,5,5)`; Output C at `Some(3)` sees empty; Output D at `None` sees full bounds.
    - Commits `SURFACE_DAMAGE_HISTORY_CAP + 2` more updates so rev 2 is evicted -> `damage_since_at_origin(Some(2), ...)` falls back to full bounds.
    - Also verifies `retire_current()` sets `damage_history_evicted_revision == content_revision` so stale revisions never return empty damage after re-map.
- `src/drm.rs`:
  - `culled_or_import_failed_or_offscreen_capture_surface_preserves_presentation_feedbacks`: calls `push_scene_items_from_snapshots_with` directly (no real `Drm` needed!) for three cases on a mapped surface carrying a pending `wp_presentation_feedback`:
    1. Outside `output_bounds` (culled) with `consume_for_output = true` -> feedback stays on `WlSurface`.
    2. Inside `output_bounds` with `import_texture = |_| None` (import failed) and `consume_for_output = true` -> feedback stays on `WlSurface`.
    3. Inside `output_bounds` with `consume_for_output = false` (offscreen toplevel capture) -> `item.damage` is full bounds (even when `last_surface_revision` equals current!) AND feedback stays on `WlSurface`.
    4. Inside `output_bounds` with `consume_for_output = true` and successful `import_texture` -> feedback IS drained onto `item.presentation_feedbacks`.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- wl_surface::tests drm:: output_pipeline color_management::tests wp_alpha_modifier`

**Commit:** `Track committed surface damage per output and defer presentation feedback draining until import succeeds`

---

## Phase M4a-P3: Complete Posed Animation Damage Including Popups & Subsurfaces (`7-#12`)

**Goal:** Ensure every animation tick (alpha/focus/lifecycle, geometry motion, or settling back to logical bounds) and `root_surface_motion_bounds` computes damage from the active visual pose and includes attached popups and subsurfaces extending outside the window frame rect.

**Edit:**
- `src/state.rs`

**Contracts:**

1. **Unified posed root-tree damage helper on `State` (`src/state.rs`):**
   - Add a depth-bounded helper `root_surface_tree_global_bounds(&self, root: Resolved<WlSurfaceId>) -> Option<RectI>` (bounded by `crate::wayland_objects::wl_surface::MAX_SURFACE_TREE_DEPTH`):
     - Starts with `self.root_surface_surface_bounds_global(root).or_else(|| self.surface_scene_bounds(root))` (which covers root + all subsurfaces).
     - Traverses recursive `self.popup_child_surfaces(surface)` up to `MAX_SURFACE_TREE_DEPTH`, unioning each popup's **`self.surface_scene_bounds(popup)`** (`src/state.rs:4062`, which uses `surface_scene_origin_with_ref` + `WlSurface::local_surface_tree_bounds_from_ref`, covering the popup and all its subsurfaces — do NOT call `root_surface_surface_bounds_global(popup)`, which returns `None` for non-root popups!).
   - Add a helper `window_content_mapping_for_visual(&self, root: Resolved<WlSurfaceId>, visual_frame: Option<RectI>) -> Option<crate::render::RectMapping>`:
     - Mirrors `window_render_mapping_with_logical_fallback` (`src/state.rs:3253-3289`), substituting the supplied `visual_frame` (`Option<RectI>`) instead of reading `managed.geometry_animation.visual_rect()`, so it can compute the exact content mapping for BOTH `before_visual` and `after_visual` (including `None` -> identity/stretch at logical frame!).
   - Add `fn root_surface_posed_damage_rect(&self, surface: Resolved<WlSurfaceId>, visual_frame: Option<RectI>) -> Option<RectI>`:
     - Computes `visual_influence`:
       - If `let Some(pose) = visual_frame`, calls `self.geometry_sample_influence(surface, pose)`.
       - Else calls `self.root_surface_visual_damage_rect(surface)`.
     - Computes `tree_bounds = self.root_surface_tree_global_bounds(surface)`:
       - If `let Some(mapping) = self.window_content_mapping_for_visual(surface, visual_frame)`, maps `tree_bounds` via `mapping.map_rect(tree_bounds)`.
     - Returns the `union_rect` of `visual_influence` and mapped `tree_bounds`.

2. **Use `root_surface_posed_damage_rect` in `advance_visual_animations_filtered` and `root_surface_motion_bounds` (`src/state.rs:3217-3231, 3454-3533`):**
   - In `advance_visual_animations_filtered`:
     - Before advancing `managed`: read `before_visual = managed.geometry_animation.visual_rect()` and `before_damage = self.root_surface_posed_damage_rect(surface, before_visual)`.
     - Advance `focus_animation`, `lifecycle_animation`, `geometry_animation`; record `style_changed = previous != next` and `after_visual = managed.geometry_animation.visual_rect()`.
     - After releasing the mutable borrow on `managed`:
       - If `style_changed || before_visual != after_visual`:
         - Push `before_damage` (if `Some`).
         - Compute `after_damage = if before_visual == after_visual { None } else { self.root_surface_posed_damage_rect(surface, after_visual) }`.
         - Push `after_damage` (if `Some` and `!= before_damage`).
       - Notice this fixes ALL THREE bugs in `7-#12`:
         1. Alpha/focus/lifecycle-only change during geometry motion damages the active **posed** rect (`before_visual`), not logical!
         2. Geometry pose changes damage root + subsurfaces + popups outside the frame rect!
         3. Settling from `Some(before_visual)` to `None` (`after_visual == None`) emits BOTH `before_damage` AND `after_damage` (the settled logical rect + popups/subsurfaces)!
   - In `root_surface_motion_bounds`:
     - Compute `logical = self.root_surface_posed_damage_rect(surface, None)` and `animated = self.managed_window(surface).and_then(|m| m.geometry_animation.visual_rect()).and_then(|pose| self.root_surface_posed_damage_rect(surface, Some(pose)))`, and union them.

**Steps:**
1. Add `root_surface_tree_global_bounds`, `window_content_mapping_for_visual`, and `root_surface_posed_damage_rect` in `src/state.rs`.
2. Update `advance_visual_animations_filtered` and `root_surface_motion_bounds` in `src/state.rs` to use `root_surface_posed_damage_rect`.

**Tests:**
- `src/state.rs`:
  - `alpha_only_animation_step_damages_active_visual_pose`: starts a window with an active geometry animation away from its logical rect AND an active focus/lifecycle alpha animation; advances one tick and asserts `damaged_rects` covers the active visual pose rect (not only the logical rect).
  - `geometry_animation_damage_includes_overhanging_popup_and_settled_logical_rect`: attaches an overhanging popup outside the window's frame rect, runs a geometry animation through an intermediate tick and through completion (`Some(pose) -> None`), and asserts `damaged_rects` covers the mapped popup bounds during motion AND covers the settled logical + popup bounds when finishing.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- state:: visual_animation`

**Commit:** `Emit posed animation damage covering overhanging popups, subsurfaces, and settled frames`

---

## Phase M4a-P4: Active Partial Damage Tracking (`1-#1`, `2-#1`, `2-#5`)

**Goal:** Enable real partial damage tracking end-to-end by recording unaccumulated `history_damage`, keeping hardware cursors out of `last_scene`, replacing full-output effect transitions with prior-frame `RecordedEffectState` diffing, adding fixed-point blur `padded_blur_rect` expansion and blur-aware occlusion, and restoring `preserve_contents` when effects are present.

**Edit:**
- `src/drm/output_pipeline.rs`
- `src/drm/kms_submit.rs`
- `src/drm/render_planner.rs`
- `src/drm.rs`

**Contracts:**

1. **`RecordedEffectState` replacing `had_effects: bool` (`2-#5`, `src/drm.rs`, `src/drm/output_pipeline.rs`, `src/drm/kms_submit.rs`, `src/drm/render_planner.rs`):**
   - In `src/drm.rs`:
     ```rust
     #[derive(Clone, Debug, Eq, PartialEq)]
     pub(crate) struct RecordedEffectState {
         pub(crate) phase: crate::render::FramePhase,
         pub(crate) after_texture_count: usize,
         pub(crate) element: crate::render::EffectElement,
     }
     ```
   - Replace `last_submission_had_effects: bool` on `OutputPipelineCore` with `last_effects: Vec<RecordedEffectState>`, and `had_effects: bool` on `OutputSubmission` with `effects: Vec<RecordedEffectState>`.
   - Remove `OutputPipeline::last_submission_had_effects` (unused once `build_frame_plan` delegates to `build_frame_plan_with_core` reading `core.last_effects()` directly).
   - In `finish_page_flip`:
     - `Composited`: `self.last_effects = submission.effects.clone();`
     - `DirectScanout`: `self.last_effects.clear();`
   - In `OutputPipeline::restore_buffers` (`output_pipeline.rs:66`): also call `self.core.last_effects.clear();`.
   - Remove `effect_transition_requires_full_redraw` (`src/drm.rs:10187`) and its test import at `src/drm.rs:15532`.
   - Add helpers in `src/drm/render_planner.rs`:
     - `collect_recorded_effects(frame_elements: &[super::RecordedFrameElement]) -> Vec<super::RecordedEffectState>`: counts preceding `RecordedFrameElement::Texture` entries as `after_texture_count` and records every `RecordedFrameElement::Effect { phase, element }`.
     - `effect_damage_bounds(element: &crate::render::EffectElement) -> Option<RectI>`:
       - `WindowBorder { ring, .. }` -> `Some(ring.outer.outer_rect)`
       - `WindowShadow { clip, style, .. }` -> `crate::render::shadow_geometry(*clip, *style).map(|g| g.bounds)`
       - `DimOverlay { clip, .. }` -> `Some(clip.outer_rect)`
       - `WindowBlurBackdrop { ring, .. }` -> `Some(ring.outer.outer_rect)`
       - `SurfaceBlurBackdrop { region, .. }` -> `Some(region.bounds)`
     - `blur_padded_bounds(element: &crate::render::EffectElement, output_bounds: RectI) -> Option<(RectI, RectI)>` returning `Some((output_effect_rect, padded_rect))` for `WindowBlurBackdrop` (`ring.outer.outer_rect`, `style`) and `SurfaceBlurBackdrop` (`region.bounds`, `style`), where `padded_rect = crate::render::padded_blur_rect(raw_rect, *style)?.intersection(output_bounds)?` and `output_effect_rect = raw_rect.intersection(output_bounds)?`; returns `None` for non-blur effects.
     - `effect_change_damage(current: &[RecordedEffectState], previous: &[RecordedEffectState]) -> DamageRegion`:
       - Fast path: if `current == previous`, return empty `DamageRegion`.
       - Multiset 1-to-1 diff (track `matched = vec![false; previous.len()]`; for each `c` in `current`, find first unmatched equal `p` in `previous`; if found mark matched, else add `effect_damage_bounds(&c.element)`; finally for every unmatched `p` in `previous`, add `effect_damage_bounds(&p.element)`).

2. **Hardware-cursor-invariant `collect_submission_metadata` (`2-#1`, `src/drm.rs:10288-10313`):**
   - Push ONLY `items` into `scene` (`let scene: Vec<_> = items.iter().map(|item| item.state.clone()).collect();`).
   - Keep iterating `items.iter().chain(software_cursor_items.iter())` for `in_frame_surfaces`, `presentation_feedbacks`, and `surface_revisions`.
   - Update tests in `src/drm.rs`:
     - `submission_metadata_keeps_surface_cursor_callbacks_and_feedbacks` (`src/drm.rs:16521`): assert `scene.is_empty()` while `in_frame_surfaces` and `presentation_feedbacks` still include the hardware cursor surface.
     - `cursor_only_logical_scene_still_selects_an_output` (`src/drm.rs:16688`): pass `&[cursor_item], &[]` (composited software cursor scene).

3. **Unaccumulated `history_damage`, `live_workspace_transition`, non-compounding fixed-point blur expansion, blur-aware occlusion, `preserve_contents`, & testable `build_frame_plan_with_core` (`1-#1`, `2-#5`, `src/drm/output_pipeline.rs`, `src/drm/render_planner.rs`, `src/drm/kms_submit.rs`, `src/drm.rs`):**
   - Change `OutputPipelineCore` in `src/drm/output_pipeline.rs:28` to `pub(super) struct OutputPipelineCore`, expose `pub(super) fn core_mut(&mut self) -> &mut OutputPipelineCore` on `OutputPipeline`, and expose `pub(super)` on `OutputPipelineCore`:
     - `pub(super) fn new() -> Self` (reused by `OutputPipeline::new` at `output_pipeline.rs:81` — starts with `displayed_buffer_index: 0`, `render_buffer_index: 1`, `force_full_redraw_generation: 1`, `next_submission_id: 1`),
     - `pub(super) fn render_buffer_index(&self) -> usize`,
     - `pub(super) fn buffer_age(&self) -> Option<usize>`,
     - `pub(super) fn allocate_submission_id(&mut self) -> u64`,
     - `pub(super) fn preserve_render_buffer_contents(&self) -> bool` (and delegate `OutputPipeline::preserve_render_buffer_contents` to `self.core.preserve_render_buffer_contents()`),
     - `pub(super) fn has_displayed_cursor_slot(&self) -> bool` (and delegate `OutputPipeline::has_displayed_cursor_slot` to `self.core.has_displayed_cursor_slot()`),
     - `pub(super) fn last_effects(&self) -> &[RecordedEffectState]`,
     - `pub(super) fn snapshot_pending_damage(&mut self) -> DamageRegion`,
     - `pub(super) fn accumulate_damage_from_age(&self, ...) -> DamageRegion`,
     - `pub(super) fn is_waiting_for_flip(&self) -> bool`,
     - `pub(super) fn force_full_redraw(&self) -> bool`,
     - `pub(super) fn last_scene(&self) -> &[SceneItemState]`,
     - `pub(super) fn mark_frame_submitted(&mut self, frame: SubmittedFrame)`,
     - `pub(super) fn finish_page_flip(&mut self, submission_token: u64) -> Option<CompletedSubmission>`.
   - Factor `build_frame_plan` into `pub(super) fn build_frame_plan_with_core(output_bounds: RectI, pending_modeset: bool, core: &mut super::output_pipeline::OutputPipelineCore, items, software_cursor_items, frame_elements, cursor_plane, protected: bool, live_workspace_transition: bool) -> super::FramePlan` (and `build_frame_plan` simply delegates to `build_frame_plan_with_core(output.output_bounds(), output.pending_modeset.is_some(), output.pipeline.core_mut(), ...)`), so all 5 `render_planner.rs` tests exercise the real multi-frame planner directly without constructing a real `DrmOutput`!
   - Update `scene_change_damage` signature:
     ```rust
     pub(super) fn scene_change_damage(
         output_bounds: RectI,
         items: &[super::SceneItem],
         last_scene: &[super::SceneItemState],
         current_effects: &[super::RecordedEffectState],
         last_effects: &[super::RecordedEffectState],
         force_full_redraw: bool,
     ) -> DamageRegion
     ```
     - Full-output redraw ONLY when `!crate::ENABLE_DAMAGE || force_full_redraw || current_order != previous_order || items.len() != last_scene.len()`.
     - Otherwise, accumulate per-item change/partial damage (same loop as today) AND `base_damage.add_region(&effect_change_damage(current_effects, last_effects))`.
   - Pass `live_workspace_transition: bool` into `build_frame_plan` (from `collect_output_render_plan`: `state.output_has_live_workspace_transition(logical_output_id)`; from `collect_protected_output_render_plan`: `false`; store `live_workspace_transition: bool` on `FramePlan` so fallback `build_frame_plan` rebuilds in `render_frame` at `drm.rs:8549, 8779` preserve it!). Remove the post-hoc `damage_live_workspace_transition` mutation from `collect_output_render_plan` (lines `85-90`).
   - Add non-compounding helper `expand_damage_for_padding_and_blurs`:
     ```rust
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
             padded.add_region(&hit);
         }
         padded
     }

     /// Expands `region` once for `sample_damage_padding`, then iterates blur activation to a
     /// fixed point without ever re-padding already-padded regions (0 extra iterations when no
     /// blur is hit, and at most `blurs.len() + 1` iterations overall).
     /// `expand_to_padded = false` adds each hit blur's `output_effect_rect` (for `history_damage`);
     /// `expand_to_padded = true` adds each hit blur's `padded_rect` (for `render_damage`).
     fn expand_damage_for_padding_and_blurs(
         region: &mut DamageRegion,
         items: &[super::SceneItem],
         blurs: &[(RectI, RectI)],
         output_bounds: RectI,
         expand_to_padded: bool,
     ) {
         if region.is_empty() {
             return;
         }
         let initial_pad = expand_sample_padding_for(region, items, output_bounds);
         region.add_region(&initial_pad);
         if blurs.is_empty() {
             return;
         }
         let mut active = vec![false; blurs.len()];
         loop {
             let mut added = DamageRegion::new();
             for (index, &(effect_rect, padded_rect)) in blurs.iter().enumerate() {
                 if active[index] || !region.intersects_rect(padded_rect) {
                     continue;
                 }
                 active[index] = true;
                 added.add_rect(if expand_to_padded { padded_rect } else { effect_rect });
             }
             if added.is_empty() {
                 break;
             }
             region.add_region(&added);
             let newly_padded = expand_sample_padding_for(&added, items, output_bounds);
             region.add_region(&newly_padded);
         }
         region.intersect_rect(output_bounds);
     }
     ```
   - Inside `build_frame_plan_with_core`:
     1. Compute `current_effects = collect_recorded_effects(&frame_elements)` and collect `blurs: Vec<(RectI, RectI)>` from `frame_elements` via `blur_padded_bounds(element, output_bounds)`.
     2. Compute **`history_damage`** (this frame's own pre-age-accumulation screen change):
        - `let mut history_damage = scene_change_damage(output_bounds, &items, core.last_scene(), &current_effects, core.last_effects(), core.force_full_redraw());`
        - `history_damage.add_region(&core.snapshot_pending_damage());`
        - `damage_live_workspace_transition(&mut history_damage, live_workspace_transition, output_bounds);`
        - `history_damage.intersect_rect(output_bounds);`
        - Call `expand_damage_for_padding_and_blurs(&mut history_damage, &items, &blurs, output_bounds, false);`.
     3. Compute **`render_damage`** (age-accumulated render damage, passed to `render_output` and `FB_DAMAGE_CLIPS`):
        - **Idle short-circuit:** If `history_damage.is_empty() && cursor_plane.is_none() && !core.has_displayed_cursor_slot() && presentation_feedbacks.is_empty() && !core.force_full_redraw()`:
          - Leave `render_damage = DamageRegion::new()` so `render_frame` takes `NoPresent` without flipping an idle buffer.
        - Else:
          - `let mut render_damage = core.accumulate_damage_from_age(history_damage.clone(), output_bounds);`
          - `render_damage.intersect_rect(output_bounds);`
          - If `!presentation_feedbacks.is_empty() && cursor_plane.is_none() && !scene.is_empty() && render_damage.is_empty()`, `render_damage.add_rect(output_bounds);` (forces a present so feedbacks aren't discarded via `NoPresent`, WITHOUT polluting `history_damage` with a fake full-output redraw!).
          - Call `expand_damage_for_padding_and_blurs(&mut render_damage, &items, &blurs, output_bounds, true);`.
     4. **Blur-aware front-to-back occlusion walk** (replacing the `if has_effects { ... } else { ... }` split!):
        - Initialize `let mut occluded = DamageRegion::new();`
        - Walk `frame_elements.iter().rev()`:
          - `RecordedFrameElement::Texture { item_index, .. }`:
            - `let item = &mut items[*item_index];`
            - `let mut visible_damage = render_damage.clone();`
            - `visible_damage.intersect_rect(item.state.bounds);`
            - `visible_damage.subtract_region(&occluded);`
            - `item.damage = visible_damage;`
            - `if item.opaque { occluded.add_region(&item.opaque_region); }`
          - `RecordedFrameElement::Effect { element, .. }`:
            - If `let Some((_, padded_rect)) = blur_padded_bounds(element, output_bounds)` and `render_damage.intersects_rect(padded_rect)`:
              - `occluded.subtract_rect(padded_rect);`
     5. **`preserve_contents`:**
        - Remove `&& !has_effects`! Keep:
          ```rust
          preserve_contents: crate::ENABLE_DAMAGE
              && core.preserve_render_buffer_contents()
              && !core.force_full_redraw(),
          ```
     6. Store `history_damage`, `damage: render_damage`, `effects: current_effects`, `live_workspace_transition` on `FramePlan`.
   - Thread `history_damage: DamageRegion` and `effects: Vec<RecordedEffectState>` through ALL submit & fallback paths:
     - `render_frame` direct-scanout failure fallback (`src/drm.rs:8557-8565`): ALSO reassign `history_damage = fallback_plan.history_damage;` and `effects = fallback_plan.effects;`!
     - `render_frame` submit calls (`src/drm.rs:8767` and `8877`): pass `effects` / `fallback_plan.effects` (replacing `recipe.has_effects()` / `fallback_recipe.has_effects()`) and `&history_damage` / `&fallback_plan.history_damage`!
     - `kms_submit::submit_render_buffer` / `Drm::submit_render_buffer` (**both** async `:4786, 4805` and sync `:5044, 5063` paths): `FB_DAMAGE_CLIPS` (`:4700`) continues to use `render_damage` (`damage: &DamageRegion`), while `SubmittedFrame::Composited { damage: history_damage.clone(), .. }` stores **unaccumulated** `history_damage` and `build_submission` receives `effects`!
     - `Drm::submit_direct_scanout` (**both** async `:5186` and sync `:5316` paths): pass `Vec::new()` for `effects` to `build_submission`.

**Steps:**
1. Expose `pub(super)` `OutputPipelineCore` accessors, replace `last_submission_had_effects`/`had_effects` with `RecordedEffectState` (`last_effects`/`effects`) in `src/drm.rs`, `src/drm/output_pipeline.rs` (including `restore_buffers`), and `src/drm/kms_submit.rs`, and remove `effect_transition_requires_full_redraw` (plus test import `src/drm.rs:15532`).
2. Fix `collect_submission_metadata` in `src/drm.rs` to put only `items` into `scene`.
3. Implement `collect_recorded_effects`, `effect_damage_bounds`, `blur_padded_bounds`, `effect_change_damage`, `expand_sample_padding_for`, `expand_damage_for_padding_and_blurs`, updated `scene_change_damage`, `build_frame_plan_with_core` (`history_damage` vs `render_damage`, `live_workspace_transition`, blur-aware occlusion walk, updated `preserve_contents`) in `src/drm/render_planner.rs`.
4. Thread `history_damage` and `effects` through `render_frame` (including direct-scanout `fallback_plan`), `submit_render_buffer` (async + sync), `submit_direct_scanout` (async + sync), and `build_submission` in `src/drm.rs` and `src/drm/kms_submit.rs`.
5. Update existing tests (`effect_transitions_force_full_redraw_on_enter_and_exit`, `effects_and_direct_scanout_transitions_redraw_the_output`, `submission_metadata_keeps_surface_cursor_callbacks_and_feedbacks`, `cursor_only_logical_scene_still_selects_an_output`, and all **12** `scene_change_damage` call sites in `render_planner.rs`: `535, 553, 573, 592, 611, 641, 662, 681, 699, 708, 725, 919`) and add the 5 new multi-frame `build_frame_plan_with_core` unit tests below.

**Tests:**
- `src/drm/render_planner.rs` (all 5 using `OutputPipelineCore` + `build_frame_plan_with_core` + `mark_frame_submitted` + `finish_page_flip`):
  - `damage_history_records_unaccumulated_damage_and_shrinks_after_full_redraw`: submits frame 1 (full redraw) -> frame 2 (small rect A, repaints full due to age=2, records only rect A in history) -> frame 3 (small rect B, age=2 unions only history[0] = rect A + rect B, NOT full output!).
  - `hardware_cursor_movement_keeps_scene_unchanged_and_produces_no_full_redraw`: submits frame with `cursor_plane.is_some()` and surface cursor item in `software_cursor_items`, moves cursor next frame -> verifies `history_damage` is empty and `scene` contains only non-cursor items.
  - `effect_add_remove_and_color_change_damage_only_effect_bounds`: verifies adding/removing/recoloring a border or shadow damages only `old_bounds ∪ new_bounds`, NOT full output, and `preserve_contents` stays `true`.
  - `blur_damage_expands_to_fixed_point_and_unculls_backdrop_only_when_intersected`:
    - Disjoint damage from blur -> blur `padded_rect` is NOT added to `render_damage`, opaque window above backdrop still occludes backdrop, and `sample_damage_padding` does NOT compound across inactive blurs.
    - Damage intersecting blur's padding margin -> `render_damage` expands to `padded_rect` (and cascades to an overlapping second blur to a fixed point), backdrop items inside `padded_rect` below the blur are NOT occluded by items above the blur, while opaque items *below* the blur still occlude deeper items.
  - `idle_frame_with_nonempty_history_produces_empty_render_damage_for_no_present`: after a flip with non-empty `history_damage`, a subsequent frame with empty `history_damage`, no cursor plane, and no feedbacks produces empty `frame.damage` (allowing `NoPresent`).
- Full suite after M4a-P4: `cargo test` (including live GLES/Vulkan/AMDGPU visual compare tests!).

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- drm:: output_pipeline render_planner`
- Full suite: `cargo test`

**Commit:** `Activate partial damage tracking with unaccumulated history, cursor-invariant scenes, and scoped effect/blur damage`
