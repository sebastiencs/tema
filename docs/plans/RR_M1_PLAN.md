# Milestone 1 (`M1`) Plan — Critical Crash, Hang, Timebase & Enumeration Safety

This plan implements **Milestone 1 (`M1`)** of `RENDER_REVIEW_DESIGN.md` in five small phases (four independent parallel phases plus one final integration phase touching `src/state.rs`, `src/udev.rs`, and `src/drm.rs`). It eliminates every client-triggerable and kernel-data panic, stack overflow, infinite loop, GBM device-destruction ordering hazard, unbounded main-thread fence wait, 49.7-day millisecond clock freeze, unrecoverable `DrmReader` error state, and multi-GPU closing-snapshot cross-device/use-after-remove bug.

## Prerequisites
- Branch `render-review` at commit `4c00859` (`Add RENDER_REVIEW_DESIGN.md`), based on `wip` (`f28f49e`).
- Baseline checks pass: `cargo fmt -- --check`, `cargo check --bins`, `cargo test`.

## Read first
- `RENDER_REVIEW_DESIGN.md` — Goals, Architecture §§1 & 6, Decisions `D1`, `D2`, `D10`, and Milestone `M1`.
- `src/utils.rs` (lines 1–40), `src/seat.rs` (lines 2655–2675), `src/cursor.rs` (lines 570–585), `src/capture.rs` (lines 1805–1825), `src/wayland_objects/wl_display.rs` (lines 1–25), `src/wayland_objects/wl_surface.rs` (lines 60–80, 1395–1415, 1695–1725).
- `src/transform.rs` (lines 215–240).
- `src/wayland_objects/wl_subcompositor.rs` (lines 65–125), `src/wayland_objects/xdg_surface.rs` (lines 1045–1115), `src/wayland_objects/zwlr_layer_surface_v1.rs` (lines 1365–1405).
- `src/scene/output_composition.rs` (lines 65–90), `src/scene/visibility.rs` (lines 85–105, 245–260, 370–380).
- `src/gbm/gbm.rs` (lines 35–265, 365–568).
- `src/sync.rs` (lines 120–185, 270–300).
- `src/drm.rs` (lines 2130–2150, 3718–3738, 5245–5260, 5890–6266, 6395–6676, 9005–9116, 10465–10545, 10795–10865, 11550–11610, 13075–13115).
- `src/state.rs` (lines 3695–3725), `src/udev.rs` (lines 205–220, 635–680).

## What it is, and what it is not
- **What works when done:**
  - `derive_logical_size` handles arbitrary client `buffer_scale` (including `<= 0` and `i32::MAX`) without overflow or panic (`2-#9`).
  - Surface nesting depth (subsurfaces and popups, including combined chains) is capped at `MAX_SURFACE_TREE_DEPTH = 64` at protocol attachment time (`wl_subcompositor.get_subsurface`, `xdg_surface.get_popup`, `zwlr_layer_surface_v1.get_popup`) and guarded in DRM recursive surface traversals (`2-#10`).
  - `compose_output_with_policy` and `src/scene/visibility.rs` return empty / `false` instead of panicking when an output is absent from layout bounds (`2-#11b`).
  - One shared wrapping 32-bit monotonic millisecond clock in `src/utils.rs` replaces all five saturating implementations (`drm.rs`, `cursor.rs`, `wl_surface.rs`, `wl_display.rs`, `capture.rs`) and `seat.rs` delegates to it (`5-#4`).
  - `BufferObject` and `GbmSurface` hold an `Rc<GbmDeviceInner>` keeping the `gbm_device` and allocator `DrmFd` alive until every BO/surface is destroyed; `PlanarBuffer` and `Buffer::handle` validate GEM handles (rejecting `0` and `-1`/`u32::MAX`) and clamp plane counts to `0..=4` (`4-#15a/b`).
  - Explicit-sync commit-queue readiness (`is_ready_now`, `prepare_waiter_fd`) waits for signaled fences (`wait_available = false`), and `wait_sync_file_cpu` enforces a finite 2-second deadline (`5-#12a/b`).
  - `get_in_formats` / `parse_in_formats_blob` handles unknown fourccs, version mismatches, checked offsets, and bit-63 modifier masks without panicking or looping forever (`8-#6`); CRTC/plane/connector discovery uses fallible `Drm::readable_properties` instead of panicking `get_props` (`8-#7`).
  - `DrmReader` ignores stale-generation `ReadChunk` before clearing `read_op_id`, clears `read_buffer` on malformed event headers, and distinguishes `PollError` vs `ReadError` with recovery on non-terminal errors (`1-#10`, `5-#16c/d`).
  - Closing snapshots are filtered by `drm_id` during output rendering and purged with the dying device's context bound during backend removal (`7-#2`).
- **Out of scope (deferred to later milestones):**
  - Renderer damage/clear/blur/UAF/leak fixes (`M2a`–`M2d`), KMS flip tagging/watchdog/cursor recovery (`M3a`), scheduler cadence & buffer releases (`M3b`–`M3c`), partial damage & direct scanout (`M4a`–`M4b`), remaining KMS discovery/hotplug items (`M5a`–`M5b`), color/HDR (`M6a`–`M6b`), remaining animation fixes (`M7`), and perf pooling/caching (`M8a`–`M8b`).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D1 | Milestone-scoped plan (5 small phases) drafted directly from current code. |
| D2 | Keep `src/drm.rs` in place; no structural module split. |
| D10 | Explicit-sync commit-queue readiness waits for signaled fences (`wait_available = false`); forced commits still use GPU `wait_acquire` / `IN_FENCE_FD`. |

No new user answers are required for M1.

## Versions
No new dependencies are added in M1.

## Dependency Graph

```text
  M1-P1 (clock, transform, surface depth protocol, scene bounds)  ──┐
  M1-P2 (GBM device Rc lifetime + safe plane handles)             ──┼──► M1-P5 (drm.rs clock/depth + 7-#2 multi-GPU closing snapshots)
  M1-P3 (sync.rs wait_available=false + bounded CPU wait)         ──┤
  M1-P4 (drm.rs get_in_formats, readable_properties, DrmReader)   ──┘
```

**Parallelism:** `M1-P1`, `M1-P2`, `M1-P3`, and `M1-P4` have completely disjoint **Edit** lists and run in parallel in separate worktrees cut from the same base commit. `M1-P5` runs after `M1-P1` and `M1-P4` are merged (it uses `crate::utils::monotonic_time_msec` and `MAX_SURFACE_TREE_DEPTH` from `M1-P1`, and edits `src/drm.rs` after `M1-P4`).

| Phase | Files Edited |
|---|---|
| `M1-P1` | `src/utils.rs`, `src/seat.rs`, `src/cursor.rs`, `src/capture.rs`, `src/transform.rs`, `src/scene/output_composition.rs`, `src/scene/visibility.rs`, `src/wayland_objects/wl_display.rs`, `src/wayland_objects/wl_surface.rs`, `src/wayland_objects/wl_subcompositor.rs`, `src/wayland_objects/xdg_surface.rs`, `src/wayland_objects/zwlr_layer_surface_v1.rs` |
| `M1-P2` | `src/gbm/gbm.rs` |
| `M1-P3` | `src/sync.rs` |
| `M1-P4` | `src/drm.rs` |
| `M1-P5` | `src/state.rs`, `src/udev.rs`, `src/drm.rs` |

---

## Phase M1-P1 — Shared Wrapping Clock, Overflow-Safe Logical Size, Surface Depth Cap & Panic-Free Scene Bounds

**Goal:** Eliminate overflow in `derive_logical_size`, cap subsurface/popup tree depth at protocol attachment time, make missing-output scene composition non-panicking, and replace all non-DRM saturating millisecond clocks with one wrapping `crate::utils` clock.

**Edit:**
- `src/utils.rs`
- `src/seat.rs`
- `src/cursor.rs`
- `src/capture.rs`
- `src/transform.rs`
- `src/scene/output_composition.rs`
- `src/scene/visibility.rs`
- `src/wayland_objects/wl_display.rs`
- `src/wayland_objects/wl_surface.rs`
- `src/wayland_objects/wl_subcompositor.rs`
- `src/wayland_objects/xdg_surface.rs`
- `src/wayland_objects/zwlr_layer_surface_v1.rs`

### Contracts & Steps

1. **Wrapping monotonic clock (`src/utils.rs`, `src/seat.rs`, `src/cursor.rs`, `src/capture.rs`, `src/wayland_objects/wl_display.rs`, `src/wayland_objects/wl_surface.rs`) (`5-#4`):**
   Add the following helpers to `src/utils.rs`:
   ```rust
   pub(crate) fn timespec_to_usec(ts: libc::timespec) -> u64 {
       if ts.tv_sec < 0 || ts.tv_nsec < 0 {
           return 0;
       }
       (ts.tv_sec as u64)
           .saturating_mul(1_000_000)
           .saturating_add((ts.tv_nsec as u64) / 1_000)
   }

   pub(crate) fn timespec_to_wrapping_msec(ts: libc::timespec) -> u32 {
       if ts.tv_sec < 0 || ts.tv_nsec < 0 {
           return 0;
       }
       let millis = (ts.tv_sec as u64)
           .wrapping_mul(1_000)
           .wrapping_add((ts.tv_nsec as u64) / 1_000_000);
       millis as u32
   }

   pub(crate) fn monotonic_time_usec() -> u64 {
       let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
       if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
           return 0;
       }
       timespec_to_usec(ts)
   }

   /// CLOCK_MONOTONIC milliseconds truncated modulo 2^32 (Wayland wire timebase).
   pub(crate) fn monotonic_time_msec() -> u32 {
       let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
       if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
           return 0;
       }
       timespec_to_wrapping_msec(ts)
   }
   ```
   - In `src/seat.rs`: delegate `monotonic_time_usec()` to `crate::utils::monotonic_time_usec()` and `monotonic_time_msec()` to `crate::utils::monotonic_time_msec()`.
   - In `src/cursor.rs`, `src/wayland_objects/wl_display.rs`, `src/wayland_objects/wl_surface.rs`: delete the local saturating `fn monotonic_time_msec()` and call `crate::utils::monotonic_time_msec()`.
   - In `src/capture.rs`: delete the local saturating `fn monotonic_millis()` and replace its call sites with `crate::utils::monotonic_time_msec()`.

2. **Overflow-safe `derive_logical_size` (`src/transform.rs`) (`2-#9`):**
   Update `derive_logical_size` so the non-viewport branch uses `u64` math and clamps `buffer_scale` to at least `1` and negative extents to `0`:
   ```rust
   let transformed = transformed_buffer_size(buffer_size, transform);
   let scale = u64::try_from(buffer_scale.max(1)).unwrap_or(1);
   let div_ceil = |extent: i32| -> i32 {
       let extent = u64::try_from(extent.max(0)).unwrap_or(0);
       extent.div_ceil(scale).min(i32::MAX as u64) as i32
   };
   SizeI {
       width: div_ceil(transformed.width),
       height: div_ceil(transformed.height),
   }
   ```

3. **Surface tree depth constant and iterative helpers (`src/wayland_objects/wl_surface.rs`) (`2-#10`):**
   Add the following `pub(crate)` items to `src/wayland_objects/wl_surface.rs`:
   ```rust
   pub(crate) const MAX_SURFACE_TREE_DEPTH: usize = 64;

   /// Number of subsurface / popup ancestor hops above `surface` (0 for a root).
   /// Iterative and cycle-safe.
   pub(crate) fn surface_tree_ancestor_depth(
       surface: Resolved<WlSurfaceId>,
       state: &State,
   ) -> usize {
       let mut depth = 0usize;
       let mut visited = std::collections::HashSet::new();
       visited.insert(surface.object_id());
       let mut current = surface;
       loop {
           let Some(wl_surface) = current.try_ref(state) else {
               break;
           };
           let next = wl_surface
               .parent_surface()
               .copied()
               .or_else(|| state.popup_parent_surface_with_ref(current, wl_surface));
           let Some(parent) = next else {
               break;
           };
           if !visited.insert(parent.object_id()) {
               break;
           }
           depth += 1;
           current = parent;
       }
       depth
   }

   /// Maximum downward depth of subsurface and popup descendants under `root`
   /// (0 when `root` has no children). Iterative and cycle-safe.
   pub(crate) fn surface_tree_descendant_depth(
       root: Resolved<WlSurfaceId>,
       state: &State,
   ) -> usize {
       let mut max_depth = 0usize;
       let mut visited = std::collections::HashSet::new();
       visited.insert(root.object_id());
       let mut stack = vec![(root, 0usize)];
       while let Some((surface, depth)) = stack.pop() {
           if depth > max_depth {
               max_depth = depth;
           }
           if let Some(wl_surface) = surface.try_ref(state) {
               for entry in wl_surface
                   .tree
                   .pending_stack
                   .iter()
                   .chain(wl_surface.tree.current_stack.iter())
               {
                   if let StackEntry::Child(child) = *entry {
                       if visited.insert(child.object_id()) {
                           stack.push((child, depth + 1));
                       }
                   }
               }
           }
           for popup in state.popup_child_surfaces(surface) {
               if visited.insert(popup.object_id()) {
                   stack.push((popup, depth + 1));
               }
           }
       }
       max_depth
   }
   ```
   (Check `wl_surface.rs` imports: `Resolved`, `WlSurfaceId`, `State`, `StackEntry` are already in scope.)

4. **Enforce `MAX_SURFACE_TREE_DEPTH` on all three tree-attachment protocol requests (`2-#10`):**
   - **`src/wayland_objects/wl_subcompositor.rs` (`GetSubsurface`):** right after the `is_ancestor_of` check (before `client.insert_object`), compute:
     ```rust
     let parent_depth =
         crate::wayland_objects::wl_surface::surface_tree_ancestor_depth(parent, state);
     let child_height =
         crate::wayland_objects::wl_surface::surface_tree_descendant_depth(surface, state);
     if parent_depth
         .saturating_add(1)
         .saturating_add(child_height)
         > crate::wayland_objects::wl_surface::MAX_SURFACE_TREE_DEPTH
     {
         client.send_protocol_error(
             dispatcher,
             self.id.into(),
             wl_subcompositor::Error::BadParent as u32,
             "get_subsurface exceeds maximum surface tree nesting depth",
         );
         return Ok(());
     }
     ```
   - **`src/wayland_objects/xdg_surface.rs` (`GetPopup`):** inside `if let Some(parent_surface_id) = parent { ... }` right after the `valid_parent` check (before `set_role_kind`), extract `parent_wl = parent_surface_id.try_ref(state).map(XdgSurface::wl_surface)` and check:
     ```rust
     if let Some(parent_wl) = parent_surface_id.try_ref(state).map(XdgSurface::wl_surface) {
         let parent_depth =
             crate::wayland_objects::wl_surface::surface_tree_ancestor_depth(parent_wl, state);
         let child_height = crate::wayland_objects::wl_surface::surface_tree_descendant_depth(
             self.wl_surface,
             state,
         );
         if parent_depth
             .saturating_add(1)
             .saturating_add(child_height)
             > crate::wayland_objects::wl_surface::MAX_SURFACE_TREE_DEPTH
         {
             self.send_wm_base_error(
                 client,
                 dispatcher,
                 xdg_wm_base::Error::InvalidPopupParent,
                 "popup nesting exceeds maximum surface tree depth",
             );
             return Ok(());
         }
     }
     ```
   - **`src/wayland_objects/zwlr_layer_surface_v1.rs` (`GetPopup`):** after verifying `popup_surface_alive && self.surface.try_ref(state).is_some()` and **before** `popup.ref_mut(state).assign_layer_parent(this)`:
     ```rust
     let Some(popup_wl) = popup
         .try_ref(state)
         .and_then(|p| p.xdg_surface().try_ref(state))
         .map(|xdg| xdg.wl_surface())
     else {
         return Ok(());
     };
     let parent_depth =
         crate::wayland_objects::wl_surface::surface_tree_ancestor_depth(self.surface, state);
     let child_height =
         crate::wayland_objects::wl_surface::surface_tree_descendant_depth(popup_wl, state);
     if parent_depth
         .saturating_add(1)
         .saturating_add(child_height)
         > crate::wayland_objects::wl_surface::MAX_SURFACE_TREE_DEPTH
     {
         self.send_error(
             client,
             dispatcher,
             zwlr_layer_surface_v1::Error::InvalidSurfaceState,
             "layer popup exceeds maximum surface tree depth",
         );
         return Ok(());
     }
     ```

5. **Non-panicking missing-output bounds in scene composition & visibility (`src/scene/output_composition.rs`, `src/scene/visibility.rs`) (`2-#11b`):**
   - In `src/scene/output_composition.rs` (`compose_output_with_policy`): replace `.expect("compose_output requires an existing output")` with:
     ```rust
     let Some(usable_bounds) = layer_layout
         .usable_by_output
         .get(&output_id)
         .copied()
         .or_else(|| state.output_bounds(output_id))
     else {
         return OutputCompositionView {
             output_id,
             usable_bounds: RectI { x: 0, y: 0, width: 0, height: 0 },
             entries: Vec::new(),
         };
     };
     ```
   - In `src/scene/visibility.rs`: change `fn output_bounds(state: &State, output_id: OutputId) -> Option<RectI> { state.output_bounds(output_id) }`. Update its two callers:
     - In `render_participates` (around line 93): `let Some(output) = output_bounds(ctx.state, ctx.output_id) else { return false; };`
     - In `scene_entry_belongs_to_output_with_policy` (`SceneRole::UnmanagedRoot`, around line 252):
       ```rust
       SceneRole::UnmanagedRoot => output_bounds(state, output_id).is_some_and(|output| {
           root_bounds_for_output_membership(state, entry.root_surface)
               .map(|bounds| bounds.intersects(output))
               .unwrap_or(true)
       }),
       ```

### Tests
- `utils::tests::timespec_to_wrapping_msec_wraps_past_u32_max` (add `#[cfg(test)] mod tests` to `src/utils.rs`): verifies `4_294_967s + 295ms -> u32::MAX`, `4_294_967s + 296ms -> 0`, `5_000_000s -> (5_000_000_000u64 as u32)`, and negative `tv_sec` -> `0`.
- `transform::tests::derive_logical_size_handles_extreme_scales_without_overflow`: verifies `(i32::MAX, i32::MAX)` with `buffer_scale = i32::MAX` -> `(1, 1)`, `(1, 1)` with `buffer_scale = i32::MAX` -> `(1, 1)`, `buffer_scale = 0` and `-2` treated as `1`, and `(0, 0)` with `buffer_scale = 2` -> `(0, 0)`.
- `wl_subcompositor::tests::get_subsurface_rejects_nesting_past_max_depth`: chains `MAX_SURFACE_TREE_DEPTH` subsurfaces (succeeds), then rejects the next with `wl_subcompositor::Error::BadParent`; also tests attaching a pre-built subtree onto a deep parent so `parent_depth + 1 + child_height > MAX_SURFACE_TREE_DEPTH` is rejected.
- `xdg_surface::tests::get_popup_rejects_nesting_past_max_depth`: builds a subsurface tree of height `MAX_SURFACE_TREE_DEPTH` on the popup's `wl_surface` before `get_popup` (or a deep ancestor chain) and verifies `get_popup` sends `xdg_wm_base::Error::InvalidPopupParent`.
- `zwlr_layer_surface_v1::tests::get_popup_rejects_nesting_past_max_depth`: attaches a subsurface chain of height `MAX_SURFACE_TREE_DEPTH` to an unparented `xdg_popup`'s `wl_surface` and verifies `zwlr_layer_surface_v1.get_popup` sends `zwlr_layer_surface_v1::Error::InvalidSurfaceState`.
- `scene::output_composition::tests::compose_output_missing_output_returns_empty_without_panicking`: calls `compose_output` with an `OutputId` not in `state.outputs` and verifies `entries.is_empty()` and `usable_bounds == RectI { x: 0, y: 0, width: 0, height: 0 }`.
- `scene::visibility::tests::visibility_missing_output_returns_false_without_panicking`: calls `scene_entry_belongs_to_output` / `render_participates` with a missing `OutputId` and verifies `false`.

### Done when
```bash
cargo fmt -- --check
cargo test --bin tema -- utils:: transform:: cursor:: seat::tests::the_compositor_clock_wraps_like_input_time scene::output_composition:: scene::visibility:: wayland_objects::wl_subcompositor:: wayland_objects::xdg_surface:: wayland_objects::zwlr_layer_surface_v1::
```

**Commit:** `Bound surface tree depth, fix logical size overflow, and unify wrapping ms clock`

---

## Phase M1-P2 — Safe GBM Device Lifetime & Plane Handle Validation

**Goal:** Keep `GbmDevice` and its `DrmFd` alive via `Rc<GbmDeviceInner>` while any `BufferObject` or `GbmSurface` exists, and reject invalid/out-of-range plane counts and GEM handles (`0`, `-1`/`u32::MAX`) without panicking or UB.

**Edit:**
- `src/gbm/gbm.rs`

### Contracts & Steps

1. **Introduce `GbmDeviceInner` (`4-#15b`):**
   Add `std::rc::Rc` import and define:
   ```rust
   #[derive(Debug)]
   struct GbmDeviceInner {
       drm: DrmFd,
       raw: *mut sys::gbm_device,
       origin: AllocatorOrigin,
   }

   impl Drop for GbmDeviceInner {
       fn drop(&mut self) {
           if !self.raw.is_null() {
               unsafe { sys::gbm_device_destroy(self.raw) };
               self.raw = std::ptr::null_mut();
           }
       }
   }

   #[derive(Debug)]
   pub struct GbmDevice {
       pub gbm_device: *mut sys::gbm_device,
       inner: Rc<GbmDeviceInner>,
   }
   ```
   - Remove `impl Drop for GbmDevice` (cleanup now happens when the last `Rc<GbmDeviceInner>` drops, guaranteeing `gbm_bo_destroy` / `gbm_surface_destroy` always run before `gbm_device_destroy`, which in turn runs before `DrmFd` drops).
   - Update `AsFd`, `AsRawFd`, `describe_node`, `allocator_fd`, and `GbmDevice::new` / `open_allocator` to access `self.inner.drm` / `self.inner.origin` and store `inner: Rc::new(GbmDeviceInner { drm, raw: gbm_device, origin })` plus `gbm_device` mirror pointer.
   - Add `_device: Rc<GbmDeviceInner>` to both `GbmSurface` and `BufferObject` (placed **after** `surface` / `bo` fields — Rust runs `Drop::drop` before dropping fields, so `gbm_surface_destroy` / `gbm_bo_destroy` runs while `_device` is still alive).
   - Update `create_surface`, `create_bo_with_size`, and `exported_bo(bo: *mut gbm_bo, device: Rc<GbmDeviceInner>)` to pass `Rc::clone(&self.inner)`.
   - Keep `pub gbm_device: *mut sys::gbm_device` unchanged so `src/render/gles/context.rs` requires zero changes.

2. **Safe plane handle & plane count parsing (`4-#15a`):**
   Add a pure helper:
   ```rust
   fn parse_gbm_plane_handle(raw: u64) -> Option<NonZeroU32> {
       let handle = raw as u32;
       if handle == 0 || handle == u32::MAX {
           return None;
       }
       NonZeroU32::new(handle)
   }

   fn clamped_plane_count(raw: i32) -> usize {
       raw.clamp(0, 4) as usize
   }
   ```
   - In `impl drm::buffer::Buffer for BufferObject::handle`:
     Replace `std::mem::transmute(handle)` with:
     ```rust
     let raw = unsafe { sys::gbm_bo_get_handle(self.bo) };
     parse_gbm_plane_handle(raw)
         .expect("GBM buffer returned an invalid GEM handle")
         .into()
     ```
   - In `impl drm::buffer::PlanarBuffer for BufferObject`:
     - `pitches`: loop `for index in 0..clamped_plane_count(self.plane_count())` calling `gbm_bo_get_stride_for_plane(self.bo, index as i32)`.
     - `handles`: loop `for index in 0..clamped_plane_count(self.plane_count())`, compute `let raw = unsafe { sys::gbm_bo_get_handle_for_plane(self.bo, index as i32) };` and set `handles[index] = parse_gbm_plane_handle(raw).map(Into::into);` (never `.unwrap()`).
     - `offsets`: loop `for index in 0..clamped_plane_count(self.plane_count())` calling `gbm_bo_get_offset(self.bo, index as i32)`.

### Tests
- `gbm::gbm::tests::parse_gbm_plane_handle_rejects_zero_and_error_sentinel`: verifies `0 -> None`, `u32::MAX as u64 -> None`, `u64::MAX -> None`, `(-1i32 as u32) as u64 -> None`, `1 -> Some(1)`, `42 -> Some(42)`.
- `gbm::gbm::tests::clamped_plane_count_bounds_invalid_counts`: verifies `-1 -> 0`, `0 -> 0`, `1 -> 1`, `4 -> 4`, `5 -> 4`, `i32::MAX -> 4`.
- `gbm::gbm::tests::buffer_object_keeps_gbm_device_alive_after_device_drop`: gated on `crate::render::amdgpu::open_test_navi31()` (returns early if no test GPU, matching existing test `gbm_linear_modifier_allocates_linear_scanout_bo`), imports `drm::buffer::PlanarBuffer`, creates a `GbmDevice`, allocates a `BufferObject`, drops `GbmDevice` first, inspects `bo.handles()` / `bo.pitches()` / `bo.offsets()`, and then drops `bo` cleanly without crashing.

### Done when
```bash
cargo fmt -- --check
cargo test --bin tema -- gbm::
```

**Commit:** `Tie GBM buffers to GbmDevice lifetime and validate plane handles`

---

## Phase M1-P3 — Signaled-Only Explicit Sync Readiness & Bounded CPU Sync-File Wait

**Goal:** Wait for signaled fences in explicit-sync commit-queue readiness (`wait_available = false`, per D10) and bound `wait_sync_file_cpu` with a finite monotonic deadline so a wedged fence never hangs the compositor main thread.

**Edit:**
- `src/sync.rs`

### Contracts & Steps

1. **Signaled-only explicit-sync readiness (`5-#12a`, per D10):**
   - In `AcquireSync::is_ready_now` (`src/sync.rs:126-133`): change the `wait_available` argument to `timeline.drm().syncobj_timeline_wait(&[timeline.handle()], &[*point], 0, false, false, false)` from `true` to `false`.
   - In `AcquireSync::prepare_waiter_fd` (`src/sync.rs:175-177`): change the `wait_available` argument to `timeline.drm().syncobj_eventfd(timeline.handle(), *point, eventfd.as_fd(), false)` from `true` to `false`.

2. **Bounded CPU sync-file wait (`5-#12b`):**
   Add constant and helper in `src/sync.rs`:
   ```rust
   pub(crate) const SYNC_FILE_CPU_WAIT_TIMEOUT: std::time::Duration =
       std::time::Duration::from_secs(2);

   /// Last-resort correctness fallback when the renderer cannot wait on the native fence.
   pub(crate) fn wait_sync_file_cpu(fd: std::os::fd::BorrowedFd<'_>) -> io::Result<()> {
       wait_sync_file_cpu_timeout(fd, SYNC_FILE_CPU_WAIT_TIMEOUT)
   }

   pub(crate) fn wait_sync_file_cpu_timeout(
       fd: std::os::fd::BorrowedFd<'_>,
       timeout: std::time::Duration,
   ) -> io::Result<()> {
       let now = std::time::Instant::now();
       let deadline = now.checked_add(timeout).unwrap_or(now);
       loop {
           let remaining = deadline.saturating_duration_since(std::time::Instant::now());
           let timeout_ms: i32 = if remaining.is_zero() {
               0
           } else {
               let millis = remaining.as_millis().min(i32::MAX as u128) as i32;
               millis.max(1)
           };
           let mut pfd = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
           let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
           if ready < 0 {
               let error = io::Error::last_os_error();
               if error.kind() == io::ErrorKind::Interrupted {
                   continue;
               }
               return Err(error);
           }
           if ready == 0 {
               if std::time::Instant::now() >= deadline {
                   return Err(io::Error::new(
                       io::ErrorKind::TimedOut,
                       "sync file wait timed out",
                   ));
               }
               continue;
           }
           if (pfd.revents & libc::POLLNVAL) != 0 {
               return Err(io::Error::from_raw_os_error(libc::EBADF));
           }
           // An errored fence reports POLLERR/POLLHUP: it is signaled and will never set POLLIN.
           if (pfd.revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP)) != 0 {
               return Ok(());
           }
           if std::time::Instant::now() >= deadline {
               return Err(io::Error::new(
                   io::ErrorKind::TimedOut,
                   "sync file wait timed out",
               ));
           }
       }
   }
   ```

### Tests
- `sync::tests::wait_sync_file_cpu_timeout_returns_timed_out_on_unready_fd`: creates a pipe with nothing written, calls `wait_sync_file_cpu_timeout(read.as_fd(), Duration::from_millis(20))`, asserts `Err` with `io::ErrorKind::TimedOut`.
- `sync::tests::wait_sync_file_cpu_timeout_succeeds_immediately_when_ready`: writes 1 byte to a pipe, calls `wait_sync_file_cpu_timeout(read.as_fd(), Duration::ZERO)`, asserts `Ok(())`.
- `sync::tests::wait_sync_file_cpu_timeout_succeeds_on_pollhup`: drops write end of pipe so `POLLHUP` is raised, calls `wait_sync_file_cpu_timeout(read.as_fd(), Duration::from_millis(20))`, asserts `Ok(())`.
- `sync::tests::wait_sync_file_cpu_timeout_zero_on_unready_fd_times_out`: calls `wait_sync_file_cpu_timeout(read.as_fd(), Duration::ZERO)` on empty pipe, asserts `TimedOut`.

### Done when
```bash
cargo fmt -- --check
cargo test --bin tema -- sync::
```

**Commit:** `Bound CPU sync-file waits and wait for signaled explicit-sync fences`

---

## Phase M1-P4 — Safe KMS Property & `IN_FORMATS` Enumeration and Self-Recovering `DrmReader`

**Goal:** Eliminate panics and the bit-63 shift overflow / infinite loop in `IN_FORMATS` parsing, replace panicking `get_props` with fallible `readable_properties`, and make `DrmReader` ignore stale `ReadChunk` generations cleanly, clear corrupt event buffers, and re-arm on recoverable poll/read errors.

**Edit:**
- `src/drm.rs`

### Contracts & Steps

1. **Replace `get_props` with `Drm::readable_properties` (`8-#7`):**
   - Delete `fn get_props` (`src/drm.rs:2133-2146`).
   - Update `Drm::make_crtc` (`src/drm.rs:5892`) return type from `(crtc::Handle, Crtc)` to `Option<(crtc::Handle, Crtc)>`, wrapping the final `(handle, crtc)` at line 5930 in `Some((handle, crtc))`. Replace `get_props(drm, crtc)` with `Self::readable_properties(drm, crtc)` — on `Err(error)`, `log::warn!("skipping DRM CRTC {crtc:?}: {error}"); return None;`. Update its caller at `src/drm.rs:5253` from `.map(make_crtc)` to `.filter_map(make_crtc)`.
   - In `Drm::make_plane` (`src/drm.rs:5980`): replace `get_props(drm, plane)` with `Self::readable_properties(drm, plane)` — on `Err(error)`, `log::warn!("skipping DRM plane {plane:?}: {error}"); return None;`.
   - In `Drm::make_connector` (`src/drm.rs:6070`): replace `get_props(drm, connector_handle)` with `Self::readable_properties(drm, connector_handle)` — on `Err(error)`, `log::warn!("skipping DRM connector {connector_handle:?}: {error}"); return None;`.

2. **Safe `parse_in_formats_blob` & `get_in_formats` (`8-#6`):**
   Extract `fn parse_in_formats_blob(blob: &[u8]) -> std::io::Result<Vec<InFormat>>` and call it from `get_in_formats`:
   ```rust
   fn get_in_formats(drm: &DrmFd, prop: u64) -> std::io::Result<Vec<InFormat>> {
       let blob = drm.get_property_blob(prop)?;
       parse_in_formats_blob(&blob)
   }

   fn parse_in_formats_blob(blob: &[u8]) -> std::io::Result<Vec<InFormat>> {
       use std::io::ErrorKind::InvalidData;

       if blob.len() < std::mem::size_of::<drm_ffi::drm_format_modifier_blob>() {
           return Err(InvalidData.into());
       }

       let to_u32 = |bytes: &[u8; 4]| u32::from_ne_bytes(*bytes);
       let to_u64 = |bytes: &[u8; 8]| u64::from_ne_bytes(*bytes);

       let mut blob_iter = blob.iter().copied().array_chunks::<4>();
       let mut read_header_u32 = || -> std::io::Result<u32> {
           let chunk = blob_iter
               .next()
               .ok_or_else(|| std::io::Error::from(InvalidData))?;
           Ok(to_u32(&chunk))
       };

       let header = drm_ffi::drm_format_modifier_blob {
           version: read_header_u32()?,
           flags: read_header_u32()?,
           count_formats: read_header_u32()?,
           formats_offset: read_header_u32()?,
           count_modifiers: read_header_u32()?,
           modifiers_offset: read_header_u32()?,
       };

       if header.version != 1 {
           return Err(std::io::Error::new(
               InvalidData,
               format!("unsupported IN_FORMATS blob version {}", header.version),
           ));
       }

       const MODIFIER_BLOB_ENTRY: usize = std::mem::size_of::<drm_ffi::drm_format_modifier>();
       let formats_start = header.formats_offset as usize;
       let formats_bytes = (header.count_formats as usize)
           .checked_mul(4)
           .ok_or_else(|| std::io::Error::from(InvalidData))?;
       let formats_end = formats_start
           .checked_add(formats_bytes)
           .ok_or_else(|| std::io::Error::from(InvalidData))?;

       let modifiers_start = header.modifiers_offset as usize;
       let modifiers_bytes = (header.count_modifiers as usize)
           .checked_mul(MODIFIER_BLOB_ENTRY)
           .ok_or_else(|| std::io::Error::from(InvalidData))?;
       let modifiers_end = modifiers_start
           .checked_add(modifiers_bytes)
           .ok_or_else(|| std::io::Error::from(InvalidData))?;

       let formats_slice = blob
           .get(formats_start..formats_end)
           .ok_or_else(|| std::io::Error::from(InvalidData))?;
       let mut formats_iter = formats_slice.iter().copied().array_chunks::<4>();
       let mut read_u32 = || -> std::io::Result<u32> {
           let chunk = formats_iter
               .next()
               .ok_or_else(|| std::io::Error::from(InvalidData))?;
           Ok(to_u32(&chunk))
       };

       // Preserve slot indices for unknown kernel fourccs so modifier bitmasks stay aligned.
       let mut formats: Vec<Option<InFormat>> = (0..header.count_formats)
           .map(|_| {
               let raw = read_u32()?;
               Ok(DrmFourcc::try_from(raw)
                   .ok()
                   .map(|format| InFormat { format, modifiers: BTreeSet::new() }))
           })
           .collect::<Result<Vec<_>, std::io::Error>>()?;

       let modifiers_slice = blob
           .get(modifiers_start..modifiers_end)
           .ok_or_else(|| std::io::Error::from(InvalidData))?;
       let mut modifiers_iter = modifiers_slice
           .iter()
           .copied()
           .array_chunks::<MODIFIER_BLOB_ENTRY>();
       let mut read_modifier = || -> std::io::Result<drm_ffi::drm_format_modifier> {
           let bytes = modifiers_iter
               .next()
               .ok_or_else(|| std::io::Error::from(InvalidData))?;
           Ok(drm_ffi::drm_format_modifier {
               formats: to_u64(&bytes[0..8].try_into().unwrap()),
               offset: to_u32(&bytes[8..12].try_into().unwrap()),
               pad: to_u32(&bytes[12..16].try_into().unwrap()),
               modifier: to_u64(&bytes[16..24].try_into().unwrap()),
           })
       };

       for _ in 0..header.count_modifiers {
           let drm_ffi::drm_format_modifier { formats: mut bitfields, offset, pad: _, modifier } =
               read_modifier()?;

           while bitfields != 0 {
               let index = bitfields.trailing_zeros();
               bitfields &= !(1u64 << index);
               let Some(slot_idx) = (offset as usize).checked_add(index as usize) else {
                   continue;
               };
               if let Some(Some(in_format)) = formats.get_mut(slot_idx) {
                   in_format.modifiers.insert(Modifier(modifier));
               }
           }
       }

       Ok(formats.into_iter().flatten().collect())
   }
   ```

3. **Self-recovering `DrmReader` (`1-#10`, `5-#16c/d`):**
   - Add variant `PollError { error: std::io::Error, generation: u64 }` to `DrmReaderAction`.
   - Add helper:
     ```rust
     fn is_terminal_drm_reader_error(error: &std::io::Error) -> bool {
         matches!(error.raw_os_error(), Some(libc::EBADF | libc::ENODEV | libc::ECANCELED))
     }
     ```
   - In `DrmReader::dispatch_poll`: map `Err(error)` to `DrmReaderAction::PollError { error, generation }`.
   - In `DrmReader::process`:
     - `ReadChunk { buffer, generation }`: move `if generation != self.generation { return Ok(()); }` **before** `self.read_op_id = None;`.
     - Inside `ReadChunk`'s `Err(())` arm from `self.read_buffer.next_event()`: call `self.read_buffer.clear();` before `self.dispatch_read_some(dispatcher);`.
     - `PollError { error, generation }`:
       ```rust
       if generation != self.generation {
           return Ok(());
       }
       self.poll_op_id = None;
       if is_terminal_drm_reader_error(&error) {
           log::warn!("DRM event poll stopped: {:?}", error);
       } else {
           log::error!("DRM event poll error, re-arming: {:?}", error);
           self.dispatch_poll(dispatcher);
       }
       ```
     - `ReadError { error, generation }`:
       ```rust
       if generation != self.generation {
           return Ok(());
       }
       self.read_op_id = None;
       if is_terminal_drm_reader_error(&error) {
           log::warn!("DRM event read stopped: {:?}", error);
       } else if error.kind() == std::io::ErrorKind::Interrupted {
           log::debug!("DRM event read interrupted, retrying");
           self.dispatch_read_some(dispatcher);
       } else {
           log::error!("Could not read DRM events: {:?}", error);
           if self.poll_op_id.is_none() {
               self.dispatch_poll(dispatcher);
           }
       }
       ```

### Tests
Add unit tests in `src/drm.rs` (in `mod format_table_tests` for `parse_in_formats_blob`, and in `mod drm_event_tests` reusing its existing `flip_event` helper for `DrmReader`):
- `drm::format_table_tests::parse_in_formats_blob_handles_unknown_fourcc_and_preserves_indices`: blob with `[unknown_fourcc, Xrgb8888]` and a modifier bitmask covering bit 0 and bit 1 -> returns `[Xrgb8888]` with that modifier (no panic, index alignment preserved).
- `drm::format_table_tests::parse_in_formats_blob_handles_bit_63_without_overflow_or_loop`: blob with 64 formats (format 63 = `Xrgb8888`) and `formats = 1u64 << 63` -> finishes and attaches the modifier to format 63.
- `drm::format_table_tests::parse_in_formats_blob_rejects_bad_version_and_out_of_bounds_offset`: verifies `version != 1` returns `Err(InvalidData)`, overflowing/out-of-bounds `formats_offset`/`modifiers_offset` returns `Err(InvalidData)`, and out-of-range modifier `offset + index` is ignored safely without panicking.
- `drm::drm_event_tests::drm_reader_clears_corrupt_buffer_and_parses_next_flip`: feeds an invalid event header (`length = 4`), then feeds a valid `FlipComplete` chunk, and verifies the subsequent `DrmAction::FlipComplete` is dispatched.
- `drm::drm_event_tests::drm_reader_stale_generation_read_chunk_preserves_active_read_op_id`: arms a read under generation 2 (`PollReady { generation: 2 }`), delivers a stale `ReadChunk { generation: 1 }`, verifies `read_op_id.is_some()` and a subsequent `PollReady { generation: 2 }` does NOT launch a second concurrent `ReadSome`.
- `drm::drm_event_tests::drm_reader_rearms_poll_on_recoverable_poll_error_and_stops_on_ebadf`: delivers `PollError` with `EIO` (verifies `IoUringAction::Poll` is dispatched), then `PollError` with `EBADF` (verifies no new `Poll` is dispatched); also checks `ReadError` with `EINTR` dispatches `ReadSome`, and `ReadError` with `EIO` when `poll_op_id` is `None` dispatches `Poll`.

### Done when
```bash
cargo fmt -- --check
cargo test --bin tema -- drm::format_table_tests:: drm::drm_event_tests::
```

**Commit:** `Harden KMS property/IN_FORMATS parsing and DrmReader recovery`

---

## Phase M1-P5 — DRM Clock/Depth Guards & Multi-GPU Closing-Snapshot Lifecycle

**Goal:** Switch `drm.rs` to the shared wrapping ms clock, cap DRM recursive surface traversals at `MAX_SURFACE_TREE_DEPTH`, and fix multi-GPU closing-snapshot rendering and removal (`7-#2`).

**Depends on:** `M1-P1` and `M1-P4`.

**Edit:**
- `src/state.rs`
- `src/udev.rs`
- `src/drm.rs`

### Contracts & Steps

1. **Per-DRM closing snapshot release (`src/state.rs`, `src/udev.rs`) (`7-#2`):**
   - In `src/state.rs` (`impl State`): add:
     ```rust
     pub(crate) fn release_closing_snapshots_for_drm(&mut self, drm_id: DrmId) {
         let mut remaining = Vec::with_capacity(self.closing_snapshots.len());
         let mut removed = Vec::new();
         for snapshot in std::mem::take(&mut self.closing_snapshots) {
             if snapshot.drm_id() == drm_id {
                 removed.push(snapshot);
             } else {
                 remaining.push(snapshot);
             }
         }
         self.closing_snapshots = remaining;
         for snapshot in removed {
             release_closing_snapshot(self, snapshot);
         }
     }
     ```
   - In `src/udev.rs`:
     - In `Udev::remove_drm_backend` (`src/udev.rs:637-679`): call `state.release_closing_snapshots_for_drm(drm_id);` right after the `for output_id in state.output_ids_for_backend(backend)` loop (while `state.drm.try_get(drm_id)` is still present so `release_closing_snapshot` binds that backend's GL context).
     - In `UdevAction::FinalizeBackendRemoval { drm_id }` (`src/udev.rs:206-211`): also call `state.release_closing_snapshots_for_drm(drm_id);` defensively right before `let _ = state.drm.remove(drm_id);`.

2. **Filter closing snapshots by `drm_id` (`src/drm.rs`) (`7-#2`):**
   - Update `fn append_closing_snapshots` (`src/drm.rs:10795`) to accept `drm_id: DrmId` as its second parameter (right after `state: &State`) and skip any snapshot where `snapshot.drm_id() != drm_id`:
     ```rust
     if snapshot.drm_id() != drm_id || snapshot.workspace_id() != workspace_id {
         continue;
     }
     ```
   - Update both production call sites in `render_workspace_content` (`src/drm.rs:11563` and `:11598`, which already has `drm_id: DrmId` in scope) to pass `drm_id`, and update the existing test call sites in `drm::closing_capture_tests` (`src/drm.rs:13090` and any other caller of `append_closing_snapshots`).

3. **Unify `drm.rs` wrapping clock (`5-#4`):**
   - Delete `fn monotonic_time_msec()` (`src/drm.rs:9106-9115`) and replace its call sites in `src/drm.rs` with `crate::utils::monotonic_time_msec()`.

4. **Bound recursive surface traversals in `src/drm.rs` (`2-#10`):**
   - Use `crate::wayland_objects::wl_surface::MAX_SURFACE_TREE_DEPTH`.
   - Keep the existing signatures of `collect_lock_surface_snapshots` and `collect_surface_snapshots` as thin entrypoints calling `collect_lock_surface_snapshots_bounded(..., 0)` and `collect_surface_snapshots_bounded(..., 0)` (preserving all existing callers and test signatures).
   - Add `depth: usize` directly to private `peek_surface_tree` (`src/drm.rs:10498`, whose only external caller is `collect_peeked_root` at `:10475, :10494`), calling it with `1` from `collect_peeked_root` (since the root is depth `0`) and `depth + 1` recursively.
   - In `collect_lock_surface_snapshots_bounded`, `collect_surface_snapshots_bounded`, and `peek_surface_tree`:
     ```rust
     if depth > crate::wayland_objects::wl_surface::MAX_SURFACE_TREE_DEPTH {
         log::warn!(
             "truncating surface tree traversal past depth {}",
             crate::wayland_objects::wl_surface::MAX_SURFACE_TREE_DEPTH
         );
         return;
     }
     ```
     and pass `depth + 1` on every recursive call (both subsurface children and popup children).

### Tests
- `state::tests::release_closing_snapshots_for_drm_removes_only_matching_device_and_preserves_order`: inserts 3 closing snapshots (`drm 0`, `drm 1`, `drm 0`), calls `state.release_closing_snapshots_for_drm(DrmId::from(0usize))`, verifies only the `drm 1` snapshot remains.
- `drm::closing_capture_tests::append_closing_snapshots_skips_other_drm_devices`: inserts closing snapshots for `DrmId::from(0usize)` and `DrmId::from(1usize)` on the same workspace, calls `append_closing_snapshots` for `DrmId::from(0usize)`, verifies only device 0's snapshot is emitted.
- `drm::surface_tree_render_tests::collect_surface_snapshots_stops_at_max_surface_tree_depth`: constructs a chain of `MAX_SURFACE_TREE_DEPTH + 5` nested subsurfaces directly in `State` (bypassing protocol checks) and verifies `collect_surface_snapshots` terminates without stack overflow and emits at most `MAX_SURFACE_TREE_DEPTH + 1` snapshots (and also verifies `peek_surface_tree` starting at depth 1 terminates cleanly at the same depth cap).
- `udev::tests::finalize_backend_removal_purges_closing_snapshots_for_removed_drm`: verifies `UdevAction::FinalizeBackendRemoval { drm_id }` drops snapshots owned by `drm_id` while retaining snapshots from another `DrmId`.

### Done when
```bash
cargo fmt -- --check
cargo check --bins
cargo test
```

**Commit:** `Filter and purge closing snapshots per DRM device and bound DRM surface recursion`
