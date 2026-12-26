# M6b: Hardware Overlay Plane Offloading Plan

Add a pure-Rust atomic KMS `TEST_ONLY` hardware overlay plane allocator that promotes topmost unoccluded opaque and YUV (`NV12`/`P010`) DMABUF surfaces onto hardware `OVERLAY` planes (setting `COLOR_ENCODING` and `COLOR_RANGE` from `wp-color-representation-v1`), skipping promoted surfaces in GPU composition and falling back seamlessly to GPU compositing whenever `TEST_ONLY`, fence export, or import fails.

## Prerequisites

- Design doc: `docs/designs/COMPOSITOR_PARITY_DESIGN.md` (M6b, D6A).
- M6a (`src/drm/kms_submit.rs` with `PlaneCommit` / `stage_plane_commit`) merged on `parity-m1-m8` (`4e17251`).
- No new Cargo dependencies.

## Read first

- `src/drm.rs` (lines 1175–1235, 1630–1660, 1985–2125, 2690–2905, 3295–3340, 4520–4560, 5205–5230, 5460–5475, 6170–6195, 6650–6855, 6964–7085, 9040–9695, 11045–11055, 11773–11886, 13550–13595)
- `src/drm/kms_submit.rs` (lines 65–205, 385–570, 670–965, 1134–1340)
- `src/drm/output_pipeline.rs` (lines 175–375, 505–640)
- `src/drm/render_planner.rs` (lines 155–280, 775–815, 1495–1520)
- `src/drm/lease.rs` (lines 415–440)
- `src/color/yuv.rs` (lines 1–95)

## What it is, and what it is not

**What works when done:**
- `Plane` probes `COLOR_ENCODING` (BT.601 / BT.709 / BT.2020 enum values), `COLOR_RANGE` (limited / full enum values), and initial `zpos` value (`Option<u64>`).
- `ConnectorInUse` tracks claimed `PlaneType::Overlay` planes that stack above the primary plane (`zpos` strictly greater than primary, or `zpos` absent so kernel default stacks overlays above primary), and hotplug `claimed_planes` excludes already-claimed overlays.
- `PlaneCommit::Attach` stages optional `COLOR_ENCODING` and `COLOR_RANGE` properties via `stage_plane_commit`.
- `src/drm/overlay_alloc.rs` selects topmost, unoccluded, opaque (`!has_alpha`) or YUV DMABUF `SceneItem`s (non-y-inverted, `allow_direct_scanout`, identity color transform, no mask/alpha-multiplier, compatible format+modifier, valid sync), imports their DMABUF via `get_or_create_scanout_fb`, validates the candidate plane assignment with `AtomicCommitFlags::TEST_ONLY` (passing `in_fence_fd: None`), and resolves acquire fences *before* GPU composition so any failing candidate falls back to GPU compositing cleanly.
- Promoted items are omitted from `build_output_frame_recipe` and `wait_scene_acquires`, reducing GPU work; any change in promoted surface set forces full primary damage for the current frame *and* sets `pipeline.set_force_full_redraw(true)` for the second swapchain buffer.
- `OutputPipelineCore` tracks `overlay_fbs: Vec<ExternalScanoutFb>` across the 3-slot `in_flight` -> `displayed` -> `retiring` -> drop lifecycle (including `mark_render_failed` and `take_in_flight_presentation_feedbacks_for_discard`), and `DrmOutput` tracks `committed_overlay_planes: Vec<PlaneId>` so overlays no longer used are explicitly detached (`PlaneCommit::Detach`) on both composited and direct-scanout commits.
- Async page-flips are gated off (`AsyncFlipBlock::Overlay` -> `TearingStopReason::Overlay`) whenever overlays are active or detaching.
- Output capture (`capture::output_capture_pending`), `protected`, and `live_workspace_transition` inhibit overlay promotion.

**Out of scope:**
- Underlay (below-primary) planes with alpha hole-punching (above-primary overlays only).
- Kernel `COLOR_PIPELINE` / `DrmColorop` plane color transforms (M7).
- `rotation` / `alpha` plane properties (only identity `tex_transform` and opaque/YUV surfaces are promoted).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D6A | Pure-Rust atomic `TEST_ONLY` overlay plane allocator (no `libliftoff` C FFI). |
| Above-Primary Only | Only promote topmost unoccluded opaque/YUV surfaces onto `OVERLAY` planes stacking above the primary plane; avoids hole-punching in shaders. |

## Versions

No new dependencies.

## Phase dependency graph

```
Phase 1 (Plane YUV/zpos probing + overlay claiming + PlaneCommit YUV props)
   └──► Phase 2 (overlay_alloc.rs candidate selector & TEST_ONLY allocator + OutputPipelineCore overlay FB lifecycle)
           └──► Phase 3 (Wire overlay promotion into frame render, kms_submit, detach & async-flip gating)
```

| Phase | Files touched |
|---|---|
| Phase 1 | `src/drm.rs`, `src/drm/kms_submit.rs`, `src/drm/lease.rs` |
| Phase 2 | `src/drm/overlay_alloc.rs` (create), `src/drm.rs`, `src/drm/output_pipeline.rs`, `src/drm/kms_submit.rs`, `src/drm/render_planner.rs` |
| Phase 3 | `src/drm.rs`, `src/drm/kms_submit.rs`, `src/drm/overlay_alloc.rs` |

---

## Phase 1: Probe `COLOR_ENCODING` / `COLOR_RANGE` / `zpos`, claim `OVERLAY` planes & extend `PlaneCommit`

**Goal:** Probe YUV color properties and initial `zpos` on KMS planes, claim above-primary `OVERLAY` planes per CRTC in `ConnectorInUse` (excluding them from hotplug re-claiming), and add optional `color_encoding`/`color_range` staging to `PlaneCommit::Attach` / `stage_plane_commit`.

**Edit:**
- `src/drm.rs`
- `src/drm/kms_submit.rs`
- `src/drm/lease.rs`

### Contracts

In `src/drm.rs`:
```rust
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct YuvPlaneProps {
    pub(super) color_encoding: Option<PropId>,
    pub(super) encoding_bt601: Option<u64>,
    pub(super) encoding_bt709: Option<u64>,
    pub(super) encoding_bt2020: Option<u64>,
    pub(super) color_range: Option<PropId>,
    pub(super) range_limited: Option<u64>,
    pub(super) range_full: Option<u64>,
}
```
Helper method on `YuvPlaneProps`:
```rust
impl YuvPlaneProps {
    /// Resolve `(COLOR_ENCODING, COLOR_RANGE)` raw enum values for `rep`.
    /// Uses `CoefficientKind::Bt709` + `VideoRange::Limited` defaults when unset.
    /// Returns `None` if `rep` requests `Identity` or if the plane does not expose
    /// the required encoding/range enum values.
    pub(super) fn resolve(
        &self,
        rep: crate::color::ColorRepresentation,
    ) -> Option<(u64, u64)>
}
```
Added to `Plane`:
- `pub(super) yuv: YuvPlaneProps`
- `pub(super) zpos: Option<u64>` (current/initial `zpos` value read during `make_plane`)

Added to `PrimaryPlaneProps` (`src/drm/kms_submit.rs`):
- `pub(super) color_encoding: Option<PropId>`
- `pub(super) color_range: Option<PropId>`

Added to `PlaneCommit::Attach` (`src/drm/kms_submit.rs`):
- `color_encoding: Option<u64>`
- `color_range: Option<u64>`

Added to `ConnectorInUse` (`src/drm.rs`):
- `overlay_plane_indices: Vec<usize>` (indices into `ConnectorInUse.planes` for claimed above-primary `PlaneType::Overlay` planes, computed *after* sorting `output_planes` by `PlaneId`)
- `pub(super) fn overlay_planes(&self) -> impl Iterator<Item = &Plane>`

### Steps

1. In `src/drm.rs` (`Drm::make_plane`, L6964–7085):
   - Probe `"COLOR_ENCODING"` (lookup enum values `"ITU-R BT.601 YCbCr"`, `"ITU-R BT.709 YCbCr"`, `"ITU-R BT.2020 YCbCr"` via `colorspace_enum`) and `"COLOR_RANGE"` (`"YCbCr limited range"`, `"YCbCr full range"`) into `Plane.yuv`.
   - Probe `"zpos"` initial value into `Plane.zpos`.
   - Update `Plane::commit_props` (`L1630–1650`) to copy `color_encoding: self.yuv.color_encoding` and `color_range: self.yuv.color_range`.
   - Update `test_typed_plane`, the `Plane` literal at `src/drm.rs:21056`, and all `ConnectorInUse` literals in `src/drm.rs` (including `L21302, 21578, 21603, 21634, 21662, 21899, 21990, 22025, 22120, 22127`) to initialize `yuv: YuvPlaneProps::default()`, `zpos: None`, and `overlay_plane_indices: Vec::new()`.
2. In `src/drm/lease.rs` (`L418–434`):
   - Update the test `Plane { ... }` literal to initialize `yuv: Default::default(), zpos: None`.
3. In `src/drm.rs` (`Drm::find_valid_connectors`, L6785–6854 & hotplug `claimed_planes`, L6175–6181):
   - In `find_valid_connectors`, after Pass 1 (primary) and Pass 2 (cursor), greedily claim available `PlaneType::Overlay` planes by iterating `crtc.possible_planes` (consistent with `plane_choice` and Pass 3, sorted by `PlaneId`, preferring planes already attached to `Some(crtc.handle)` first) that are not in `claimed`, have `plane.crtc_handle.is_none() || plane.crtc_handle == Some(crtc.handle)` (never stealing an overlay attached to another CRTC), and whose `zpos` is either `None` or strictly greater than `primary_plane.zpos` (when `primary_plane.zpos` is `Some`).
   - Insert every claimed overlay `PlaneId` into `claimed` **before** Pass 3 extends `plane_handles` with unclaimed stale-attached planes (`!claimed.contains(handle)`), add claimed overlay handles to `plane_handles`, sort `output_planes` by `PlaneId`, and compute `overlay_plane_indices` **after** sorting.
   - In hotplug (`src/drm.rs:6175–6181`), also insert `output.in_use.overlay_planes().map(|p| p.handle)` into `claimed_planes` so a hotplugged monitor never steals an overlay plane owned by an existing output.
4. In `src/drm/kms_submit.rs`:
   - Add `color_encoding: Option<PropId>` and `color_range: Option<PropId>` to `PrimaryPlaneProps` and `color_encoding: Option<u64>` / `color_range: Option<u64>` to `PlaneCommit::Attach` (updating all existing callers and test literals at `L1426, 1465, 1489, 1507, 1527, 1551` to pass `None`).
   - In `stage_plane_commit`, when `props.color_encoding` and `color_encoding` are both `Some`, call `req.set(props.handle, prop, val)`; same for `color_range`.

### Tests

1. `src/drm.rs`: `yuv_plane_props_resolves_bt601_bt709_bt2020_and_rejects_missing_or_identity`
2. `src/drm/kms_submit.rs`: extend `stage_plane_commit_attach_and_detach_stage_expected_properties` to assert `COLOR_ENCODING` and `COLOR_RANGE` are staged when `Some` and omitted when `None`.

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema drm:: -- --test-threads=8
```

**Commit:** `drm: probe plane YUV/zpos properties, claim overlay planes, and stage YUV props`

---

## Phase 2: Pure-Rust `overlay_alloc.rs` (`TEST_ONLY` allocator) & `OutputPipelineCore` overlay FB lifecycle

**Goal:** Implement the pure-Rust overlay candidate eligibility selector and atomic `TEST_ONLY` plane allocator in `src/drm/overlay_alloc.rs`, carry `overlay_buffer` on `SceneItem`, and extend `OutputPipelineCore` to retain overlay FBs + release tokens across the 3-slot flip lifecycle.

**Edit:**
- `src/drm/overlay_alloc.rs` (create)
- `src/drm.rs`
- `src/drm/output_pipeline.rs`
- `src/drm/kms_submit.rs`
- `src/drm/render_planner.rs`

### Contracts

In `src/drm.rs` (`SceneItem`):
- Add `overlay_buffer: Option<Rc<BufferContent>>`: populated in `push_scene_items_from_snapshots` (`L11807–11827`) whenever:
  ```rust
  color_result.is_identity()
      && allow_direct_scanout
      && !buffer.format().has_alpha
      && surface_state
          .representation
          .allows_direct_scanout(buffer.format().has_alpha)
      && surface_allows_direct_scanout(root_clip, alpha, surface_state.alpha_multiplier)
      && !buffer.y_inverted()
      && tex_transform == transform::Mat3::identity()
      && buffer.dmabuf().is_some()
  ```
  (This covers both opaque RGB and YUV DMABUFs, excludes cursor/animated/overview surfaces via `allow_direct_scanout`, excludes alpha-blended `ARGB8888`, and allows sub-rect / scaled bounds.)

In `src/drm/overlay_alloc.rs`:
```rust
pub(super) struct PlannedOverlay {
    pub(super) item_index: usize,
    pub(super) surface_key: SurfaceKey,
    pub(super) plane_props: PrimaryPlaneProps,
    pub(super) geometry: PrimaryPlaneGeometry,
    pub(super) framebuffer: Rc<DrmFrameBuffer>,
    /// Owned/shared sync file fd (`AcquireSync::SyncFile` clones its `Rc<OwnedFd>`;
    /// `TimelinePoint::export_sync_file` wraps the exported `OwnedFd` in `Rc::new`).
    /// No lifetime tie to `items`!
    pub(super) acquire_fence: Option<Rc<OwnedFd>>,
    /// Cloned from `items[item_index].release_token` so `items` retains all tokens
    /// intact if `submit_render_buffer` fails and enters the fallback path.
    pub(super) release_token: Option<BufferReleaseToken>,
    pub(super) color_encoding: Option<u64>,
    pub(super) color_range: Option<u64>,
}

/// Pure eligibility filter (unit-testable without KMS fd): returns indices into `items`
/// (in front-to-back priority order) that are topmost unoccluded, have an `overlay_buffer`,
/// require no compositor color/mask/alpha compositing, and fit within `output_bounds`
/// with positive width/height.
pub(super) fn select_overlay_candidate_indices(
    items: &[SceneItem],
    frame_elements: &[RecordedFrameElement],
    output_bounds: RectI,
    inhibit_overlays: bool,
) -> Vec<usize>

/// Pure plane-matching + `TEST_ONLY` allocation loop:
/// For each candidate index (up to available claimed overlay planes), matches a
/// free overlay plane supporting the DMABUF format+modifier (and YUV props if YUV),
/// imports the FB via `get_or_create_scanout_fb`, resolves its acquire fence by
/// matching `&item.sync.acquire` directly (`SyncFile(fd)` -> `Some(Rc::clone(fd))`,
/// `TimelinePoint(pt)` -> `pt.export_sync_file().ok().map(Rc::new)`, dropping the
/// candidate if `export_sync_file` fails), builds `PrimaryPlaneGeometry` with
/// `crtc_x/y/w/h` from `item.state.bounds` and `src_x=0, src_y=0,
/// src_width=(dmabuf.width as u64) << 16, src_height=(dmabuf.height as u64) << 16`,
/// builds a `TEST_ONLY` `AtomicReq` (with `in_fence_fd: None` on primary, overlays,
/// and cursor so live FDs are not touched during probing) containing primary plane +
/// accepted overlays + candidate + detached unused overlays + cursor, and accepts the
/// candidate iff `atomic_commit(AtomicCommitFlags::TEST_ONLY, 0)` returns `Ok(())`.
pub(super) fn allocate_overlay_planes(
    drm: &mut Drm,
    drm_crtc_id: u32,
    items: &[SceneItem],
    frame_elements: &[RecordedFrameElement],
    output_bounds: RectI,
    inhibit_overlays: bool,
    primary_fb: FbId,
    primary_geometry: PrimaryPlaneGeometry,
    cursor: Option<&CursorPlaneCandidate>,
) -> Vec<PlannedOverlay>
```

In `src/drm/output_pipeline.rs`:
- Add `overlay_fbs: Vec<ExternalScanoutFb>` to `SubmittedFrame::Composited`.
- Add `displayed_overlay_fbs: Vec<ExternalScanoutFb>` and `retiring_overlay_fbs: Vec<ExternalScanoutFb>` to `OutputPipelineCore`:
  - `mark_frame_submitted`: `self.retiring_overlay_fbs = std::mem::take(&mut self.displayed_overlay_fbs);`
  - `finish_page_flip`: on `Composited { overlay_fbs, .. }` set `self.displayed_overlay_fbs = overlay_fbs`; on `DirectScanout` set `self.displayed_overlay_fbs.clear()`; always `self.retiring_overlay_fbs.clear()` at end.
  - `mark_render_failed` (`L340–366`): on `Composited { overlay_fbs, .. }` park `overlay_fbs` into `self.displayed_overlay_fbs` if non-empty (else restore `retiring_overlay_fbs` if `displayed_overlay_fbs` is empty); on `DirectScanout` and `None`, if `displayed_overlay_fbs` is empty restore `retiring_overlay_fbs` — matching `displayed_external_fb` so KMS never RMFBs an actively scanned-out overlay FB.
  - `take_in_flight_presentation_feedbacks_for_discard` (`L596–625`): same preservation as `mark_render_failed` (including `DirectScanout` restoring `retiring_overlay_fbs` when `displayed_overlay_fbs` is empty).
  - `clear_external_scanout_fbs`: also clear `displayed_overlay_fbs` and `retiring_overlay_fbs`.

### Steps

1. Create `src/drm/overlay_alloc.rs` and declare `mod overlay_alloc;` in `src/drm.rs`.
2. In `src/drm/kms_submit.rs`:
   - Make `Drm::append_cursor_plane_changes` `pub(super)` (with a `for_test_only: bool` flag or helper `append_cursor_plane_changes_for_test` that passes `in_fence_fd: None` during `TEST_ONLY`) so `overlay_alloc.rs` can stage the cursor plane cleanly.
   - Update `SubmittedFrame::Composited` literals at `src/drm/kms_submit.rs:794` and `1073` to pass `overlay_fbs: Vec::new()` (wired in Phase 3).
3. In `src/drm/render_planner.rs` & `src/drm.rs`:
   - Update `SceneItem` literals in `src/drm/render_planner.rs:788` and `src/drm.rs` tests (`L10721, 11081, 13077, 15356, 16993, 17049, 17156, 17316, 17389, 18148, 18185, 18377, 18558, 20050, 22643`) to initialize `overlay_buffer: None`.
   - Update `SubmittedFrame::Composited` literal in `src/drm/render_planner.rs:1507` to pass `overlay_fbs: Vec::new()`.
4. Implement `select_overlay_candidate_indices` in `src/drm/overlay_alloc.rs`:
   - If `inhibit_overlays` is true, return empty `Vec`.
   - Iterate `items` from top to bottom (reverse index order): skip if `item.overlay_buffer.is_none()`, `scene_item_requires_compositor_compositing(item)`, or `item.state.bounds` is empty or not contained in `output_bounds`.
   - Check occlusion against `frame_elements` drawn *after* `RecordedFrameElement::Texture { item_index, .. }`:
     - Any subsequent `RecordedFrameElement::Texture { item_index: other, .. }` whose `items[other].state.bounds` intersects `item.state.bounds` disqualifies `item_index`.
     - Any subsequent `RecordedFrameElement::Effect { element, .. }` whose bounding rect (reusing `render_planner::effect_damage_bounds`, widened to `pub(super)` in `src/drm/render_planner.rs:547`) intersects `item.state.bounds` disqualifies `item_index`.
5. Implement `plane_supports_overlay(plane: &Plane, dmabuf: &DmaBuf, rep: ColorRepresentation) -> Option<(Option<u64>, Option<u64>)>` checking `plane.formats` for `(fourcc, modifier)` and (for `FormatKind::Yuv`) `plane.yuv.resolve(rep)`.
6. Implement `allocate_overlay_planes` in `src/drm/overlay_alloc.rs`, and update `build_output_frame_recipe` in `src/drm.rs` (`L13550–13595`) to accept `skipped_items: &[usize]` (skipping indices in `skipped_items` in both the `#[cfg(debug_assertions)]` painted-check and the `RecordedFrameElement::Texture { phase, item_index }` match arm — zero extra allocation and no index remapping; existing callers pass `&[]`).
7. Update `src/drm/output_pipeline.rs` with `overlay_fbs`, `displayed_overlay_fbs`, and `retiring_overlay_fbs` (including updating all 12 `SubmittedFrame::Composited` test literals at `L670–1141` to pass `overlay_fbs: Vec::new()`).

### Tests

Unit tests in `src/drm/overlay_alloc.rs`, `src/drm.rs`, and `src/drm/output_pipeline.rs`:
1. `select_overlay_candidate_indices_promotes_unoccluded_opaque_and_yuv_and_skips_occluded_or_inhibited`
2. `plane_supports_overlay_checks_format_modifier_and_yuv_props`
3. `build_output_frame_recipe_skips_promoted_overlay_items_cleanly`
4. `output_pipeline_retains_overlay_fbs_across_flip_and_render_failure`

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema drm:: -- --test-threads=8
```

**Commit:** `drm: add overlay_alloc TEST_ONLY allocator and pipeline overlay FB lifecycle`

---

## Phase 3: Wire overlay promotion into frame rendering, `kms_submit`, detach & async-flip gating

**Goal:** Wire `allocate_overlay_planes` into the composited render path, skip promoted items during GPU rendering and acquire waits, stage/detach overlay planes in `kms_submit.rs`, damage primary on overlay transitions, and gate async flips when overlays are active or detaching.

**Edit:**
- `src/drm.rs`
- `src/drm/kms_submit.rs`
- `src/drm/overlay_alloc.rs`

### Contracts

In `src/drm/kms_submit.rs`:
- Add `AsyncFlipBlock::Overlay` to `AsyncFlipBlock` (`L166`) and `overlays_active_or_detaching: bool` to `AsyncFlipGate` (`L148`, returning `Some(AsyncFlipBlock::Overlay)` when true).
- Add `has_overlays: bool` parameter to `Drm::async_flip_gate`, `Drm::async_flip_block`, and `Drm::async_flip_allowed` (`L518–567`), setting `overlays_active_or_detaching: has_overlays || !output.committed_overlay_planes.is_empty()`.
- Update `TearingStopReason` (`src/drm.rs:1987–2019`) with `Overlay` (`label() => "overlay"`) and `sync_stop_reason` (`src/drm.rs:2076–2092`) with `Some(AsyncFlipBlock::Overlay) => TearingStopReason::Overlay`.
- Update all `async_flip_block` / `matching_async_gate` callers (`src/drm.rs:9194, 9544, 9665, 19017–19042`; `src/drm/kms_submit.rs:739, 1169`).

### Steps

1. In `src/drm.rs`:
   - Add `committed_overlay_planes: Vec<PlaneId>` and `last_overlay_surface_keys: Vec<SurfaceKey>` to `DrmOutput` (resetting both in `power_off_output` L4525, `deactivate_output_crtc` L4545, and `defer_output_restore` L5211).
   - In the composited frame path:
     - Bind `let capture_pending = crate::capture::output_capture_pending(state, self.output_id);` **before** `let drm = state.drm.get_mut(self.drm_id);` (reusing `capture_pending`) so `state` is not borrowed while `drm` is mutably borrowed.
     - Read `let pending_modeset = drm.output(drm_crtc_id).is_some_and(|o| o.pending_modeset.is_some());` and `let output_bounds = drm.output(drm_crtc_id).map(|o| o.output_bounds()).unwrap_or_default();`.
     - Compute `let inhibit_overlays = capture_pending || pending_modeset || protected || live_workspace_transition;`.
     - **Run overlay allocation and transition check BEFORE the early-idle `if damage.is_empty() && cursor_plane.is_none() && !has_displayed_cursor_slot()` check (`src/drm.rs:9391`)** so that a static screen whose overlay becomes inhibited (e.g. `capture_pending` turns true) or changes never takes the idle early-return:
       - When `!inhibit_overlays` and the output has claimed overlay planes, call `overlay_alloc::allocate_overlay_planes(...)` using the target `render_buffer`'s `FbId` and `requested_render_geometry`.
       - Extract `new_overlay_keys: Vec<SurfaceKey>`. If `new_overlay_keys != output.last_overlay_surface_keys`:
         - Overwrite `damage = DamageRegion::from_rect(output_bounds)`, `history_damage = DamageRegion::from_rect(output_bounds)`, and `preserve_contents = false` so the **current** frame repaints the primary buffer cleanly (bypassing the idle early-return and preventing stale pixels).
         - Also recompute per-item `item.damage` across `items`: for every `item` in `items.iter_mut()`, set `item.damage = item.state.bounds.intersection(output_bounds).map(DamageRegion::from_rect).unwrap_or_default()` so when `preserve_contents = false` clears the primary buffer, every remaining non-promoted item paints its full visible bounds (zero black/clear-color holes!).
         - Also call `pipeline.set_force_full_redraw(true)` so the second swapchain buffer is repainted on the following frame.
     - Collect `promoted_indices: Vec<usize> = overlays.iter().map(|o| o.item_index).collect()`.
     - Exclude `promoted_indices` from `wait_scene_acquires` (their acquire fences were already resolved into `PlannedOverlay.acquire_fence`), from `build_output_frame_recipe(&items, &frame_elements, effect_color, &promoted_indices)`, and from the primary `release_tokens` vec (keeping `items[idx].release_token` intact so if `submit_render_buffer` fails and enters the cursor-fallback path, all `items` still retain their `release_token`s for `fallback_release_tokens`).
     - Pass `overlays: Vec<PlannedOverlay>` into `kms_submit::submit_render_buffer` (and pass `Vec::new()` at the second `submit_render_buffer` call site in the cursor-fallback path).
     - If `submit_render_buffer` fails while `overlays` was non-empty: call `pipeline.set_force_full_redraw(true)` **before** any `render_planner::build_frame_plan` in the fallback path, so `fallback_plan.preserve_contents` is `false` and the skipped overlay region is repainted without overlays (and if cursor fallback is not triggered, mark render failed cleanly so the next frame repaints in full without overlays).
2. In `src/drm/kms_submit.rs`:
   - In `submit_render_buffer`:
     - Update `want_in_fence` (`L729–731`) with proper parentheses preserving `output.allow_in_fence_fd`:
       ```rust
       let want_in_fence = output.allow_in_fence_fd
           && ((primary_plane.in_fence_fd.is_some() && render_completion.in_fence_fd.is_some())
               || overlays
                   .iter()
                   .any(|o| o.acquire_fence.is_some() && o.plane_props.in_fence_fd.is_some()));
       ```
     - Inside the `render_commit_attempts` retry loop (`L839–860`), track `let mut waited_dropped_overlay_fences = false;` independently of `wait_render`: whenever `!attempt.in_fence && !waited_dropped_overlay_fences`, wait on every overlay's `acquire_fence` via `self.wait_fence_dup` (even when `render_fence_present == false`), set `waited_dropped_overlay_fences = true`, and stage `in_fence_fd: if attempt.in_fence { overlay.acquire_fence.as_ref().map(|fd| fd.as_raw_fd() as i64).or(Some(-1)) } else { Some(-1) }` when staging `PlaneCommit::Attach`.
     - Stage each `PlannedOverlay` via `stage_plane_commit(req, &PlaneCommit::Attach { props: overlay.plane_props, crtc: Some(crtc), fb: Some(overlay.framebuffer.id()), geometry: Some(overlay.geometry), in_fence_fd, damage_clips: Some(0), hotspot: None, color_encoding: overlay.color_encoding, color_range: overlay.color_range })`.
     - Stage `PlaneCommit::Detach` for every plane in `output.committed_overlay_planes` that is NOT in the current frame's `overlays` (and skip active overlay handles in `stale_non_primary_planes` when `pending_modeset` is set).
     - On successful commit, update `output.committed_overlay_planes` to the newly active overlay `PlaneId`s, update `output.last_overlay_surface_keys`, and store `overlay_fbs: Vec<ExternalScanoutFb>` (combining each overlay's `framebuffer` + its `release_token`) in `SubmittedFrame::Composited`.
   - In `submit_direct_scanout`:
     - Stage `PlaneCommit::Detach` for every plane in `output.committed_overlay_planes`, and clear `output.committed_overlay_planes` & `output.last_overlay_surface_keys` on successful direct-scanout commit.

### Tests

1. `src/drm/kms_submit.rs`: `async_flip_gate_blocks_when_overlays_are_active_or_detaching`
2. Full `drm::` test suite passes unchanged.

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema drm:: -- --test-threads=8 && cargo build --bin tema
```

**Commit:** `drm: wire hardware overlay plane offloading, detach, and GPU fallback`
