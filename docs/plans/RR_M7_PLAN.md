# M7 Plan — Animation Timing, Pose Fidelity, Lifecycle Polish & Visual Workspace Picking

## Summary

This plan implements **Milestone M7** of `RENDER_REVIEW_DESIGN.md`: synchronous zero-lag interactive move/resize (`Warp`, `7-#1`), floating resize retargeting mid-animation (`7-#6`), bounded animation `speed` (`7-#9`), idle `KickOutput` fast path and pure-translation opacity preservation (`7-#10`), scheduler `target_present` animation sampling (`7-#11`), pruning of off-output/orphaned animations and closing snapshots (`7-#3`), per-output global `Kick` wakeups (`7-#4`), in-flight pose and output-local fractional-scale closing captures (`7-#5`, `2-#11f`), skipping/early-ending invisible closing captures (`7-#13`), offset-preserving interrupted workspace transitions (`7-#7`), non-sliding `fade` workspace style (`7-#8`), and visual-space incoming-workspace pointer picking during workspace transitions (`7-#14`, Option B1 per D7).

## Prerequisites

- Base commit: `render-review` @ `4afdd36` (includes `M1`–`M4b`, `M5a`, `M6a`–`M6b`).
- Dedicated worktree/branch for M7: `/home/sebastien/travaux/tema/.claude/worktrees/rr-m7` on branch `rr-m7` cut from `render-review` (`4afdd36`).

## Read First

- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/RENDER_REVIEW_DESIGN.md` (Section 6, Decision D7, Resolved User Decisions #2, Milestone M7).
- `/home/sebastien/travaux/tema/RENDER_REVIEW/7-animations.md` (`#1`, `#3`–`#11`, `#13`, `#14`) and `/home/sebastien/travaux/tema/RENDER_REVIEW/2-scene-planning.md` (`#11f`).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/visual_animation/window.rs` (lines 470–675, 1000–1200).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/visual_animation/closing.rs` (lines 25–245, 515–590).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/visual_animation/workspace.rs` (lines 45–270).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/animation_config.rs` (lines 110–170, 210–225, 360–490).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/render/visual.rs` (lines 430–465).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/scheduler/frame_clock.rs` (lines 75–120, 340–540) and `src/scheduler/output_scheduler.rs` (lines 40–65, 270–295, 370–510).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/state.rs` (lines 2040–2270, 2620–2695, 3320–3765, 5095–5190, 8400–8540).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/drm.rs` (lines 8605–8620, 8780–8990, 12845–13075, 13260–13430, 14270–14350, 14915–15580, 16000–16520).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/input/pick.rs` (lines 45–210, 1155–1430) and `src/input/grab.rs` (lines 460–520).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/udev.rs` (line 1861).

## What It Is, and What It Is Not

**What works when M7 is done:**
- Interactive move/resize (`WindowGeometryMotion::Warp`) snaps synchronously in `set_goal`, removing the 1-frame cursor lag (`7-#1`).
- Floating windows resized by clients mid-animation retarget smoothly without settling stretched (`7-#6`).
- Animation `speed` is bounded (`<= 100.0` = 10 s) in config validation and duration clamping (`7-#9`).
- `KickOutput` takes an O(windows) allocation-free fast path when nothing is animating or pending, and pure-translation `RectMapping` preserves `opaque`, `opaque_region`, `damage`, and `sample_damage_padding` (`7-#10`).
- Animation sampling uses scheduler-predicted next presentation time (`FrameClock::predict_next_present`), keeping steps vblank-aligned (`7-#11`).
- Off-output / orphaned window animations, closing snapshots, and workspace transitions advance/prune cleanly on `KickOutput` and output detach/removal (`7-#3`), and global `Kick` schedules wakeups per active output that received no damage (`7-#4`).
- Closing snapshots finish as soon as alpha settles at 0, skip capture while locked / when `fadeOut` is 0 / when fully invisible (`7-#13`), capture at the window's in-flight visual pose with `frame_rect`-derived close poses (`7-#5`), and use output-local fractional scaling so captured pixel dimensions match live frames (`2-#11f`).
- Interrupted workspace transitions (`A -> B -> C` and swipe interruptions) preserve the outgoing workspace's visual offset/alpha smoothly without jumping (`7-#7`), and `style = "fade"` crossfades in place with `translation_x == 0` while keeping interactive touchpad swipes sliding (`7-#8`).
- Pointer hit-testing (`logical_pointer_for_surface`/`visual_pointer_for_surface`) and `active_split_handle_zone` translate by `workspace_motion_for_output` for the incoming active workspace while keeping outgoing sliding workspaces non-interactive (`7-#14`, Option B1 per D7).

**What is out of scope:**
- KMS 0-connector startup / multi-CRTC VT restore / `link-status` (M5b, running in parallel in Wave 3).
- SHM texture caching, dma-buf LRU cache, and GPU resource pooling (M8a/b).

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| **D7** | **Option B1** (user-selected): translate pointer hit-testing and split-resize handles by `workspace_motion_for_output` for the incoming workspace during workspace transitions; keep outgoing sliding workspaces non-interactive (`participates_in_input == false` and `!workspace_is_active`). |

## Versions

No new dependencies.

## Phase Dependency Graph

```text
M7-P1 (visual_animation/window.rs, animation_config.rs, render/visual.rs, state.rs, drm.rs:
       Warp zero-lag, floating retarget, bounded speed, idle KickOutput fast path, pure-translation opacity)
   │
   ▼
M7-P2 (scheduler/frame_clock.rs, scheduler/output_scheduler.rs, scene/visibility.rs, state.rs, drm.rs:
       target_present sampling, off-output/orphaned pruning, per-output global Kick wakeups)
   │
   ▼
M7-P3 (visual_animation/closing.rs, drm.rs, state.rs, udev.rs, wayland_objects/wl_surface.rs:
       in-flight pose capture, output-local fractional scaling, invisible closing skip/early-end)
   │
   ▼
M7-P4 (animation_config.rs, config.toml.example, visual_animation/workspace.rs, state.rs,
       input/pick.rs, input/grab.rs, drm.rs:
       offset-preserving interrupted workspace transitions, non-sliding fade, Option B1 pointer picking)
```

All four phases edit `src/state.rs` and `src/drm.rs`, so they run sequentially on branch `rr-m7`.

---

## Phase M7-P1 — Zero-Lag `Warp`, Floating Retargeting, Bounded `speed`, Idle Fast Path & Pure-Translation Opacity

**Goal:** Apply `Warp` synchronously, retarget floating commits mid-animation without stretching, bound animation `speed`, skip full per-window work on idle `KickOutput`, and preserve opacity on pure-translation mappings.

**Edit:**
- `src/visual_animation/window.rs`
- `src/animation_config.rs`
- `src/render/visual.rs`
- `src/state.rs`
- `src/drm.rs`

**Contracts:**

```rust
// src/visual_animation/window.rs — on WindowGeometryAnimation:
pub fn has_pending(self) -> bool {
    self.pending.is_some()
}

/// Synchronize a client-committed floating rect:
/// - If settled away from `committed`, snaps synchronously (`Warp`).
/// - If a goal is still pending (e.g. unstarted `opening_pose`), updates `pending.rect` in place.
/// - If actively animating toward a different goal, retargets smoothly (`Layout`).
/// Returns `true` if the animation state changed.
pub fn retarget_floating_commit(&mut self, committed: RectI) -> bool {
    if committed.width <= 0 || committed.height <= 0 {
        return false;
    }
    if self.settled_away_from(committed) {
        self.set_goal(committed, WindowGeometryMotion::Warp);
        return true;
    }
    if let Some(pending) = self.pending.as_mut() {
        if pending.rect != committed {
            pending.rect = committed;
            return true;
        }
        return false;
    }
    if self.armed && (self.position.active || self.size.active || self.opening_pose) && !self.goal_is(committed) {
        self.set_goal(committed, WindowGeometryMotion::Layout);
        return true;
    }
    false
}
```

```rust
// src/animation_config.rs:
pub const MAX_ANIMATION_SPEED: f64 = 100.0; // 10 seconds (100 * 100ms)
pub const MAX_ANIMATION_DURATION: Duration = Duration::from_secs(10);
```

```rust
// src/render/visual.rs — on RectMapping:
pub fn is_pure_translation(self) -> bool {
    self.logical.width == self.visual.width && self.logical.height == self.visual.height
}

pub fn translation(self) -> (i32, i32) {
    (
        self.visual.x.saturating_sub(self.logical.x),
        self.visual.y.saturating_sub(self.logical.y),
    )
}
```

**Steps:**
1. **`src/visual_animation/window.rs` (`7-#1` & `7-#6`):**
   - In `WindowGeometryAnimation::set_goal` (`src/visual_animation/window.rs:534–551`):
     - Place the `if motion == WindowGeometryMotion::Warp` early return **right after** the `if rect.width <= 0 || rect.height <= 0` guard and the `if self.relocation_pending { ... }` block (`:538–543`), keeping lines `:544–549` intact for `Layout`/`Relocation`:
       ```rust
       if motion == WindowGeometryMotion::Warp {
           let goal = WindowBox::from_rect(rect);
           self.pending = None;
           self.opening_pose = false;
           self.introduced = None;
           self.position.warp(goal.x, goal.y);
           self.size.warp(goal.width, goal.height);
           self.position_class = PositionClass::Layout;
           self.armed = true;
           return;
       }
       ```
   - Add `has_pending` and `retarget_floating_commit`.
2. **`src/animation_config.rs` (`7-#9`):**
   - Add `MAX_ANIMATION_SPEED` (`100.0`) and `MAX_ANIMATION_DURATION` (`Duration::from_secs(10)`).
   - In `resolve_node` (`src/animation_config.rs:455–459`): reject `!speed.is_finite() || speed <= 0.0 || speed > MAX_ANIMATION_SPEED` with `bail!("animations.{}.speed must be greater than 0 and at most {MAX_ANIMATION_SPEED}", node.name())`.
   - In `ResolvedAnimation::duration` (`src/animation_config.rs:137–146`): clamp the returned `Duration` with `.min(MAX_ANIMATION_DURATION)`.
3. **`src/render/visual.rs` & `src/drm.rs` (`7-#10b`):**
   - Add `RectMapping::is_pure_translation` and `RectMapping::translation` in `src/render/visual.rs`.
   - In `push_scene_items_from_snapshots_with` (`src/drm.rs:12249, 12257, 12266, 12272`):
     - Only call `damage.intersect_rect(output_bounds)` and `opaque_region.intersect_rect(output_bounds)` when `content_mapping.is_none()`! (When `content_mapping.is_some()`, `bounds` is still in logical space, which may lie outside `output_bounds` until `scale_scene_items_into_visual_box` moves it onto `output_bounds`.)
     - Pass `content_mapping.map_or(bounds, |m| m.map_rect(bounds))` into `sample_damage_padding_for` (`:12272`) so fractional-scale padding is computed at the visual bounds too.
   - Update `scale_scene_items_into_visual_box` (`src/drm.rs:14328, 14333–14342`) to take `output_bounds: RectI`:
     - If `content.is_pure_translation()`:
       ```rust
       let (dx, dy) = content.translation();
       for item in items {
           item.state.bounds = item.state.bounds.translate(dx, dy);
           item.damage.translate(dx, dy);
           item.damage.intersect_rect(output_bounds);
           item.opaque_region.translate(dx, dy);
           item.opaque_region.intersect_rect(output_bounds);
           if item.opaque {
               item.opaque = !item.opaque_region.is_empty();
           }
           item.scanout_buffer = None;
       }
       ```
       (Preserves `item.opaque`, `item.opaque_region`, `item.damage`, and `item.sample_damage_padding` in visual space clipped to `output_bounds`! Do NOT translate `item.mask` because `place_visual_frame` already positioned it at the visual frame.)
     - Else: keep existing scale path (`map_rect`, `DamageRegion::from_rect(item.state.bounds)` intersected with `output_bounds`, `opaque = false`, `opaque_region.clear()`, `scanout_buffer = None`, `sample_damage_padding.max(1)`).
4. **`src/state.rs` (`7-#6` & `7-#10a`):**
   - In `State::snap_settled_floating_geometry` (`src/state.rs:2664–2691`):
     - Keep guards (`Floating && !fullscreen && !hold_floating_layout`).
     - Compute `let Some(committed) = self.ensure_root_geometry_fresh(root).map(|g| g.layout_rect_global) else { return false; };`.
     - Call `managed.geometry_animation.retarget_floating_commit(committed)` and return its `bool`.
   - In `State::advance_visual_animations_filtered` (`src/state.rs:3551–3600`):
     - Inside the `managed_window_state_mut(window)` block, record `let was_geometry_active = managed.geometry_animation.is_active(); let had_pending = managed.geometry_animation.has_pending();` before `advance_with_introduction`, and return `let check_floating_settled = (was_geometry_active || had_pending) && !geometry_active && managed.mode == ManagedWindowMode::Floating && !managed.fullscreen && !managed.hold_floating_layout;` out of the mutable borrow block.
     - Outside the borrow block, if `check_floating_settled`: call `if let Some(committed) = self.ensure_root_geometry_fresh(surface).map(|g| g.layout_rect_global)` -> re-borrow `managed_window_state_mut(window)` -> if `managed.geometry_animation.settled_away_from(committed)`, call `managed.geometry_animation.set_goal(committed, WindowGeometryMotion::Warp)` and update `after_visual = managed.geometry_animation.visual_rect()` (so a floating window can never settle stretched, and borrows stay disjoint!).
   - Add `State::has_pending_visual_animation_work(&self) -> bool`:
     - Returns `true` if:
       - `!self.closing_snapshots.is_empty()`
       - OR `self.workspace_groups.iter().any(|(_, g)| g.transition.is_some())`
       - OR `self.seats.iter().any(|(_, s)| !s.tiled_resize_snap_windows.is_empty())`
       - OR `self.managed_window_states().any(|(window, managed)| managed.focus_animation.is_active() || managed.lifecycle_animation.is_active() || managed.geometry_animation.is_active() || managed.geometry_animation.has_pending() || self.window_root_surface(window).is_some_and(|surface| managed.focus_animation.current() != self.focus_visual_base(surface)))`.
   - At the start of `State::advance_visual_animations_for_output` (`src/state.rs:3468`):
     - `if !self.has_pending_visual_animation_work() { return VisualAnimationAdvance::default(); }`

**Tests:**
- `src/visual_animation/window.rs`:
  - `warp_applies_synchronously_in_set_goal_without_waiting_for_advance`: verifies `visual_rect()` immediately equals `new_rect`, `has_pending() == false`, and `is_active() == false` right after `set_goal(new_rect, Warp)`.
  - `retarget_floating_commit_updates_pending_opening_and_active_animation_without_stretching`: verifies pending opening goal updates in place (keeping `wants_opening_pose() == true`), active animation retargets to new committed size and settles at the new committed size, and settled-away warps immediately.
- `src/animation_config.rs`:
  - `speed_above_max_is_rejected_and_duration_is_clamped`: verifies `speed = 100.0` succeeds (10 s), `speed = 100.1` / `100000.0` fails config parsing, and `set_duration_msec(..., 1_000_000)` clamps `duration()` to `MAX_ANIMATION_DURATION`.
- `src/drm.rs` (`window_animation_tests`):
  - `pure_translation_visual_box_preserves_opaque_region_and_translates_damage`: verifies `scale_scene_items_into_visual_box` preserves `opaque == true`, translates `opaque_region` and `damage` into `output_bounds` (including when logical bounds started outside `output_bounds`) without expanding to full bounds or bumping `sample_damage_padding`, and still clears `scanout_buffer`.
- `src/state.rs`:
  - `idle_kick_output_fast_path_skips_work_when_nothing_is_animating`: verifies `has_pending_visual_animation_work()` is `false` at rest and flips `true` when focus changes, a geometry goal is queued, or a closing snapshot / transition exists.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema -- visual_animation::window animation_config render::visual window_animation_tests floating_commit state::tests`

**Commit:** `Apply Warp synchronously, retarget floating animations, bound speed, and optimize idle KickOutput and translations`

---

## Phase M7-P2 — Scheduler `target_present` Sampling, Orphaned Animation Pruning & Per-Output Global `Kick` Wakeups

**Goal:** Sample animations at scheduler-predicted presentation time, prune off-output/orphaned animations and closing snapshots on `KickOutput` and output detach/removal, and schedule wakeups per active output on global `Kick`.

**Edit:**
- `src/scheduler/frame_clock.rs`
- `src/scheduler/output_scheduler.rs`
- `src/scene/visibility.rs`
- `src/state.rs`
- `src/drm.rs`

**Contracts:**

```rust
// src/scheduler/frame_clock.rs — on FrameClock:
/// Predict the next presentation timestamp at or after `now`, even when `pending_work` is false
/// (e.g. immediately after `FrameCompleted` when dispatching `KickOutput`).
pub fn predict_next_present(&self, now: Instant) -> Instant

// src/scene/visibility.rs:
pub(crate) fn workspace_participates_in_render(state: &State, workspace_id: WorkspaceId) -> bool {
    workspace_eligible_for_axis(
        state,
        workspace_id,
        WorkspaceParticipationPolicy::Steady,
        ParticipationAxis::Render,
    )
}
```

```rust
// src/drm.rs — update VisualAnimationPumpAction:
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisualAnimationPumpAction {
    Start,
    Kick,
    KickOutput { output_id: OutputId, sample_at: Option<Instant> },
    Stop,
}
```

**Steps:**
1. **`src/scheduler/frame_clock.rs` & `src/scheduler/output_scheduler.rs` (`7-#11`):**
   - Add `pub fn predict_next_present(&self, now: Instant) -> Instant` on `FrameClock`:
     - If `self.next_target_present.filter(|t| *t >= now)` is `Some(t)`, return `t`.
     - If `self.nominal_refresh_millihz > 0`:
       - Compute `interval = refresh_interval(self.nominal_refresh_millihz)` (reusing the existing helper at `src/scheduler/frame_clock.rs:626`).
       - If `self.mode == FrameClockMode::Fixed`, and `let Some(last) = self.last_present`:
         - If `last.present_time >= now`, return `last.present_time + interval`.
         - Else compute `elapsed = now.saturating_duration_since(last.present_time)`, `steps = (elapsed.as_nanos() / interval.as_nanos().max(1)) as u64 + 1`, and return `last.present_time + Duration::from_nanos((steps as u128 * interval.as_nanos()).min(u64::MAX as u128) as u64)`.
       - Else (variable mode or no `last_present`): return `now + interval`.
     - Else: return `now`.
   - Also expose a `pub(crate) fn predict_next_present_from_snapshot(clock: &FrameClockStateSnapshot, now: Instant) -> Instant` using the exact same formula on `clock.target_present`, `clock.mode`, `clock.last_present`, `clock.nominal_refresh_millihz` so `State` can compute predicted presentation times from `state.frame_scheduler`!
   - In `OutputScheduler::on_frame_completed` (`src/scheduler/output_scheduler.rs:498–500`): compute `let sample_at = Some(self.clock.predict_next_present(Instant::now()));` and dispatch `VisualAnimationPumpAction::KickOutput { output_id: self.output_id, sample_at }`.
   - Update any test matching `VisualAnimationPumpAction::KickOutput { output_id }` (grep for `KickOutput` across `src/` first!).
2. **`src/scene/visibility.rs` & `src/state.rs` (`7-#11` & `7-#3`):**
   - Add `pub(crate) fn workspace_participates_in_render(state: &State, workspace_id: WorkspaceId) -> bool` in `src/scene/visibility.rs`.
   - Add `pub(crate) fn predicted_present_for_output(&self, output_id: OutputId, now: Instant) -> Instant` (looks up `self.frame_scheduler.get(&output_id)` -> `predict_next_present_from_snapshot(&snap.clock, now)`, fallback `now`) and `pub(crate) fn predicted_present_for_kick(&self, now: Instant) -> Instant` (uses `self.active_output_id()` -> `predicted_present_for_output`, fallback `now`).
   - Change `advance_visual_animations_filtered`'s snapshot filter predicate `G` (`src/state.rs:3505, 3510`) from `FnMut(RectI) -> bool` to `FnMut(u64) -> bool` (filtering by `snapshot.id()`).
   - In `State::advance_visual_animations_for_output` (`src/state.rs:3468–3500`), precompute all three `BTreeSet`s before calling `advance_visual_animations_filtered` (avoiding borrow conflicts with `&mut self`):
     - `included_surfaces`: include `surface` if `motion_bounds` intersects `output_bounds` **OR** `motion_bounds` is `None` **OR** `self.outputs_intersecting_rect(rect).is_empty()`.
     - `included_snapshots: BTreeSet<u64>`: include `snapshot.id()` if `snapshot.motion_bounds().intersects(output_bounds)` **OR** `self.outputs_intersecting_rect(snapshot.motion_bounds()).is_empty()` **OR** `snapshot.workspace_id().is_some_and(|ws| !crate::scene::visibility::workspace_participates_in_render(self, ws))`.
     - `included_groups`: include `group_id` if `group.outputs.contains(&output_id)` **OR** `group.outputs.iter().all(|id| self.output_bounds(*id).is_none())`.
     - Pass `|snapshot_id| included_snapshots.contains(&snapshot_id)` to `advance_visual_animations_filtered` (and `|_| true` in `advance_visual_animations`).
   - In `State::advance_visual_animations_filtered` (`src/state.rs:3621–3674`):
     - Before mutably iterating `self.closing_snapshots`, precompute `snapshot_render_eligible: Vec<bool>` where each entry is `snapshot.workspace_id().is_none_or(|ws| crate::scene::visibility::workspace_participates_in_render(self, ws))` (avoiding borrowing `self` inside the `iter_mut()` loop!).
     - Zip `self.closing_snapshots.iter_mut()` with `close_poses` and `snapshot_render_eligible`: when `include_snapshot(snapshot.id())` is true and `!render_eligible`, mark it finished immediately (`finished_ids.push(snapshot.id())`, no damage needed since its workspace is not rendered) so invisible snapshots on switched-away/removed workspaces release their GPU textures immediately!
   - Add `State::prune_off_output_closing_snapshots(&mut self, detached_output: Option<OutputId>)`:
     - Drains `self.closing_snapshots`, releasing via `release_closing_snapshot(self, snapshot)` any snapshot where:
       - `self.outputs_intersecting_rect(snapshot.motion_bounds()).into_iter().all(|id| Some(id) == detached_output)` (handles both already-removed outputs AND `detach_output_from_layout` where the leaving `output.enabled` is still `true`!), OR
       - `snapshot.workspace_id().is_some_and(|ws| !crate::scene::visibility::workspace_participates_in_render(self, ws))`.
     - Call `self.prune_off_output_closing_snapshots(Some(output_id))` once at the very end of `State::detach_output` (after the `if self.active_output == Some(output_id)` block, `src/state.rs:5163–5164`; `remove_output` already calls `detach_output` at `:5175`).
3. **`src/drm.rs` (`7-#11` & `7-#4`):**
   - In `VisualAnimationPump::process` (`src/drm.rs:8872–8884`):
     - `Kick`: `let now = Instant::now(); let sample_at = state.predicted_present_for_kick(now); self.advance_and_schedule(state, dispatcher, sample_at);`
     - `KickOutput { output_id, sample_at }`: `let sample_at = sample_at.unwrap_or_else(|| state.predicted_present_for_output(output_id, Instant::now())); self.advance_and_schedule_output(state, dispatcher, sample_at, output_id);`
   - Change `publish_animation_damage` (`src/drm.rs:8939–8972`) to collect every damaged `OutputId` into a `BTreeSet<OutputId>`, dispatch `request_output_frame` once per output in the set, and return that `BTreeSet<OutputId>`.
   - Update `VisualAnimationPump::advance_and_schedule` (`src/drm.rs:8900–8919`):
     ```rust
     let damaged_outputs = publish_animation_damage(state, dispatcher, &result.damaged_rects, None);
     if result.has_active_animations {
         for output_id in active_animation_output_ids(state) {
             if !damaged_outputs.contains(&output_id) {
                 schedule_animation_wakeup(state, dispatcher, output_id);
             }
         }
     }
     ```
   - Update `VisualAnimationPump::advance_and_schedule_output` (`src/drm.rs:8921–8936`):
     ```rust
     let damaged_outputs = publish_animation_damage(state, dispatcher, &result.damaged_rects, Some(output_id));
     if result.has_active_animations && !damaged_outputs.contains(&output_id) {
         schedule_animation_wakeup(state, dispatcher, output_id);
     }
     ```

**Tests:**
- `src/scheduler/frame_clock.rs`:
  - `predict_next_present_advances_fixed_vblank_cadence_and_uses_target_when_present`: verifies `target_present` wins when `>= now`, fixed cadence steps forward cleanly from `last_present` even when `pending_work == false`, and `0 Hz` returns `now`.
- `src/drm.rs` (`window_animation_tests`):
  - `global_kick_schedules_wakeup_on_undamaged_active_output_when_other_output_has_damage`: two outputs A and B; A has an advancing animation producing damage while B starts a zero-progress animation; verifies A gets `RequestFrame(Animation)` and B gets `ScheduleAnimation` (previously B got neither!).
  - `kick_output_prunes_orphaned_off_output_closing_snapshots_and_animations`: an off-output closing snapshot / animation advances and releases on `KickOutput` of a remaining output, and `remove_output` immediately prunes off-output closing snapshots.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema -- scheduler::frame_clock scheduler::output_scheduler window_animation_tests closing_capture_tests state::tests scene::visibility`

**Commit:** `Sample animations at predicted presentation time, prune orphaned animations, and wake active outputs individually`

---

## Phase M7-P3 — In-Flight Pose & Output-Local Fractional Closing Captures + Invisible Snapshot Skip/Early-End

**Goal:** Capture closing snapshots at the window's in-flight visual pose with `frame_rect`-derived close poses, use output-local fractional pixel rounding for closing capture targets, skip capturing locked/zero-fade/invisible windows, and finish snapshots as soon as alpha reaches 0.

**Edit:**
- `src/visual_animation/closing.rs`
- `src/drm.rs`
- `src/state.rs`
- `src/udev.rs`
- `src/wayland_objects/wl_surface.rs`

**Contracts:**

```rust
// src/visual_animation/closing.rs — update RetainedClosingSnapshot::new:
pub(crate) fn new(
    id: u64,
    source: Resolved<WlSurfaceId>,
    window: WindowId,
    workspace_id: Option<WorkspaceId>,
    bounds: RectI,
    frame_rect: RectI,
    blur: Option<FrozenClosingBlur>,
    drm_id: DrmId,
    texture: Rc<dyn Texture>,
    color_description: Rc<crate::color::ImageDescription>,
) -> Self

// New getter on RetainedClosingSnapshot:
pub(crate) fn frame_rect(&self) -> RectI {
    self.animation.frame_rect
}
```

```rust
// src/drm.rs — additions to pub(crate) ClosingCapturePlan (all fields pub):
pub(crate) struct ClosingCapturePlan {
    // ... existing fields ...
    pub bounds: RectI,
    pub frame_rect: RectI,
    pub output_origin: (i32, i32),
    // ...
}

impl ClosingCapturePlan {
    /// Physical capture rect in output-local physical pixels, matching live `scale_scene_items`
    /// edge-based fractional rounding so the captured texture never mismatches by 1px.
    fn capture_pixel_bounds(&self, scale: crate::state::FractionalScale) -> Option<RectI> {
        self.bounds
            .translate(
                self.output_origin.0.saturating_neg(),
                self.output_origin.1.saturating_neg(),
            )
            .scaled(scale)
            .filter(|rect| !rect.is_empty())
    }
}
```

**Steps:**
1. **`src/visual_animation/closing.rs` (`7-#13` & `7-#5`):**
   - Store `frame_rect: RectI` on `ClosingSnapshotAnimation` (passed into `ClosingSnapshotAnimation::start`, `RetainedClosingSnapshot::new`, and `RetainedClosingSnapshot::test_pending` at `:369–391` passing `bounds` as `frame_rect`, and exposed via `RetainedClosingSnapshot::frame_rect()`).
   - In `ClosingSnapshotAnimation::advance` (`src/visual_animation/closing.rs:88–160`):
     - When `self.alpha_settled && self.cached_alpha == 0` (including when `alpha_duration.is_zero()`): immediately call `self.finish(); return true;` (do NOT keep driving `pose_track` for an invisible alpha-0 snapshot!).
   - Update existing tests in `src/visual_animation/closing.rs`:
     - `fade_can_finish_while_the_close_pose_is_still_moving` (`:517`): update to assert that once alpha settles to `0`, the snapshot finishes immediately (`finished == true`, `!is_active()`) instead of lingering invisibly while `pose_track` runs.
     - `zero_fade_snaps_alpha_and_leaves_the_pose_running` (`:559`): update (rename or update assertions) to assert that zero `fade_out` finishes immediately on the first tick (`finished == true`, `alpha() == 0`, `!is_active()`).
   - Update all 10 `RetainedClosingSnapshot::new` call sites (`src/drm.rs:13275, 16004, 16066, 16138, 16211, 16348, 16471, 16509`; `src/state.rs:8406`; `src/udev.rs:1861`) to pass `frame_rect` (in existing synthetic tests, pass `bounds` as `frame_rect`).
2. **`src/drm.rs` (`7-#13`, `7-#5`, `2-#11f`):**
   - In `closing_snapshot_eligible` (`src/drm.rs:12908–12944`):
     - Reject if `state.session_lock.blank().is_some()` (never capture while session is locked).
     - Reject if `state.config.animations.fade_out().duration().is_zero()` (since zero fade-out produces 0 visible frames).
   - In `plan_closing_from_peek` (`src/drm.rs:12977–13071`):
     - Read `let mapping = state.window_render_mapping(surface_id);`.
     - Apply `mapping.frame` to `visual` (remember `place_visual_frame` mutates `&mut RootSurfaceVisualState` in place!):
       ```rust
       let mut visual = state.root_surface_visual_state(surface_id);
       if let (Some(visual), Some(frame)) = (visual.as_mut(), mapping.frame) {
           crate::render::place_visual_frame(visual, frame.logical, frame.visual);
       }
       ```
     - Apply `mapping.content` to `renders`: if `let Some(content) = mapping.content`, map each render's `RectI::new(r.x, r.y, r.width, r.height)` through `content.map_rect(rect)` and update `(r.x, r.y, r.width, r.height)` (retaining only renders with positive width and height; if `renders.is_empty()`, return `None`).
     - Compute `bounds = union_rects(rects)?;` (if `bounds.is_empty()` -> `return None;`).
     - Compute `frame_rect`: `visual.map(|v| v.frame_clip.outer_rect).filter(|r| !r.is_empty()).or_else(|| mapping.frame.map(|f| f.visual).filter(|r| !r.is_empty())).unwrap_or(bounds)`.
     - After computing `content_alpha`, `blur`, and `effects`: if `content_alpha == 0 && blur.as_ref().is_none_or(|b| b.alpha == 0) && effects.iter().all(|e| effect_element_alpha(&e.element) == 0)` (helper checking `EffectElement::{WindowBorder, WindowShadow, DimOverlay, WindowBlurBackdrop, SurfaceBlurBackdrop}` `alpha` field), `return None;` (skip invisible zero-alpha windows!).
     - Compute `output_origin = state.output_bounds(output_id).map(|b| (b.x, b.y)).unwrap_or((bounds.x, bounds.y));`.
     - Store `frame_rect` and `output_origin` on `ClosingCapturePlan` (also update struct literal at `src/drm.rs:16284` in `closing_capture_elements_preserve_surface_color_alpha_mode_and_yuv`).
   - In `realize_closing_capture` (`src/drm.rs:13275`): pass `plan.frame_rect` into `RetainedClosingSnapshot::new(...)`.
   - In `realize_closing_texture` (`src/drm.rs:13298`): compute `let phys_capture = plan.capture_pixel_bounds(scale)?;` and pass `(phys_capture.width, phys_capture.height)` to `capture_transparent`.
   - In `closing_capture_elements` (`src/drm.rs:13325–13423`):
     - Compute `let Some(phys_capture) = plan.capture_pixel_bounds(scale) else { return Vec::new(); };`
     - Compute `let local_offset_x = plan.bounds.x.saturating_sub(plan.output_origin.0);` and `let local_offset_y = plan.bounds.y.saturating_sub(plan.output_origin.1);`.
     - For effects (`push_effect`): `translate_effect_element(&mut element, local_offset_x, local_offset_y); scale_effect_element(&mut element, scale); translate_effect_element(&mut element, phys_capture.x.saturating_neg(), phys_capture.y.saturating_neg());`.
     - For surfaces: `let output_local = logical.translate(local_offset_x, local_offset_y); let Some(scaled) = output_local.scaled(scale) else { continue; }; let bounds = scaled.translate(phys_capture.x.saturating_neg(), phys_capture.y.saturating_neg());`.
     - For `root_clip`: translate `window_clip.clip().outer_rect` by `(-plan.output_origin.0, -plan.output_origin.1)`, `.scaled(scale)?`, then translate its `outer_rect` by `(-phys_capture.x, -phys_capture.y)`, then `localize_clip(clip, bounds)`.
3. **`src/state.rs` (`7-#5` `frame_rect`-derived close pose):**
   - In `State::advance_visual_animations_filtered` (`src/state.rs:3621–3632`):
     ```rust
     let close_poses = self
         .closing_snapshots
         .iter()
         .map(|snapshot| {
             let output = snapshot
                 .workspace_id()
                 .and_then(|workspace_id| self.workspace_output_id(workspace_id))
                 .and_then(|output_id| self.output_bounds(output_id));
             let frame = snapshot.frame_rect();
             let target_frame = lifecycle_pose(close_style, frame, output);
             if target_frame == frame {
                 None
             } else {
                 Some(crate::render::visual::map_layout_rect(frame, target_frame, snapshot.bounds()))
             }
         })
         .collect::<Vec<_>>();
     ```
4. **`src/wayland_objects/wl_surface.rs` (`map_closing_candidate` test helper at `:7222–7266`):**
   - `state_for_tests()` leaves `FadeIn` enabled (173 ms), so `map_closing_candidate`'s initial commit starts `lifecycle_animation` at `Opening { progress: 0 }` (`content_alpha == 0`). At the end of `map_closing_candidate` (before returning `surface_object_id`), settle the newly mapped window's opening fade so the 7 existing close-capture tests exercise a visible mapped window:
     ```rust
     let root_surface = root(state, surface_object_id);
     if let Some(managed) = state.managed_window_mut(root_surface) {
         managed.lifecycle_animation.settle_idle();
     }
     ```
     *(Meanwhile, the new `drm.rs` test `plan_closing_from_peek_uses_in_flight_pose_and_skips_invisible_alpha` explicitly tests that a zero-alpha opening window is skipped.)*

**Tests:**
- `src/visual_animation/closing.rs`: updated `fade_can_finish_while_the_close_pose_is_still_moving` and `zero_fade_snaps_alpha_and_leaves_the_pose_running`.
- `src/drm.rs` (`closing_capture_tests`):
  - `closing_snapshot_eligible_skips_locked_session_and_zero_fade_out`: verifies `closing_snapshot_eligible` returns `false` while `session_lock.blank().is_some()` and when `fade_out` duration is 0.
  - `plan_closing_from_peek_uses_in_flight_pose_and_skips_invisible_alpha`: verifies a window mid-move/mid-popin is planned at its animated `visual_rect` (and records posed `frame_rect`), while a zero-alpha opening window returns `None`.
  - `closing_capture_pixel_bounds_matches_output_local_fractional_scaling`: at scale `1.5` (v120 = 180) and `bounds = (1, 0, 3, 3)` on output origin `(0, 0)`, verifies `capture_pixel_bounds` produces `width = 4` (matching `bounds.scaled(1.5)`) rather than `capture_pixel_size`'s `5`, and `closing_capture_elements` aligns surface bounds inside `(0, 0, 4, 5)`.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema -- visual_animation::closing closing_capture_tests window_animation_tests udev::tests release_closing_snapshots_for_drm wayland_objects::wl_surface::tests`

**Commit:** `Capture closing snapshots at in-flight pose with output-local fractional scaling and skip invisible snapshots`

---

## Phase M7-P4 — Interrupted Workspace Transitions, Non-Sliding `fade` Style & Option B1 Visual-Space Pointer Picking

**Goal:** Preserve outgoing workspace visual offsets across interrupted transitions and swipes, stop `style = "fade"` from sliding horizontally, and implement Option B1 visual-space incoming-workspace pointer picking (with outgoing sliding workspaces kept non-interactive).

**Edit:**
- `src/animation_config.rs`
- `config.toml.example`
- `src/visual_animation/workspace.rs`
- `src/state.rs`
- `src/input/pick.rs`
- `src/input/grab.rs`
- `src/drm.rs`

**Contracts:**

```rust
// src/animation_config.rs — on ResolvedAnimation and AnimationsConfig:
pub fn slides(self) -> bool {
    !matches!(self.style, AnimationStyle::Fade)
}

// On AnimationsConfig (updates Workspaces, WorkspacesIn, WorkspacesOut together):
pub fn set_workspace_style(&mut self, style: AnimationStyle) {
    for node in
        [AnimationNode::Workspaces, AnimationNode::WorkspacesIn, AnimationNode::WorkspacesOut]
    {
        self.nodes
            .get_mut(&node)
            .expect("workspace animation")
            .style = style;
    }
}
```

```rust
// src/visual_animation/workspace.rs — fields & methods on WorkspaceGroupTransition:
#[derive(Clone, Copy, Debug)]
pub struct WorkspaceGroupTransition {
    from: WorkspaceId,
    to: WorkspaceId,
    direction: WorkspaceTransitionDirection,
    outgoing: UnitValue,
    incoming: UnitValue,
    from_offset_at_zero: f64,
    from_offset_at_one: f64,
    from_alpha_at_zero: f64,
    from_alpha_at_one: f64,
    from_swipe: bool,
    outgoing_track: RetargetableTrack,
    incoming_track: RetargetableTrack,
    outgoing_duration: Duration,
    incoming_duration: Duration,
    goal: UnitValue,
    phase: TransitionPhase,
}

fn direction_sign(direction: WorkspaceTransitionDirection) -> f64 {
    match direction {
        WorkspaceTransitionDirection::Next => 1.0,
        WorkspaceTransitionDirection::Previous => -1.0,
    }
}

impl WorkspaceGroupTransition {
    pub fn from_swipe(self) -> bool {
        self.from_swipe
    }

    pub fn interrupted(
        from: WorkspaceId,
        to: WorkspaceId,
        direction: WorkspaceTransitionDirection,
        from_start_offset: f64,
        from_start_alpha: UnitValue,
    ) -> Self {
        let mut transition = Self::pending(from, to, direction);
        transition.from_offset_at_zero = from_start_offset.clamp(-1.0, 1.0);
        transition.from_alpha_at_zero = from_start_alpha.as_f64();
        transition
    }

    pub fn tracking_interrupted(
        from: WorkspaceId,
        to: WorkspaceId,
        direction: WorkspaceTransitionDirection,
        from_start_offset: f64,
        from_start_alpha: UnitValue,
    ) -> Self {
        let mut transition =
            Self::interrupted(from, to, direction, from_start_offset, from_start_alpha);
        transition.from_swipe = true;
        transition.phase = TransitionPhase::Tracking;
        transition
    }

    /// Current signed normalized horizontal offset in `[-1.0, 1.0]` and alpha in `[0.0, 1.0]`.
    pub fn normalized_offset_and_alpha(self, workspace_id: WorkspaceId) -> (f64, UnitValue) {
        if workspace_id == self.from {
            let t = self.outgoing.as_f64();
            let offset = (self.from_offset_at_zero
                + (self.from_offset_at_one - self.from_offset_at_zero) * t)
                .clamp(-1.0, 1.0);
            let alpha = UnitValue::saturating_from_f64(
                self.from_alpha_at_zero + (self.from_alpha_at_one - self.from_alpha_at_zero) * t,
            );
            (offset, alpha)
        } else if workspace_id == self.to {
            let sign = direction_sign(self.direction);
            let offset = (sign * (1.0 - self.incoming.as_f64())).clamp(-1.0, 1.0);
            (offset, self.incoming)
        } else {
            (0.0, UnitValue::ONE)
        }
    }
}
```

In `WorkspaceGroupTransition::pending` set `from_swipe: false`; in `WorkspaceGroupTransition::tracking` set `from_swipe: true` (and preserve `from_swipe` across `request_goal` so releasing a touchpad swipe under default `style = "fade"` settles smoothly horizontally instead of snapping to `0`!).

In `WorkspaceGroupTransition::request_goal(&mut self, goal: UnitValue) -> bool`:
- When `goal == UnitValue::ZERO` and `(self.from_offset_at_zero != 0.0 || self.from_alpha_at_zero != 1.0)`:
  - Capture `(cur_offset, cur_alpha) = self.normalized_offset_and_alpha(self.from)`.
  - Re-anchor `self.from_offset_at_zero = 0.0; self.from_offset_at_one = cur_offset; self.from_alpha_at_zero = 1.0; self.from_alpha_at_one = cur_alpha.as_f64();` and set `self.outgoing = UnitValue::ONE; self.outgoing_track = RetargetableTrack::settled(UnitValue::ONE);` so reversing back to `from` starts at `(cur_offset, cur_alpha)` (ZERO jump!) and settles cleanly at `(0.0, 1.0)`.
- Symmetrically, when `goal == UnitValue::ONE`: let `sign = direction_sign(self.direction);` and if `(self.from_offset_at_one != -sign || self.from_alpha_at_one != 0.0)`:
  - Capture `(cur_offset, cur_alpha) = self.normalized_offset_and_alpha(self.from)`.
  - Re-anchor `self.from_offset_at_zero = cur_offset; self.from_offset_at_one = -sign; self.from_alpha_at_zero = cur_alpha.as_f64(); self.from_alpha_at_one = 0.0;` and set `self.outgoing = UnitValue::ZERO; self.outgoing_track = RetargetableTrack::settled(UnitValue::ZERO);` so double reversals (`B -> C -> B -> C`) also start continuously at `(cur_offset, cur_alpha)` and finish cleanly off-screen at `(-sign, 0.0)`!
- In `motion_for(self, workspace_id, output_width)`:
  - For `self.from`: `(offset, alpha) = self.normalized_offset_and_alpha(self.from);` -> `translation_x = (offset * f64::from(width)).round() as i32`, `alpha = alpha.lerp_u8(0, u8::MAX)`.
  - For `self.to`: keep existing `sign * (1 - self.incoming).scale_i32(width)` and `self.incoming.lerp_u8(0, u8::MAX)`.

**Steps:**
1. **`src/animation_config.rs` & `config.toml.example` (`7-#8`):**
   - Add `ResolvedAnimation::slides(self) -> bool` and `AnimationsConfig::set_workspace_style(&mut self, style: AnimationStyle)`.
   - Update `config.toml.example` lines `167–185` comment so it accurately documents `fade` (crossfade in place, no horizontal slide), `slide` (horizontal slide without fading), and `slidefade` (horizontal slide + fade).
2. **`src/visual_animation/workspace.rs` (`7-#7`):**
   - Add `from_offset_at_zero`, `from_offset_at_one`, `from_alpha_at_zero`, `from_alpha_at_one`, and `from_swipe` to `WorkspaceGroupTransition` (defaults `0.0`, `-sign`, `1.0`, `0.0`, `false` in `pending`; `from_swipe = true` in `tracking` and `tracking_interrupted`).
   - Add `from_swipe`, `interrupted`, `tracking_interrupted`, and `normalized_offset_and_alpha`.
   - Update `request_goal` (both `ZERO` and symmetric `ONE` zero-jump re-anchoring branches) and `motion_for`.
3. **`src/state.rs` (`7-#7`, `7-#8`, `7-#14`):**
   - In `State::workspace_motion_for_output` (`src/state.rs:2180–2223`):
     - Compute `side_anim` (`workspace_out` vs `workspace_in` depending on `from_workspace` and `showing_incoming`).
     - If `!side_anim.fades()`: `motion.alpha = u8::MAX;`.
     - If `!side_anim.slides() && !transition.from_swipe()`: `motion.translation_x = 0;`.
   - In `State::sync_workspace_transition` (`src/state.rs:2231–2264`):
     - When an existing `transition` does NOT involve both `(previous, next)`:
       - Extract `(mut start_offset, mut start_alpha) = transition.normalized_offset_and_alpha(previous);`.
       - Respect `previous`'s prior style (`showing_incoming` -> `side_anim`): if `!side_anim.slides() && !transition.from_swipe()`, `start_offset = 0.0`; if `!side_anim.fades()`, `start_alpha = UnitValue::ONE`.
       - Create `WorkspaceGroupTransition::interrupted(previous, next, direction, start_offset, start_alpha)`.
   - In `State::begin_workspace_swipe` (`src/state.rs:2044–2084`):
     - Before replacing `group.transition`, if `let Some(existing) = group.transition`: compute `(start_offset, start_alpha)` for `from` (respecting prior style as above, using `!existing.from_swipe()`) and construct `WorkspaceGroupTransition::tracking_interrupted(from, to, direction, start_offset, start_alpha)` instead of discarding the running transition!
   - Add `pub(crate) fn workspace_translation_x_for_root(&self, root: Resolved<WlSurfaceId>, reference_point: Option<(f64, f64)>) -> i32`:
     - Using `let Some(...) = ... else { return 0; };` (or an internal `Option<i32>` helper `.unwrap_or(0)`):
     - Look up `workspace_id = self.root_surface_workspace(root)` and `group_id = self.workspaces.try_get(workspace_id).and_then(|w| w.group)`.
     - Pick `output_id`: `reference_point.and_then(|(x, y)| self.output_at_point(x.round() as i32, y.round() as i32)).filter(|id| self.workspace_group_for_output(*id) == Some(group_id)).or_else(|| self.workspace_output_id(workspace_id))`.
     - Return `self.workspace_motion_for_output(output_id, Some(workspace_id)).translation_x`.
   - Update `State::logical_pointer_for_surface` (`src/state.rs:3426–3439`):
     - Compute `let tx = self.workspace_translation_x_for_root(root, Some(pointer));`
     - `let workspace_local = (pointer.0 - f64::from(tx), pointer.1);`
     - Return `self.window_render_mapping(root).content.map_or(workspace_local, |content| content.unmap_point(workspace_local))`.
   - Update `State::visual_pointer_for_surface` (`src/state.rs:3442–3455`):
     - `let mapped = self.window_render_mapping(root).content.map_or(logical_pointer, |content| content.map_point(logical_pointer));`
     - Compute `let tx = self.workspace_translation_x_for_root(root, Some(mapped));`
     - Return `(mapped.0 + f64::from(tx), mapped.1)`.
4. **`src/input/pick.rs` & `src/input/grab.rs` (`7-#14` Option B1):**
   - In `src/input/pick.rs` (`scene_pick_at_excluding`, lines `50–63`):
     - Gate the render fallback on active workspace so outgoing sliding workspaces stay non-interactive (`participates_in_input == false` and `!workspace_is_active`), while keeping neighbor-output spillover clickable for active workspaces:
       ```rust
       entry.participates_in_input
           || (entry.participates_in_render
               && state.root_surface_is_mapped(entry.root_surface)
               && state
                   .root_surface_workspace(entry.root_surface)
                   .is_none_or(|ws| state.workspace_is_active(ws)))
       ```
   - In `src/input/pick.rs` (`active_split_handle_zone`, lines `144–160`):
     - Compute `let tx = state.workspace_motion_for_output(output_id, Some(workspace)).translation_x;`
     - Pass `(pointer_pos.0 - f64::from(tx), pointer_pos.1)` to `crate::tiling::split_handles_at`.
   - In `src/input/grab.rs` (`anchored_grab_target`, lines `463–508`):
     - Compute `let tx = state.workspace_translation_x_for_root(target.root_surface, Some(pointer));` and shadow `let pointer = (pointer.0 - f64::from(tx), pointer.1);` **before** `let logical_point = frame.unmap_point(pointer);` (`src/input/grab.rs:483`) so BOTH `frame.unmap_point(pointer)` and `(pointer.0 - logical_point.0)` operate in workspace-local coordinates without adding a `+tx` jump!
5. **Update the 5 existing `src/drm.rs` tests affected by `7-#7` and `7-#8`:**
   - `shared_progress_uses_each_output_width_and_pauses_without_presentation` (`:15341`): call `state.config.animations.set_workspace_style(AnimationStyle::SlideFade)` (updating `Workspaces`, `WorkspacesIn`, `WorkspacesOut`!) so it continues testing horizontal slide widths.
   - `workspace_sides_follow_their_own_clocks_and_styles` (`:15454`): explicitly configure `AnimationNode::WorkspacesOut` as `AnimationStyle::SlideFade` (and add assertion that `Fade` yields `translation_x == 0` with `alpha < 255`!).
   - `closing_snapshots_follow_their_workspace_under_incoming_content` (`:16050`) and `closing_pose_is_translated_with_the_workspace_and_then_released` (`:16120`): call `state.config.animations.set_workspace_style(AnimationStyle::SlideFade)` so workspace translation is active.
   - `workspace_switch_reverses_restarts_and_settles_on_zero_duration` (`:15220–15272`): call `state.config.animations.set_workspace_style(AnimationStyle::SlideFade)` and update the `third` assertion to verify `restarted.from_workspace() == second`, `restarted.to_workspace() == third`, and that `second`'s visual offset starts continuously from its prior offset rather than jumping to `0` (also verify `src/input/gesture.rs:1459` `swipe_during_a_running_slide_snaps_and_tracks` stays green!).

**Tests:**
- `src/visual_animation/workspace.rs`:
  - `interrupted_transition_preserves_outgoing_offset_and_reverses_without_jump`: verifies `A -> B` at 50% (`+0.5`) interrupted by `B -> C` starts `B` at `+0.5` (`alpha = 0.5`), smoothly advances toward `-1.0`, reversing `B -> C -> B` returns `B` smoothly to `0.0` (`alpha = 1.0`) without any discontinuity, and double-reversing back `B -> C` starts smoothly from `B`'s current pose and settles at `(-1.0, 0.0)`.
- `src/drm.rs` (`window_animation_tests`):
  - `workspace_fade_style_crossfades_without_horizontal_slide`: with default `AnimationStyle::Fade`, verifies `translation_x == 0` for both outgoing and incoming workspaces while `alpha` crossfades, a touchpad swipe (`from_swipe() == true`) still slides smoothly both while tracking and while settling after finger release, and `AnimationStyle::SlideFade` still slides and fades.
- `src/input/pick.rs`:
  - `workspace_transition_picks_incoming_workspace_at_visual_offset_and_ignores_outgoing`: during an active `SlideFade` transition `A -> B` at ~50% offset, verifies:
    - Pointer over `B`'s translated visual position hits `B`'s window with exact surface-local coordinates (`logical_pointer_for_surface` round-trips with `visual_pointer_for_surface`).
    - Pointer over `A`'s outgoing visual position does NOT hit `A`'s window (Option B1).
    - `active_split_handle_zone` hits `B`'s split handle at its visually translated position, not its untranslated logical position.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- visual_animation::workspace animation_config input::pick input::grab input::gesture window_animation_tests closing_capture_tests scene::visibility`

**Commit:** `Preserve offset on interrupted workspace transitions, keep fade non-sliding, and pick incoming workspace visually`
