# M4b Plan — Occlusion-Aware Direct Scanout, Fullscreen Layering & Framebuffer Caching

## Summary

This plan implements **Milestone M4b** of `RENDER_REVIEW_DESIGN.md`: making fullscreen suppression of `Top`-layer shell surfaces configurable in `config.toml` (defaulting to suppressing `Top` behind mapped fullscreen windows while keeping `Overlay` above, per D9 / `2-#6`), filtering closing snapshots for windows hidden behind fullscreen siblings or on inactive workspaces (`2-#7`), culling fully occluded items and effects before direct-scanout and tearing checks while discarding culled `wp_presentation_feedback`s (`2-#6`), supporting `AcquireSync::TimelinePoint` -> `SyncFile` `IN_FENCE_FD` export on direct scanout and gating `scanout_sync_ok` on `output.allow_in_fence_fd` (`2-#11c`, `1-#8`), and replacing eager per-frame `Drm::add_framebuffer` churn with a lazy bounded-LRU `ScanoutFbCache` keyed by `DmaBufId`, exponential per-buffer rejection backoff, and zero-allocation `PrimaryPlaneProps` instead of per-submit `Plane.formats` deep cloning (`1-#8`).

## Prerequisites

- Base commit: `render-review` @ `189f7bc` (includes `M1`–`M4a`, `M5a`, `M6a`).
- Dedicated worktree/branch for M4b: `/home/sebastien/travaux/tema/.claude/worktrees/rr-m4b` on branch `rr-m4b` cut from `render-review` (`189f7bc`).

## Read First

- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/RENDER_REVIEW_DESIGN.md` (Section 5, Decision D9, Resolved User Decisions #1, Milestone M4b).
- `/home/sebastien/travaux/tema/RENDER_REVIEW/2-scene-planning.md` (`#6`, `#7`, `#11c`).
- `/home/sebastien/travaux/tema/RENDER_REVIEW/1-frame-submission.md` (`#8`).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/config.rs` (`GeneralConfig`, `GeneralConfigFile`, `reload_from_disk`, lines 300–312, 916–928, 1079–1142, 1301–1335, 1444–1460, 1790–1866).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/tiling.rs` (`initial_root_geometry_for_surface`, `layout_allocation_for_surface`, `relayout_dirty_workspaces_with_motion`, `workspace_usable_bounds`, lines 1220–1332, 1447–1465, 1586–1595).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/wayland_objects/zwlr_layer_surface_v1.rs` (`scene_layer_layout`, `initial_fullscreen_geometry_uses_usable_bounds_when_layers_reserve_space`, lines 185–205, 1683–1745).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/scene/visibility.rs` (lines 60–175, 300–360).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/input/focus.rs` (lines 220–242, 1158–1232).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/drm/render_planner.rs` (lines 100–295, 1693–1885, 1945–2088).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/drm.rs` (lines 600–745, 1015–1075, 1475–1505, 1655–1705, 1920–1945, 4760–4875, 5290–5530, 8735–8955, 10705–10745, 11095–11320, 11850–11895, 12370–12450, 13065–13285, 14565–14605, 16518–17255, 18075–18260, 18789–18860).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/drm/kms_submit.rs` and `src/drm/output_pipeline.rs`.
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/sync.rs` (lines 40–60, 150–196).

## What It Is, and What It Is Not

**What works when M4b is done:**
- `[general] fullscreen_hides_top_layer = true` (default `true`, hot-reloadable) suppresses `LayerShellLayer::Top` surfaces from render, pointer input, and exclusive keyboard focus while the output's active workspace has a mapped fullscreen window; `LayerShellLayer::Overlay` always stays visible and interactive above fullscreen, and `protocol_visible` stays true so layer clients do not thrash `wl_surface.leave`/`enter` (`2-#6`, D9).
- Setting `fullscreen_hides_top_layer = false` restores the previous behavior where `Top` layers remain rendered and interactive above fullscreen windows (live on config reload, refreshing redraws and keyboard/pointer focus).
- Closing snapshots are neither captured for windows hidden behind a mapped fullscreen sibling or on an inactive non-transitioning workspace (`closing_snapshot_eligible`), nor rendered on top of a mapped fullscreen window that takes over while an older snapshot is fading out (`append_closing_snapshots`) (`2-#7`).
- Fully occluded items and effects beneath opaque items above them (e.g. `Background`/`Bottom` wallpapers beneath an opaque fullscreen window) are culled before `collect_submission_metadata`, `collect_recorded_effects`, `sole_fullscreen`, and `frame_tearing_decision` — while preserving backdrop items inside any visible blur's padded bounds and discarding any `wp_presentation_feedback` taken from culled items (`2-#6`).
- Direct scanout accepts `AcquireSync::TimelinePoint` by exporting a `SyncFile` for `IN_FENCE_FD` (both async and sync scanout commits) and gates `scanout_sync_ok` on `primary_plane.in_fence_fd.is_some() && output.allow_in_fence_fd` (`2-#11c`, `1-#8`).
- `Drm::add_framebuffer` is no longer called eagerly during scene collection; KMS framebuffers are created lazily only when an item is the sole direct-scanout candidate and cached in a bounded-LRU `ScanoutFbCache` per `DmaBufId` (with `Rc<DrmFrameBuffer>` in `ExternalScanoutFb`/`DirectScanoutCandidate` preventing premature `RMFB`), with per-output exponential rejection backoff for rejected dma-bufs (ignoring transient `EACCES`/`EPERM`/`EBUSY`/fence-export errors) (`1-#8`).
- `submit_render_buffer`, `submit_direct_scanout`, `commit_async_primary_plane`, `build_async_flip_request`, and `append_primary_plane_geometry` use a `Copy` `PrimaryPlaneProps` struct instead of cloning `Plane` (`HashMap` + `BTreeSet`s + `Vec`) on every commit (`1-#8`).

**What is out of scope:**
- KMS color/HDR property lifecycle and 10-bit gating (M6b, running in parallel).
- Multi-CRTC VT restore and 0-connector startup GPUs (M5b).
- Animation timing and workspace transition pointer picking (M7).
- SHM texture caching and GPU resource pooling (M8a/b).

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| **D9** | Configurable fullscreen vs `Top`-layer bar policy (`[general] fullscreen_hides_top_layer`), defaulting to `true` (suppress `Top`-layer behind mapped fullscreen windows so direct scanout works with `waybar`; `Overlay` stays above). |
| **D10** | Normal explicit-sync commits arrive signaled; forced commits may carry unmaterialized timeline points, so direct-scanout `TimelinePoint` export failure falls back cleanly to composited rendering without blacklisting the `DmaBufId`. |

## Versions

No new dependencies.

## Phase Dependency Graph

```text
M4b-P1 (config.rs, config.toml.example, tiling.rs, zwlr_layer_surface_v1.rs, scene/visibility.rs, input/focus.rs, drm.rs: D9 config + fullscreen full-output sizing + Top suppression + 2-#7 closing snapshots)
   │
   ▼
M4b-P2 (drm/render_planner.rs, drm.rs: occlusion culling before scanout/tearing + culled feedback discard)
   │
   ▼
M4b-P3 (sync.rs, drm.rs: TimelinePoint -> SyncFile IN_FENCE_FD + allow_in_fence_fd gating)
   │
   ▼
M4b-P4 (drm.rs, drm/render_planner.rs, drm/kms_submit.rs: lazy ScanoutFbCache + rejection backoff + PrimaryPlaneProps)
```

All four phases edit `src/drm.rs`, so they run sequentially on branch `rr-m4b`.

---

## Phase M4b-P1 — Configurable Fullscreen `Top`-Layer Policy, Full-Output Fullscreen Sizing & Hidden Closing-Snapshot Filtering

**Goal:** Add `[general] fullscreen_hides_top_layer = true`, size fullscreen windows to full output bounds when `fullscreen_hides_top_layer` is enabled (while keeping tiled windows in usable bounds), suppress `Top`-layer render/input/keyboard-focus behind mapped fullscreen windows (leaving `Overlay` above), and prevent hidden windows from creating or displaying closing snapshots over fullscreen windows.

**Edit:**
- `src/config.rs`
- `config.toml.example`
- `src/tiling.rs`
- `src/wayland_objects/zwlr_layer_surface_v1.rs`
- `src/scene/visibility.rs`
- `src/input/focus.rs`
- `src/drm.rs`

**Contracts:**

```rust
// src/config.rs — in GeneralConfig:
pub struct GeneralConfig {
    pub cursor_theme: String,
    pub cursor_size: u32,
    pub outer_gap: i32,
    pub inner_gap: i32,
    pub renderer: RendererSelection,
    pub import_environment: bool,
    pub allow_tearing: bool,
    pub send_content_type: bool,
    pub fullscreen_hides_top_layer: bool,
    pub vrr: VrrMode,
}

// In impl GeneralConfig:
pub fn default_fullscreen_hides_top_layer() -> bool {
    true
}

// In GeneralConfigFile:
#[serde(default = "GeneralConfig::default_fullscreen_hides_top_layer")]
fullscreen_hides_top_layer: bool,
```

```rust
// src/tiling.rs:
fn workspace_fullscreen_bounds(
    state: &State,
    workspace_id: WorkspaceId,
    snapshot: Option<LayerLayoutObjectSnapshot<'_>>,
) -> Option<RectI> {
    if state.config.general.fullscreen_hides_top_layer {
        let output_id = state.workspace_output_id(workspace_id)?;
        state
            .output_bounds(output_id)
            .or_else(|| workspace_usable_bounds(state, workspace_id, snapshot))
    } else {
        workspace_usable_bounds(state, workspace_id, snapshot)
    }
}
```

```rust
// src/scene/visibility.rs:
pub(crate) fn fullscreen_allows_root(
    state: &State,
    workspace_id: WorkspaceId,
    root_surface: Resolved<WlSurfaceId>,
) -> bool { /* existing body promoted to pub(crate) */ }

pub(crate) fn output_has_mapped_fullscreen(state: &State, output_id: OutputId) -> bool {
    let Some(workspace_id) = state.active_workspace_for_output(output_id) else {
        return false;
    };
    let Some(workspace) = state.workspaces.try_get(workspace_id) else {
        return false;
    };
    let Some(fullscreen) = workspace.layout.fullscreen.as_ref() else {
        return false;
    };
    let Some(fullscreen_root) = state.window_root_surface(fullscreen.window) else {
        return false;
    };
    state.root_surface_is_mapped(fullscreen_root)
}

fn layer_suppressed_by_fullscreen(
    ctx: &CompositionEvalContext<'_>,
    placement: &SceneLayerPlacement,
) -> bool {
    placement.layer == LayerShellLayer::Top
        && ctx.state.config.general.fullscreen_hides_top_layer
        && output_has_mapped_fullscreen(ctx.state, ctx.output_id)
}

pub(crate) fn layer_root_suppressed_by_fullscreen_with_snapshot(
    state: &State,
    root_surface: Resolved<WlSurfaceId>,
    snapshot: Option<LayerLayoutObjectSnapshot<'_>>,
) -> bool {
    if !state.config.general.fullscreen_hides_top_layer {
        return false;
    }
    let layer_layout = crate::wayland_objects::zwlr_layer_surface_v1::scene_layer_layout(state, snapshot);
    let Some(placement) = layer_layout.placements_by_root.get(&root_surface) else {
        return false;
    };
    placement.layer == LayerShellLayer::Top && output_has_mapped_fullscreen(state, placement.output_id)
}

pub(crate) fn workspace_root_visible_for_closing(
    state: &State,
    workspace_id: WorkspaceId,
    root_surface: Resolved<WlSurfaceId>,
) -> bool {
    workspace_eligible_for_axis(
        state,
        workspace_id,
        WorkspaceParticipationPolicy::Steady,
        ParticipationAxis::Render,
    ) && fullscreen_allows_root(state, workspace_id, root_surface)
}
```

**Steps:**
1. **`src/config.rs` & `config.toml.example`:**
   - Add `pub fullscreen_hides_top_layer: bool` to `GeneralConfig`, `GeneralConfigFile` (with `#[serde(default = "GeneralConfig::default_fullscreen_hides_top_layer")]`), `Default for GeneralConfigFile`, `RuntimeConfig::compile`, and `RuntimeConfig::defaults_with_path`.
   - Document `fullscreen_hides_top_layer = true` under `[general]` in `config.toml.example`.
   - In `reload_from_disk`:
     - Compute `let fullscreen_layer_changed = next.general.fullscreen_hides_top_layer != state.config.general.fullscreen_hides_top_layer;`.
     - Include `|| fullscreen_layer_changed` in `output_policy_changed`.
     - After `state.config = next` and `apply_seat_config`, if `fullscreen_layer_changed`:
       ```rust
       for seat in state.seats.ids() {
           crate::input::focus::refresh_pointer_focus_only(state, dispatcher, seat);
           crate::input::focus::keep_or_restore_keyboard_focus(state, dispatcher, seat);
       }
       ```
       (`refresh_pointer_focus_only` updates pointer focus first, and `keep_or_restore_keyboard_focus` preserves the fullscreen window's keyboard focus on `false -> true` while releasing suppressed `Top` layers and allowing `Exclusive` `Top` layers to reclaim focus on `true -> false`.)
       Note: `reload_from_disk` (`src/config.rs:1844-1848`) already calls `state.mark_all_workspaces_dirty()` and dispatches `ClientManagerAction::WorkspaceStateChanged`, which triggers `relayout_dirty_workspaces()` so live config reload resizes fullscreen windows automatically.
2. **`src/tiling.rs` & `src/wayland_objects/zwlr_layer_surface_v1.rs`:**
   - Add `workspace_fullscreen_bounds(state, workspace_id, snapshot)` right next to `workspace_usable_bounds` (`src/tiling.rs:1586`).
   - Update all three fullscreen sizing sites in `src/tiling.rs` while keeping `tiling_bounds` derived from `usable_bounds`:
     - `initial_root_geometry_for_surface` (`src/tiling.rs:1226-1230`):
       ```rust
       let usable_bounds = workspace_usable_bounds(state, workspace_id, None)?;
       let tiling_base = {
           let (width, height) = configure_bounds.unwrap_or((usable_bounds.width, usable_bounds.height));
           RectI { x: usable_bounds.x, y: usable_bounds.y, width, height }
       };
       let fullscreen_bounds = if state.config.general.fullscreen_hides_top_layer {
           workspace_fullscreen_bounds(state, workspace_id, None)?
       } else {
           tiling_base
       };
       let tiling_bounds = workspace_tiling_bounds(state, workspace_id, tiling_base);
       ```
     - `layout_allocation_for_surface` (`src/tiling.rs:1309-1315`): replace `workspace_usable_bounds(state, workspace_id, Some(snapshot))` with `workspace_fullscreen_bounds(state, workspace_id, Some(snapshot))`.
     - `relayout_dirty_workspaces_with_motion` (`src/tiling.rs:1454-1457`):
       ```rust
       let Some(usable_bounds) = workspace_usable_bounds(state, workspace_id, None) else {
           continue;
       };
       let Some(fullscreen_bounds) = workspace_fullscreen_bounds(state, workspace_id, None) else {
           continue;
       };
       let tiling_bounds = workspace_tiling_bounds(state, workspace_id, usable_bounds);
       ```
   - Update existing test `src/wayland_objects/zwlr_layer_surface_v1.rs:1684` (`initial_fullscreen_geometry_uses_usable_bounds_when_layers_reserve_space`) to assert BOTH:
     - Default (`fullscreen_hides_top_layer == true`): `geometry.layout_rect_global == RectI { x: 0, y: 0, width: 100, height: 80 }` (full output bounds, enabling direct scanout with `waybar` active).
     - Opt-out (`state.config.general.fullscreen_hides_top_layer = false`): `geometry.layout_rect_global == RectI { x: 0, y: 10, width: 100, height: 70 }` (usable bounds).
3. **`src/scene/visibility.rs`:**
   - Import `LayerShellLayer` from `crate::wayland_objects::zwlr_layer_surface_v1::LayerShellLayer` (alongside `LayerLayoutObjectSnapshot, SceneLayerPlacement`).
   - Promote `fullscreen_allows_root` to `pub(crate)`.
   - Add `output_has_mapped_fullscreen`, `layer_suppressed_by_fullscreen`, `layer_root_suppressed_by_fullscreen_with_snapshot`, and `workspace_root_visible_for_closing`.
   - In `render_participates`: change `CompositionSource::LayerRoot { placement, .. } => placement.output_id == ctx.output_id` to `placement.output_id == ctx.output_id && !layer_suppressed_by_fullscreen(ctx, placement)`.
   - In `input_participates`: change `CompositionSource::LayerRoot { placement, .. } => placement.output_id == ctx.output_id` to `placement.output_id == ctx.output_id && !layer_suppressed_by_fullscreen(ctx, placement)`.
   - Keep `protocol_visible` returning `placement.output_id == ctx.output_id` unchanged so `wl_surface.enter`/`leave` does not thrash when toggling fullscreen.
4. **`src/input/focus.rs`:**
   - In `keyboard_focus_is_usable` (`src/input/focus.rs:417-420`): also require `!crate::scene::visibility::layer_root_suppressed_by_fullscreen_with_snapshot(state, root, None)` so `keep_or_restore_keyboard_focus` restores focus to the fullscreen window instead of getting stuck on a suppressed `OnDemand` `Top` layer.
   - In `normalize_keyboard_focus_with_snapshot` (`src/input/focus.rs:1170-1176`): when `layer_surface_keyboard_focus_with_snapshot(state, root_surface, snapshot)` is `Some(focus_mode)`:
     - Return `None` if `matches!(focus_mode, LayerKeyboardFocus::None)` **or** `crate::scene::visibility::layer_root_suppressed_by_fullscreen_with_snapshot(state, root_surface, snapshot)` (prevents `OnDemand` or previously focused `Top` layers from retaining keyboard focus while hidden behind fullscreen!).
   - In `topmost_exclusive_layer_focus_with_snapshot` (`src/input/focus.rs:1199`): add `if !entry.participates_in_input { continue; }` at the top of `for entry in view.entries`.
5. **`src/drm.rs` (`2-#7`):**
   - In `closing_snapshot_eligible` (`src/drm.rs:11855-11884`): after checking `managed.mapped`, verify `if !crate::scene::visibility::workspace_root_visible_for_closing(state, managed.workspace_id, surface_id) { return false; }`.
   - In `append_closing_snapshots` (`src/drm.rs:12373-12392`): inside `for snapshot in &state.closing_snapshots`, if `let Some(ws) = workspace_id` and `!crate::scene::visibility::fullscreen_allows_root(state, ws, snapshot.source())`, `continue;`.

**Tests:**
- `src/config.rs`:
  - `fullscreen_hides_top_layer_defaults_to_true_and_parses_false`: verifies default `true`, explicit `false`, explicit `true`, and `reload_from_disk` forces redraw when toggled.
- `src/wayland_objects/zwlr_layer_surface_v1.rs`:
  - Updated `initial_fullscreen_geometry_uses_usable_bounds_when_layers_reserve_space` verifying full output bounds when `fullscreen_hides_top_layer = true` and usable bounds when `false`.
- `src/scene/visibility.rs`:
  - `fullscreen_suppresses_top_layer_when_enabled_but_keeps_overlay_and_protocol_visibility`: mapped fullscreen hides `Top` (`participates_in_render == false`, `participates_in_input == false`, `participates_in_protocol_visibility == true`), keeps `Overlay` visible and interactive, leaves `Top` visible when fullscreen surface is unmapped, and leaves `Top` visible when `config.general.fullscreen_hides_top_layer = false`.
- `src/input/focus.rs`:
  - `suppressed_top_exclusive_and_on_demand_layers_cannot_hold_focus_behind_fullscreen`: with `fullscreen_hides_top_layer = true` and a mapped fullscreen window, neither an `Exclusive` nor an `OnDemand` `Top` layer takes or retains keyboard focus, while an `Exclusive` `Overlay` layer still does; setting `fullscreen_hides_top_layer = false` allows the `Top` layer to take focus again.
- `src/drm.rs` (`closing_capture_tests`):
  - `closing_snapshot_eligible_rejects_window_hidden_behind_fullscreen_or_inactive_workspace`: verifies `closing_snapshot_eligible` returns `false` for a non-fullscreen sibling on a workspace with a mapped fullscreen window and for a window on an inactive workspace, while returning `true` for the fullscreen window itself.
  - `append_closing_snapshots_skips_snapshot_hidden_by_active_fullscreen`: verifies an already-retained closing snapshot is skipped when a different mapped window is fullscreen on that workspace, and emitted when no fullscreen window (or the snapshot's own source) is fullscreen.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema -- config::tests zwlr_layer_surface_v1 tiling scene::visibility scene::output_composition input::focus closing_capture_tests`

**Commit:** `Add configurable fullscreen_hides_top_layer policy, full-output fullscreen sizing, and hidden closing-snapshot filtering`

---

## Phase M4b-P2 — Occlusion-Aware Culling Before Scanout & Tearing Checks

**Goal:** Cull fully occluded scene items and effect elements (while preserving blur backdrops and discarding culled presentation feedbacks) in `build_frame_plan_with_core` before `collect_submission_metadata`, `collect_recorded_effects`, `sole_fullscreen`, and `frame_tearing_decision`.

**Edit:**
- `src/drm/render_planner.rs`
- `src/drm.rs`

**Contracts:**

```rust
// In src/drm.rs — add field to FramePlan:
struct FramePlan {
    // ... existing fields ...
    culled_presentation_feedbacks: Vec<SubmissionPresentationFeedback>,
    // ...
}

// In src/drm/render_planner.rs:
pub(super) fn cull_occluded_elements(
    output_bounds: RectI,
    items: &mut Vec<super::SceneItem>,
    frame_elements: &mut Vec<super::RecordedFrameElement>,
) -> Vec<super::SubmissionPresentationFeedback>
```

**Steps:**
1. Add `culled_presentation_feedbacks: Vec<SubmissionPresentationFeedback>` to `FramePlan` (`src/drm.rs:1921`).
2. Implement `cull_occluded_elements` in `src/drm/render_planner.rs`:
   - Allocate `let mut keep_element = vec![false; frame_elements.len()];`, `let mut keep_item = vec![false; items.len()];`, `let mut occluded = DamageRegion::new();`.
   - Walk `(idx, element)` in `frame_elements.iter().enumerate().rev()`:
     - `RecordedFrameElement::Texture { item_index, .. }`:
       - Compute `let mut visible = DamageRegion::from_rect(items[*item_index].state.bounds); visible.intersect_rect(output_bounds); visible.subtract_region(&occluded);`.
       - If `!visible.is_empty()`:
         - `keep_element[idx] = true;`
         - `keep_item[*item_index] = true;`
         - If `items[*item_index].opaque`: `occluded.add_region(&items[*item_index].opaque_region);`
     - `RecordedFrameElement::Effect { element, .. }`:
       - If `let Some((effect_rect, padded_rect)) = blur_padded_bounds(element, output_bounds)`:
         - Compute `let mut visible = DamageRegion::from_rect(effect_rect); visible.subtract_region(&occluded);`.
         - If `!visible.is_empty()`:
           - `keep_element[idx] = true;`
           - `occluded.subtract_rect(padded_rect);` (so backdrop items/effects inside `padded_rect` are kept!)
       - Else if `let Some(rect) = effect_damage_bounds(element)`:
         - Compute `let mut visible = DamageRegion::from_rect(rect); visible.intersect_rect(output_bounds); visible.subtract_region(&occluded);`.
         - If `!visible.is_empty()`: `keep_element[idx] = true;`
       - Else (`effect_damage_bounds(element)` is `None`, i.e. degenerate empty shadow geometry): leave `keep_element[idx] = false` so degenerate effects do not survive culling and block direct scanout.
   - Collect `culled_feedbacks`: for every `(i, item)` in `items.iter().enumerate()` where `!keep_item[i]`, extend `culled_feedbacks` with `item.presentation_feedbacks.iter().copied().map(|fb| SubmissionPresentationFeedback { feedback: fb.feedback, version: fb.version, surface: item.state.surface_key })`.
   - Compact `items` into `kept_items` while building `index_map: Vec<Option<usize>>` mapping old `item_index -> Some(new_index)` for kept items. Replace `*items = kept_items;`.
   - Compact `frame_elements` keeping only `keep_element[idx]`, remapping every kept `RecordedFrameElement::Texture { phase, item_index }` to `item_index: index_map[item_index].expect("kept texture element references kept item")`.
   - Return `culled_feedbacks`.
3. Call `cull_occluded_elements` in `build_frame_plan_with_core` right AFTER `incorporate_software_cursor(...)` and BEFORE `collect_submission_metadata(&items, &software_cursor_items)` and `collect_recorded_effects(&frame_elements)`:
   ```rust
   let culled_presentation_feedbacks =
       cull_occluded_elements(output_bounds, &mut items, &mut frame_elements);
   ```
   Store `culled_presentation_feedbacks` on the returned `FramePlan`.
4. In `DrmOutputModel::render_frame` (`src/drm.rs:8735-8755`):
   - Destructure `culled_presentation_feedbacks` from `frame`.
   - Immediately after destructuring, if `!culled_presentation_feedbacks.is_empty()`, call:
     ```rust
     PresentationSubsystem::dispatch_discarded(
         dispatcher,
         &[crate::scheduler::presentation::DiscardedFeedback {
             feedbacks: culled_presentation_feedbacks,
         }],
     );
     ```
   - Also check the two fallback `build_frame_plan` calls in `render_frame` (`:8926` direct-scanout fallback and `:9163` hardware-cursor fallback): if `fallback_plan.culled_presentation_feedbacks` is non-empty, dispatch discarded for it as well (normally empty since `items` was already culled, but handling it guarantees zero leaked feedbacks).
5. **Update the two existing M4a blur tests in `src/drm/render_planner.rs` whose fixtures placed `occluder` over 100% of the blur `effect_rect`s:**
   - `blur_damage_expands_to_fixed_point_and_unculls_backdrop_only_when_intersected` (`src/drm/render_planner.rs:1694-1883`):
     - Shrink `upper` from `bounds` (`0..400, 0..300`) to e.g. `RectI::new(40, 40, 320, 220)` so `deep` (index 0) remains partially visible outside `upper` (never culled) while still 100% occluded by `upper` underneath `padded_rect1` and `padded_rect2`!
     - Change `occluder_rect` from `90..210, 90..160` (which covered 100% of both `blur1_rect` and `blur2_rect`) to `RectI::new(90, 90, 120, 30)` (`y = 90..120`), which covers the top half of both blurs AND the top padding margin `y = 92..100` (so `margin_hit = 93, 93, 2, 2` still hits `occluder` inside `blur1`'s padding margin, both blurs remain partially visible at `y = 120..140` so neither is culled, and during disjoint damage `occluder` still hides `upper` across `occluder_rect`!).
   - `surface_blur_and_live_workspace_transition_expand_damage_in_plan` (`src/drm/render_planner.rs:1946-2088`):
     - Change `occluder_rect` from `padded_rect` (`92..148, 92..148`, covering 100% of `blur_rect`) to `RectI::new(92, 92, 56, 28)` (`y = 92..120`), which covers the top half of `blur_rect` and top padding margin `92..100` (keeping `SurfaceBlurBackdrop` visible at `y = 120..140`, keeping `margin_hit = 93, 93, 2, 2` inside `occluder_rect`, and verifying `plan3.items[0].damage` does not intersect `occluder_rect` on disjoint damage while `plan4.items[0].damage.covers_rect(padded_rect)`!).
6. Note on `SceneItem::direct_scanout` and `scanout_candidate`:
   - When an opaque fullscreen ARGB8888 surface with full `opaque_region` sits over a `Background` wallpaper, `cull_occluded_elements` drops the wallpaper so `items.len() == 1`. `scanout_candidate` becomes `Some(surface)` (sending scanout dmabuf feedback so the client can switch to XRGB), while `direct_scanout` still remains `None` for alpha buffers (`!buffer.format().has_alpha`).
   - When an opaque fullscreen XRGB dmabuf surface sits over a `Background` wallpaper (and `Top` bar is suppressed by P1), `cull_occluded_elements` drops the wallpaper, `items.len() == 1`, `current_effects.is_empty()`, and BOTH direct scanout and tearing (`frame_tearing_decision`) engage!

**Tests (in `src/drm/render_planner.rs`):**
- `cull_occluded_elements_drops_covered_wallpaper_enabling_sole_fullscreen_scanout`: opaque fullscreen item above a wallpaper item + below-window shadow effect -> wallpaper and shadow are culled, `items.len() == 1`, `current_effects.is_empty()`, `scanout_candidate == Some(fullscreen)`, and wallpaper's `presentation_feedbacks` are returned in `culled_presentation_feedbacks`.
- `cull_occluded_elements_preserves_backdrop_behind_visible_blur`: visible blur effect above wallpaper with partial opaque occluder -> wallpaper inside blur's `padded_rect` is NOT culled; blur fully covered by opaque fullscreen item IS culled along with wallpaper beneath.
- `cull_occluded_elements_keeps_items_beneath_translucent_fullscreen`: translucent (`opaque == false`) fullscreen item above wallpaper -> wallpaper is NOT culled, `items.len() == 2`, `scanout_candidate == None`.
- `cull_occluded_elements_remaps_texture_indices_correctly`: 3 items where bottom item (index 0) is culled and indices 1 and 2 remain -> `frame_elements` remaps to `item_index: 0` and `item_index: 1`.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema -- render_planner tearing_policy_tests`

**Commit:** `Cull fully occluded items and effects before direct scanout and tearing checks`

---

## Phase M4b-P3 — Direct Scanout `TimelinePoint` -> `SyncFile` `IN_FENCE_FD` & `allow_in_fence_fd` Gating

**Goal:** Enable direct scanout for `wp_linux_drm_syncobj` (`AcquireSync::TimelinePoint`) clients by exporting a `SyncFile` for `IN_FENCE_FD`, and gate scanout sync eligibility on `output.allow_in_fence_fd`.

**Edit:**
- `src/sync.rs`
- `src/drm.rs`

**Contracts:**

```rust
// In src/sync.rs — promote visibility of existing method:
pub(crate) fn export_sync_file(&self) -> io::Result<OwnedFd>

// In src/drm.rs:
fn scanout_sync_is_supported(
    acquire: &crate::sync::AcquireSync,
    primary_allows_in_fence_fd: bool,
) -> bool {
    acquire.is_none() || primary_allows_in_fence_fd
}

enum ScanoutAcquireFence<'a> {
    None,
    Borrowed(&'a OwnedFd),
    Owned(OwnedFd),
}

impl<'a> ScanoutAcquireFence<'a> {
    fn as_fd(&self) -> Option<&OwnedFd> {
        match self {
            Self::None => None,
            Self::Borrowed(fd) => Some(fd),
            Self::Owned(fd) => Some(fd),
        }
    }
}

fn resolve_scanout_acquire_fence<'a>(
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
```

**Steps:**
1. **`src/sync.rs`:** Change `fn export_sync_file(&self) -> io::Result<OwnedFd>` (line 186) to `pub(crate) fn export_sync_file(&self) -> io::Result<OwnedFd>`.
2. **`src/drm.rs` (`push_scene_items_from_snapshots` & `_with`):**
   - Add `scanout_sync_is_supported`.
   - At line 11117, change:
     ```rust
     let primary_allows_in_fence_fd = output.is_some_and(|output| {
         output.in_use.primary_plane().0.in_fence_fd.is_some() && output.allow_in_fence_fd
     });
     ```
   - Rename parameter `primary_has_in_fence_fd` to `primary_allows_in_fence_fd` in `push_scene_items_from_snapshots_with` and replace lines 11224–11229 with:
     ```rust
     let scanout_sync_ok =
         scanout_sync_is_supported(&surface_state.sync.acquire, primary_allows_in_fence_fd);
     ```
3. **`src/drm.rs` (`submit_direct_scanout`):**
   - Compute `let primary_allows_in_fence_fd = primary_plane.in_fence_fd.is_some() && self.output(drm_crtc_id).is_some_and(|output| output.allow_in_fence_fd);`.
   - Call `let acquire_fence = match resolve_scanout_acquire_fence(&candidate.sync.acquire, primary_allows_in_fence_fd) { Ok(fence) => fence, Err(error) => { self.wait_cursor_render_from(cursor_plane.take()); return Err(error); } };`.
   - Pass `acquire_fence.as_fd()` to `self.commit_async_primary_plane(...)` (line 5348).
   - In the sync commit path (lines 5420–5451), replace the separate `AcquireSync` match with:
     ```rust
     if let Some(fence_fd) = acquire_fence.as_fd() {
         let property = primary_plane
             .in_fence_fd
             .expect("resolve_scanout_acquire_fence verified IN_FENCE_FD support");
         changes.add_property(
             primary_plane.handle,
             property,
             control::property::Value::SignedRange(fence_fd.as_raw_fd() as i64),
         );
     } else if primary_allows_in_fence_fd {
         if let Some(property) = primary_plane.in_fence_fd {
             changes.add_property(
                 primary_plane.handle,
                 property,
                 control::property::Value::SignedRange(-1),
             );
         }
     }
     ```
   - Keep `acquire_fence` in scope until AFTER `self.fd.atomic_commit_tagged(...)` returns (add an explicit `drop(acquire_fence);` right after `atomic_commit_tagged(...)`, matching `drop(color_blobs);`, so any exported `OwnedFd` stays open during the ioctl).

**Tests (in `src/drm.rs` `presentation_timing_tests`):**
- `scanout_sync_is_supported_gates_sync_file_and_timeline_on_allow_in_fence_fd`:
  - `AcquireSync::None` -> `true` regardless of `primary_allows_in_fence_fd`.
  - `AcquireSync::SyncFile(_)` -> `true` iff `primary_allows_in_fence_fd`.
  - `AcquireSync::TimelinePoint { timeline, point: 1 }` constructed headlessly via `crate::sync::SyncTimeline::new(DrmFd::from_owned(read_fd), drm::control::syncobj::Handle::from(std::num::NonZeroU32::new(1).unwrap()))` (from `nix::unistd::pipe()`, matching `ExternalScanoutFb::test_dummy`) -> `true` iff `primary_allows_in_fence_fd`.
  - `resolve_scanout_acquire_fence`: returns `Ok(None)` for `None`, `Ok(Borrowed)` for `SyncFile` when allowed, `Err(InvalidInput)` for both `SyncFile` and `TimelinePoint` when `!primary_allows_in_fence_fd`, and `Err(_)` on export failure for the pipe-backed `TimelinePoint` when `primary_allows_in_fence_fd == true`.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema -- presentation_timing_tests sync::tests`

**Commit:** `Export sync files for direct-scanout timeline acquires and gate on allow_in_fence_fd`

---

## Phase M4b-P4 — Lazy Cached KMS Framebuffers per `DmaBufId`, Rejection Backoff & Zero-Clone `PrimaryPlaneProps`

**Goal:** Eliminate eager per-frame `Drm::add_framebuffer` churn with a lazy bounded-LRU `ScanoutFbCache`, add per-output exponential rejection backoff for rejected scanout buffers, and eliminate per-submit `Plane.formats` deep cloning via `Copy` `PrimaryPlaneProps`.

**Edit:**
- `src/drm.rs`
- `src/drm/render_planner.rs`
- `src/drm/kms_submit.rs`

**Contracts:**

```rust
// In src/drm.rs:

/// Copyable primary-plane property handles used during atomic commit construction,
/// avoiding cloning `Plane.formats` and `Plane.size_hints` on every frame.
#[derive(Clone, Copy, Debug)]
struct PrimaryPlaneProps {
    handle: plane::Handle,
    fb_id: control::property::Handle,
    crtc_id: control::property::Handle,
    in_fence_fd: Option<control::property::Handle>,
    fb_damage_clips: Option<control::property::Handle>,
    geometry_props: [control::property::Handle; 8],
}

impl Plane {
    fn commit_props(&self) -> PrimaryPlaneProps {
        PrimaryPlaneProps {
            handle: self.handle,
            fb_id: self.fb_id,
            crtc_id: self.crtc_id,
            in_fence_fd: self.in_fence_fd,
            fb_damage_clips: self.fb_damage_clips,
            geometry_props: [
                self.crtc.x.handle,
                self.crtc.y.handle,
                self.crtc.width.handle,
                self.crtc.height.handle,
                self.src.x.handle,
                self.src.y.handle,
                self.src.width.handle,
                self.src.height.handle,
            ],
        }
    }
}

fn primary_plane_supports_dmabuf(plane: &Plane, dmabuf: &crate::dmabuf::DmaBuf) -> bool {
    plane.formats.get(&dmabuf.format.drm).is_some_and(|plane_format| {
        plane_format.modifiers.contains(&dmabuf.modifier)
            || plane_format.modifiers.contains(&Modifier::INVALID)
    })
}

/// Bounded LRU cache of imported KMS framebuffers keyed by client `DmaBufId`.
/// Entries hold a `Weak<BufferContent>` so dead buffers are pruned automatically,
/// while live scanout frames hold `Rc<DrmFrameBuffer>` clones so cache eviction
/// never issues `RMFB` on a framebuffer still being scanned out.
#[derive(Debug, Default)]
struct ScanoutFbCache {
    entries: Vec<CachedScanoutFb>,
}

#[derive(Debug)]
struct CachedScanoutFb {
    id: crate::dmabuf::DmaBufId,
    content: std::rc::Weak<crate::buffer_content::BufferContent>,
    framebuffer: Rc<DrmFrameBuffer>,
}

impl ScanoutFbCache {
    const MAX_ENTRIES: usize = 64;

    fn prune(&mut self) {
        self.entries.retain(|entry| entry.content.strong_count() > 0);
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    fn get_or_insert_with(
        &mut self,
        id: crate::dmabuf::DmaBufId,
        content: &Rc<crate::buffer_content::BufferContent>,
        create: impl FnOnce() -> std::io::Result<DrmFrameBuffer>,
    ) -> std::io::Result<Rc<DrmFrameBuffer>> {
        self.prune();
        if let Some(pos) = self.entries.iter().position(|entry| entry.id == id) {
            let entry = self.entries.remove(pos);
            let fb = Rc::clone(&entry.framebuffer);
            self.entries.push(entry);
            return Ok(fb);
        }
        let fb = Rc::new(create()?);
        if self.entries.len() >= Self::MAX_ENTRIES {
            self.entries.remove(0);
        }
        self.entries.push(CachedScanoutFb {
            id,
            content: Rc::downgrade(content),
            framebuffer: Rc::clone(&fb),
        });
        Ok(fb)
    }
}

/// Per-output exponential frame backoff for client dma-bufs rejected by direct scanout.
#[derive(Debug, Default)]
struct ScanoutRejectionBackoff {
    frame_counter: u64,
    entries: Vec<RejectedScanoutBuffer>,
}

#[derive(Debug)]
struct RejectedScanoutBuffer {
    id: crate::dmabuf::DmaBufId,
    content: std::rc::Weak<crate::buffer_content::BufferContent>,
    failures: u32,
    retry_after_frame: u64,
}

impl ScanoutRejectionBackoff {
    const MAX_ENTRIES: usize = 64;
    const BASE_BACKOFF_FRAMES: u64 = 4;
    const MAX_BACKOFF_FRAMES: u64 = 64;

    fn advance_frame(&mut self) {
        self.frame_counter = self.frame_counter.saturating_add(1);
        self.entries.retain(|entry| entry.content.strong_count() > 0);
    }

    fn is_backed_off(&self, id: crate::dmabuf::DmaBufId) -> bool {
        self.entries.iter().any(|entry| {
            entry.id == id
                && entry.content.strong_count() > 0
                && self.frame_counter < entry.retry_after_frame
        })
    }

    fn record_rejection(
        &mut self,
        id: crate::dmabuf::DmaBufId,
        content: &Rc<crate::buffer_content::BufferContent>,
    ) {
        self.entries.retain(|entry| entry.content.strong_count() > 0);
        if let Some(pos) = self.entries.iter().position(|entry| entry.id == id) {
            let mut entry = self.entries.remove(pos);
            entry.failures = entry.failures.saturating_add(1);
            let delay = Self::backoff_frames(entry.failures);
            entry.retry_after_frame = self.frame_counter.saturating_add(delay);
            self.entries.push(entry);
            return;
        }
        if self.entries.len() >= Self::MAX_ENTRIES {
            self.entries.remove(0);
        }
        let delay = Self::backoff_frames(1);
        self.entries.push(RejectedScanoutBuffer {
            id,
            content: Rc::downgrade(content),
            failures: 1,
            retry_after_frame: self.frame_counter.saturating_add(delay),
        });
    }

    fn record_success(&mut self, id: crate::dmabuf::DmaBufId) {
        self.entries.retain(|entry| entry.id != id);
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    fn backoff_frames(failures: u32) -> u64 {
        let shift = failures.saturating_sub(1).min(4);
        (Self::BASE_BACKOFF_FRAMES << shift).min(Self::MAX_BACKOFF_FRAMES)
    }
}

/// Errors that are transient (revoked master, pending flip) and must NOT trigger scanout rejection backoff.
fn is_transient_scanout_error(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EACCES | libc::EPERM | libc::EBUSY)
    )
}

#[derive(Debug)]
enum DirectScanoutSubmitError {
    /// Failed to export a sync file from a timeline acquire point (e.g. unmaterialized forced commit).
    ExportFence(std::io::Error),
    /// Atomic KMS commit (or pre-check) failed.
    Commit(std::io::Error),
}
```

```rust
// Updated scanout structs in src/drm.rs:
#[derive(Debug)]
struct ExternalScanoutFb {
    framebuffer: Rc<DrmFrameBuffer>,
    release_token: Option<BufferReleaseToken>,
}

/// Sole fullscreen candidate selected by the render planner before lazy KMS FB lookup.
#[derive(Debug)]
struct PendingDirectScanout {
    bounds: RectI,
    sync: crate::sync::SurfaceSyncState,
    buffer: Rc<crate::buffer_content::BufferContent>,
    release_token: Option<BufferReleaseToken>,
}

#[derive(Debug)]
struct DirectScanoutCandidate {
    bounds: RectI,
    sync: crate::sync::SurfaceSyncState,
    framebuffer: Rc<DrmFrameBuffer>,
    release_token: Option<BufferReleaseToken>,
}
```

**Steps:**
1. **`PrimaryPlaneProps` (remove `Plane.formats` cloning):**
   - Add `PrimaryPlaneProps` and `Plane::commit_props(&self) -> PrimaryPlaneProps`.
   - Update `append_primary_plane_geometry(changes: &mut TaggedAtomicModeReq, plane: PrimaryPlaneProps, geometry: PrimaryPlaneGeometry)` and update its 4 callers (`modeset_request`, `program_scanout_buffers`, `submit_render_buffer`, `submit_direct_scanout`).
   - Update `build_async_flip_request(plane: PrimaryPlaneProps, ...)` and `commit_async_primary_plane(&mut self, drm_crtc_id: u32, plane: PrimaryPlaneProps, ...)`.
   - In `submit_render_buffer` (`:4865-4872`) and `submit_direct_scanout` (`:5311-5317`), replace `primary_plane.clone()` with `primary_plane.commit_props()`.
2. **`Rc<DrmFrameBuffer>` & lazy `PendingDirectScanout`:**
   - Change `ExternalScanoutFb.framebuffer` and `DirectScanoutCandidate.framebuffer` to `Rc<DrmFrameBuffer>`. Update `ExternalScanoutFb::test_dummy` (`src/drm.rs:1054`) to wrap `Rc::new(DrmFrameBuffer { ... })`.
   - Replace `SceneItem.direct_scanout: Option<DrmFrameBuffer>` with `SceneItem.scanout_buffer: Option<Rc<crate::buffer_content::BufferContent>>`:
     - Update ALL 16 `SceneItem { ... }` struct literals in `src/drm.rs` + 1 in `src/drm/render_planner.rs:717`.
     - Update both field assignments: `apply_workspace_motion` (`src/drm.rs:13075`: `item.scanout_buffer = None;`) and `scale_scene_items_into_visual_box` (`src/drm.rs:13280`: `item.scanout_buffer = None;`).
     - Update both test assertions (`src/drm.rs:14592` and `:14985`: `assert!(items[0].scanout_buffer.is_none());`).
   - In `push_scene_items_from_snapshots` (`src/drm.rs:11098-11146`):
     - Drop the now-unused `drm_fd: &DrmFd` parameter and remove the unused `let drm_fd = drm.fd();` / `drm_fd` argument at all 6 call sites (`src/drm.rs:8396/:8452, :10212, :11543, :12694, :12758, :13236`).
     - Replace the `make_direct_scanout` closure with `supports_direct_scanout: impl FnMut(&crate::dmabuf::DmaBuf) -> bool` calling `output.is_some_and(|o| primary_plane_supports_dmabuf(o.in_use.primary_plane().0, dmabuf))`.
     - Update all 5 test calls to `push_scene_items_from_snapshots_with` (`src/drm.rs:18087, 18116, 18147, 18179, 18252`) to pass `|_| false` instead of `|_| None`.
   - In `push_scene_items_from_snapshots_with`:
     ```rust
     let scanout_buffer = if scanout_candidate
         && !buffer.format().has_alpha
         && buffer.dmabuf().is_some_and(&mut supports_direct_scanout)
     {
         Some(Rc::clone(buffer))
     } else {
         None
     };
     ```
   - In `FramePlan` (`src/drm.rs:1932`) and `build_frame_plan_with_core` (`src/drm/render_planner.rs:237-252`): change `FramePlan.direct_scanout` to `Option<PendingDirectScanout>`, taking `items[0].scanout_buffer.take()` (no KMS ioctls in `render_planner`!).
3. **`ScanoutFbCache` on `Drm` & `ScanoutRejectionBackoff` on `DrmOutput`:**
   - Add `scanout_fb_cache: ScanoutFbCache` to `Drm` (initialized `ScanoutFbCache::default()`).
   - Add helper on `Drm`:
     ```rust
     fn get_or_create_scanout_fb(
         &mut self,
         dmabuf: &crate::dmabuf::DmaBuf,
         content: &Rc<crate::buffer_content::BufferContent>,
     ) -> std::io::Result<Rc<DrmFrameBuffer>> {
         let Drm { fd, scanout_fb_cache, .. } = self;
         scanout_fb_cache.get_or_insert_with(dmabuf.id, content, || Drm::add_framebuffer(fd, dmabuf))
     }
     ```
     (Disjoint field destructure eliminates borrow conflicts between `self.fd` and `self.scanout_fb_cache`!)
   - In `Drop for Drm` (`src/drm.rs:666-669`), call `self.scanout_fb_cache.clear();` AFTER `self.outputs.clear();` (so framebuffers held by outputs drop first, then cached entries drop before `DrmFd` closes).
   - Add `pub(crate) fn prune_scanout_fb_cache(&mut self) { self.scanout_fb_cache.prune(); }` and call it unconditionally in `render_frame`:
     - On direct-scanout early return: right after `drop(items); drop(software_cursor_items);`, call `state.drm.get_mut(self.drm_id).prune_scanout_fb_cache();` (NOT inside `if !dmabuf_jobs_pending(...)`).
     - At end of `render_frame`: right after the `if !dmabuf_jobs_pending(...)` block, call `state.drm.get_mut(self.drm_id).prune_scanout_fb_cache();` unconditionally.
   - Add `scanout_backoff: ScanoutRejectionBackoff` to `DrmOutput` (initialized `ScanoutRejectionBackoff::default()`).
   - Clear `output.scanout_backoff.clear()` on modeset success in `submit_render_buffer` (`:5193`), in `arm_tested_crtc_restore` (`:4110`), and in `rollback_failed_modeset` (`:4025`).
   - Update `Drm::submit_direct_scanout` and `kms_submit::submit_direct_scanout` (importing `DirectScanoutSubmitError` in `src/drm/kms_submit.rs`):
     - Change `cursor_plane` parameter to `cursor_plane: &mut Option<CursorPlaneCandidate>` and return type to `Result<SubmittedFrameRegistration, DirectScanoutSubmitError>`.
     - Resolve `resolve_scanout_acquire_fence(&candidate.sync.acquire, primary_allows_in_fence_fd)` **BEFORE** calling `cursor_plane.take()`! If fence resolution/export fails, return `Err(DirectScanoutSubmitError::ExportFence(error))` leaving `*cursor_plane` completely intact (no pointless CPU wait, no cursor backoff, no `fallback_plan` needed!).
     - Only after fence resolution succeeds, take `let mut cursor_plane = cursor_plane.take();` and run the async/sync commit, wrapping all commit errors (`:5458, :5463, :5481`) in `DirectScanoutSubmitError::Commit(error)`.
   - In `DrmOutputModel::render_frame` (`src/drm.rs:8813-8948`):
     - Advance `drm.output_mut(drm_crtc_id).unwrap().scanout_backoff.advance_frame();` once per planned frame right before `if let Some(pending) = direct_scanout`.
     - Inside `if let Some(pending) = direct_scanout`:
       - Match `if let Some(dmabuf) = pending.buffer.dmabuf()`:
         - If `drm.output(drm_crtc_id).unwrap().scanout_backoff.is_backed_off(dmabuf.id)`: skip scanout completely (do NOT call `add_framebuffer`, do NOT touch `cursor_plane`, do NOT run `fallback_plan` — fall straight through to composited path with hardware `cursor_plane` intact!).
         - Else call `drm.get_or_create_scanout_fb(dmabuf, &pending.buffer)`:
           - `Err(error)`: log at `debug`; if `!is_transient_scanout_error(&error)`, call `drm.output_mut(drm_crtc_id).unwrap().scanout_backoff.record_rejection(dmabuf.id, &pending.buffer);`; fall straight through to composited path with `cursor_plane` intact (no `fallback_plan`, no `note_cursor_plane_failure()`).
           - `Ok(framebuffer)`: construct `DirectScanoutCandidate { bounds: pending.bounds, sync: pending.sync, framebuffer, release_token: pending.release_token }` and call `kms_submit::submit_direct_scanout(..., &mut cursor_plane, ...)`:
             - `Ok(registration)`: call `drm.output_mut(drm_crtc_id).unwrap().scanout_backoff.record_success(dmabuf.id);` and complete direct scanout as before (including `prune_scanout_fb_cache()` after `drop(items); drop(software_cursor_items);`).
             - `Err(DirectScanoutSubmitError::ExportFence(error))`: log at `debug`; do NOT record rejection backoff; do NOT trip `note_cursor_plane_failure()`; since `cursor_plane` was NOT taken, fall straight through to composited path with `cursor_plane` intact (no `fallback_plan` needed!).
             - `Err(DirectScanoutSubmitError::Commit(error))`:
               - If `!is_transient_scanout_error(&error)`: call `drm.output_mut(drm_crtc_id).unwrap().scanout_backoff.record_rejection(dmabuf.id, &pending.buffer);`.
               - If `submitted_cursor`: log warning and call `note_cursor_plane_failure()`.
               - **Strictly inside this `Err(DirectScanoutSubmitError::Commit(_))` arm**, run the existing `if !software_cursor_items.is_empty() || submitted_cursor { let fallback_plan = ...; }` re-plan (also discarding `fallback_plan.culled_presentation_feedbacks` if non-empty!).

**Tests:**
- In `src/drm.rs` (`presentation_timing_tests` and `crtc_assignment_tests`):
  - `scanout_fb_cache_reuses_live_entry_prunes_dead_and_bounds_lru` (in `presentation_timing_tests`): construct synthetic `crate::buffer_content::BufferContent::new_single_pixel(0, 0, 0, u32::MAX)` values (which already return `Rc<BufferContent>`), `crate::dmabuf::DmaBufId::next()` keys, and a single `nix::unistd::pipe()`-backed `DrmFd` cloned into synthetic `DrmFrameBuffer { drm, handle }`. Verify: cache hit calls `create` once, dead `Weak<BufferContent>` entries are pruned automatically, and inserting `MAX_ENTRIES + 1` live entries evicts the LRU entry while an externally cloned `Rc<DrmFrameBuffer>` stays alive until dropped.
  - `scanout_rejection_backoff_exponential_schedule_success_reset_and_clear` (in `presentation_timing_tests`): verifies failure 1 -> 4 frames, failure 2 -> 8 frames, failure 3 -> 16 frames, failure 4 -> 32 frames, failure 5+ -> 64 frames; `is_backed_off` flips `false` once `frame_counter >= retry_after_frame`; `record_success` clears that buffer; `clear` empties all entries; dead `Weak` entries prune on `advance_frame`.
  - `is_transient_scanout_error_classifies_eacces_eperm_ebusy_only` (in `presentation_timing_tests`): verifies `EACCES`, `EPERM`, `EBUSY` return `true`; `EINVAL`, `ENOSPC`, `ENOTSUP` return `false`.
  - `primary_plane_props_matches_plane_handles` (in `crtc_assignment_tests`, reusing `test_primary_plane`): verifies `Plane::commit_props()` copies all handles and geometry props accurately.
- Verify existing `output_pipeline` tests (`ExternalScanoutFb::test_dummy`) pass with `Rc<DrmFrameBuffer>`.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- render_planner output_pipeline presentation_timing_tests crtc_assignment_tests tearing_policy_tests`

**Commit:** `Cache direct-scanout KMS framebuffers with rejection backoff and avoid per-submit Plane cloning`
