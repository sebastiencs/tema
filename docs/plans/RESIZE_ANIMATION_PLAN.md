# Resize animation snap: implementation plan

Plan for removing the lag that tema's window animation adds to interactive
resize. Do it one phase at a time, one commit per phase. It is written for
someone who has not seen the investigation.

- **Tiled resize:** while a tiled border is dragged, the resized windows snap
  to their new tile instead of animating toward it.
- **Floating resize:** when a floating window commits a new size, its drawn
  rectangle snaps to that size instead of staying at the old one.
- **Floating left/top edges (optional):** the opposite edge stays put while
  the client catches up.

## Where to work

- Repository: `/home/sebastien/travaux/tema` (the main checkout), branch `wip`.
- Start from commit `e615a7d` ("End the toplevel borrow without dropping a
  reference."). Commit each phase directly on `wip`. Do not push.
- The tree has untracked files (`.cursor/`, `.cursor2/`, `*_PLAN.md`,
  `NOTES.txt`, `rustc-ice-*.txt`, …). Leave them alone and never
  `git add -A`; add only the files you changed.
- Line numbers below are from `e615a7d`. They drift as phases land; search for
  the function names instead of trusting the numbers.
- End every commit message with:
  `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`
- The repo uses `rtk`, which rewrites some commands. If `grep` output looks
  mangled, use `rtk proxy grep …`.

## Background

### How tema draws a window's rectangle

Every managed window has a `geometry_animation: WindowGeometryAnimation`
(`src/state.rs:596`, type in `src/visual_animation/window.rs`). It holds:

- a **goal**: the logical rectangle the window should end up at, set by
  `set_goal(rect, motion)` (`window.rs:521`), and
- a **current** rectangle, which the renderer uses: `visual_rect()`
  (`window.rs:555`). It returns the current rectangle whenever the animation
  is armed, even after the animation has settled.

`set_goal` only records a `pending` goal. The goal is applied in
`advance_with_introduction` (`window.rs:572`), called each frame from
`State::advance_visual_animations…` (`state.rs` ≈2600). `apply_goal`
(`window.rs:602`) does one of two things:

- `WindowGeometryMotion::Warp`, or not yet armed: jump straight to the goal.
- `Layout` / `Relocation`: `retarget` both axes, which **restarts** a timed
  track from the current rectangle (`AxisAnimation::retarget`, ≈424).

The usual way to set the goal is
`State::sync_window_geometry_goal(window, motion)` (`state.rs:2197`). It reads
the window's committed geometry (`layout_rect_global`) and passes it to
`set_goal`. It also handles `hold_floating_layout`: a floating window waiting
for its buffer to reach a remembered size. A `Warp` clears that wait; other
motions keep the remembered rectangle as the goal.

In the renderer (`src/drm.rs` ≈8761-8785), `logical_layout` is the committed
`layout_rect_global` and `visual_layout` is `visual_rect()`. If they differ,
`place_visual_frame` scales the window's content into the visual rectangle,
and direct scanout is turned off for it.

`layout_rect_global` means different things by mode (`src/root_geometry.rs`
≈404-442):

- **Tiled:** the tile's frame rectangle from the layout allocation. It changes
  as soon as the layout changes, before the client has resized.
- **Floating:** derived from the committed buffer and the root position. The
  size only changes when the client commits a buffer of the new size.

### The user's config

`~/.config/tema/config.toml` sets `[animations.windows]` to `speed = 4.79`
(479 ms) with `easeOutQuint`. Do not change the config; the fix must work with
it.

### Problem 1: tiled resize animates every step

`State::resize_tiled_window_from_state` (`state.rs:3477`) calls
`self.relayout_dirty_workspaces()` when the split changed. That is
`relayout_dirty_workspaces_with_motion(state, WindowGeometryMotion::Layout)`
(`tiling.rs:1331`), which ends by calling
`sync_window_geometry_goal(window, Layout)` for every window of the workspace
(`tiling.rs` ≈1419-1424).

The pointer moves every few ms, so every step restarts a 479 ms easeOutQuint
from wherever the tile is drawn. The drawn tile never catches up; it trails
the real tile by about 110 ms (roughly 400 px at the drag speed in the user's
logs). That is the largest remaining resize lag, larger than the 33-50 ms the
client itself takes.

The doc comment on `WindowGeometryMotion` (`window.rs:241-246`) already says
"Pointer motion snaps both axes". Floating move uses `Warp`
(`grab.rs:189`, `place_grabbed_root` ≈846). Hyprland does the same: during a
tiled or floating mouse resize it calls `warpPositionSize()` on the window
(`~/github/Hyprland/src/layout/supplementary/DragController.cpp` ≈400-476).
jay has no window animations.

Only the pointer grab calls `State::resize_tiled_window_from_state`
(`grab.rs:232`; the other hits in `tiling.rs` are the layout's own method and
tests). Keyboard resizes use a different path and must keep animating.

### Problem 2: floating resize leaves the drawn size stale

The floating `Resize` arm of the pointer grab (`grab.rs:147-222`) moves the
root and calls `sync_window_geometry_goal(window, Warp)` (`grab.rs:189`) on
each motion. That snaps to the committed geometry at that moment, which still
has the **old** size: the new size only exists once the client commits.

Nothing on the commit path updates the goal. `wl_surface` commit
(`src/wayland_objects/wl_surface.rs` ≈2560-2725) marks the root geometry dirty
(`mark_root_geometry_dirty_for_surface`, ≈2636) but never calls
`sync_window_geometry_goal` for a plain size change. So:

- After a commit, logical and visual rectangles differ, and the renderer
  stretches the new buffer into the old rectangle until the next pointer
  motion.
- When the pointer pauses or stops, the throttled configure goes out when the
  client commits, not on a motion (see `FlushDeferredResizeConfigure`). The
  last size usually lands after the last motion, so the window stays
  stretched.
- On release (`settle_pointer_interactive_grab`, `grab.rs:268`) there is no
  relayout for a floating window, so it can stay stretched indefinitely.
- The next relayout of that workspace syncs floating windows too, with
  `Layout` (`tiling.rs` ≈1419), and animates from the stale size over 479 ms.

The same gap affects a floating window that resizes itself (no grab).

### Problem 3: left/top edges jitter (optional)

For left or top edges, the motion handler moves the root right away
(`grab.rs:174-186`), before the client has resized. For a frame, the old width
sits at the new position, so the opposite (right or bottom) edge jumps. This
predates the recent work.

## Decisions already taken

- Snap only the windows a tiled resize step actually resizes: the two subtrees
  `TiledLayout::resize_affected_windows` returns (`tiling.rs:675`). Other
  windows keep any animation they are running.
- The release of a tiled resize keeps today's behaviour: it dispatches
  `WorkspaceStateChanged`, which relayouts with `Layout`. Since the goals
  already match, that does not restart anything.
- A settled floating window whose committed size no longer matches its goal
  snaps to it, whether or not a grab is active. That covers the final commit
  after release and client-initiated resizes. A window that is mid-animation,
  waiting on `hold_floating_layout`, or about to play its opening animation is
  left alone.

## Phase 0: baseline

1. `cd /home/sebastien/travaux/tema && git status && git log --oneline -1`.
   Confirm branch `wip` at `e615a7d` (or later, if earlier phases of this plan
   already landed).
2. `cargo build` and `cargo test`. Note any tests that already fail so you do
   not blame them on your changes.
3. `cargo clippy --all-targets` if the repo is clippy-clean today; keep it that
   way.

No commit.

## Phase 1: snap the resized tiles on each tiled resize step

**Goal:** while a tiled border is dragged, the windows whose tiles change jump
to their new rectangle instead of animating.

### Change

In `State::resize_tiled_window_from_state` (`src/state.rs` ≈3477), when
`changed` is true:

1. Keep the existing `self.relayout_dirty_workspaces()` call. It still lays
   out the workspace, positions roots and sets `Layout` goals for every window.
2. Then collect the affected windows:
   `workspace.layout.resize_affected_windows(window, resize_state)`, looked up
   again through `self.workspaces.try_get(workspace_id)` (the earlier mutable
   borrow has ended). It returns `Option<BTreeSet<WindowId>>`; treat `None` as
   empty.
3. For each affected window call
   `self.sync_window_geometry_goal(w, WindowGeometryMotion::Warp)`.

Why this works: `set_goal` overwrites the `pending` goal, so the `Warp`
replaces the `Layout` goal step 1 just recorded, before the next frame applies
it. `apply_goal` then jumps instead of retargeting.

Notes:

- Do the snap here, not in `grab.rs`. This method is only called by the
  pointer grab, and keeping it next to the relayout keeps the two in step.
  Update the method's doc comment to say that the resized windows snap because
  this path follows the pointer, as Hyprland's `warpPositionSize()` does.
- Do not change `relayout_dirty_workspaces` itself or the
  `WindowGeometryMotion` enum.
- `WindowGeometryMotion` may need importing in `state.rs`; it is already used
  there (`state.rs` ≈2208), so check the existing `use`.

### What the user should see afterwards

The tile frames and borders follow the pointer at once. The client content
fills the new size 2-3 frames later. Because the logical and visual
rectangles now match, the renderer no longer stretches the content and direct
scanout can stay on. That is the expected result, and how jay and Hyprland
behave.

### Tests

Add a test in the `tiling.rs` test module, next to
`repeated_resize_step_is_reported_once` (≈3163) and
`layout_changes_sample_a_visual_box_and_keep_the_logical_goal`. Reuse their
helpers (`state_for_tests`, `live_toplevel`, `test_tiled_resize_state` or
`State::begin_tiled_window_resize`). Make sure the animation config used by
the test has a non-zero `windows` duration (check how the existing animation
test arms it).

1. Two tiled windows side by side, both settled (advance animations once).
2. Begin a tiled resize on the left one and call
   `state.resize_tiled_window_from_state(left, resize_state, 40, 0)`.
3. `state.advance_visual_animations(now)`.
4. For both windows assert `geometry_animation.visual_rect()` equals
   `committed_root_geometry(root).layout_rect_global`, and
   `geometry_animation.is_active()` is false.

If it is cheap with the helpers, add a third window outside the resized
container, start a `Layout` animation on it first, and assert it is still
active after the step. Skip this if building that layout takes more than a few
lines.

Run `cargo test` and `cargo clippy --all-targets`.

### Commit

`Snap the resized tiles to the pointer during a tiled resize.`

## Phase 2: helper for a settled goal that no longer matches

**Goal:** a small, tested predicate for the floating fix in phase 3.

### Change

In `src/visual_animation/window.rs`, add to `impl WindowGeometryAnimation`:

```rust
/// The animation is at rest at a goal other than `committed`.
///
/// False while unarmed, while a goal is pending, while either axis is
/// running, or while the opening pose is still to be played.
pub fn settled_away_from(self, committed: RectI) -> bool
```

It returns true only when all of these hold:

- `self.armed`
- `self.pending.is_none()`
- `!self.position.active && !self.size.active`
- `!self.opening_pose`
- `!self.goal_is(committed)`

### Tests

In the `window.rs` test module, next to the existing `set_goal` tests
(≈940-1170), cover:

- unarmed → false;
- warped to `rect(0, 0, 10, 10)` and advanced, `committed` equal → false;
- same, `committed` `rect(0, 0, 12, 10)` → true;
- after a `Layout` goal change that is still running → false;
- with a pending goal (`set_goal` without `advance`) → false.

### Commit

`Add a check for a settled window geometry goal that no longer matches.`

## Phase 3: snap a settled floating window to its committed size

**Goal:** when a floating window commits a new size and its animation is at
rest, the drawn rectangle follows on the same frame.

### Change

1. In `src/state.rs`, near `sync_window_geometry_goal`, add:

   ```rust
   /// Snap a settled floating window to its committed geometry.
   ///
   /// A floating window's size comes from its buffer, so nothing else
   /// updates the goal when the client commits a new size: during an
   /// interactive resize, after it, or when the client resizes itself.
   /// Returns true when the goal changed.
   pub(crate) fn snap_settled_floating_geometry(&mut self, root: Resolved<WlSurfaceId>) -> bool
   ```

   Steps:
   - `window = self.window_for_root(root)?`, then `managed_window_state(window)`.
   - Return false unless `managed.mode == ManagedWindowMode::Floating`,
     `!managed.fullscreen` and `!managed.hold_floating_layout`.
   - `committed = self.ensure_root_geometry_fresh(root)?.layout_rect_global`
     (the same call `sync_window_geometry_goal` uses).
   - Return false unless
     `managed.geometry_animation.settled_away_from(committed)`.
   - Call `self.sync_window_geometry_goal(window, WindowGeometryMotion::Warp)`
     and return true.

   Leave `hold_floating_layout` windows alone: a `Warp` would end their wait
   for the remembered size early.

2. In the `wl_surface` commit path (`src/wayland_objects/wl_surface.rs`),
   right after the block that calls `mark_root_geometry_dirty_for_surface`
   (≈2634-2638), and only when `changed` is true, call
   `state.snap_settled_floating_geometry(resolved_surface)` inside
   `client.with_ungrabbed(this, state, …)`, as the neighbouring code does.
   `window_for_root` returns `None` for non-root surfaces, so subsurface
   commits do nothing.

3. Make sure the new goal reaches the screen on that frame. The goal is only
   applied when animations are advanced. Find where the render path calls
   `advance_visual_animations…` (start from `drm.rs` and the visual animation
   pump, `kick_visual_animation_pump`), and confirm it runs before the frame
   that draws this commit. If it only runs while an animation is active, call
   `kick_visual_animation_pump(dispatcher)` when the helper returns true, as
   the first-map code does (≈2678). Damage is handled already:
   `advance_visual_animations…` damages the before and after rectangles when
   `visual_rect` changes.

### Tests

If the `wl_surface.rs` tests can drive a floating toplevel commit with a new
buffer size (look at the test near ≈5426 that advances animations), add one:

1. A floating window, settled.
2. Commit a buffer of a different size.
3. Advance animations and assert `visual_rect()` equals the committed
   `layout_rect_global` and nothing is animating.

Also assert that a window with `hold_floating_layout = true` keeps its goal.
If driving a real commit is not practical, test `snap_settled_floating_geometry`
directly from a `state.rs` or `tiling.rs` test: change the committed geometry
the same way the existing floating test does (`set_root_surface_floating`,
`set_root_position`, `mark_root_geometry_dirty`), then call the helper.

Run `cargo test` and `cargo clippy --all-targets`.

### Commit

`Snap a settled floating window to the size it commits.`

## Phase 4 (optional): keep the opposite edge fixed on left/top resize

Do this phase only if the user confirms they want it. It changes how a
floating window is positioned during a left or top resize.

**Goal:** dragging a floating window's left or top edge moves that edge only.
The right or bottom edge stays put on every frame, including frames where the
client has not yet resized.

### Design

The position is applied when the client commits the matching size, not on the
pointer motion.

1. Add to `ManagedWindowState` (`state.rs` ≈593):

   ```rust
   /// Fixed edges of a floating resize, in root-position space, kept until
   /// the client commits the final size.
   pub resize_anchor: Option<ResizeAnchor>,
   ```

   with `ResizeAnchor { edges: u32, right: i32, bottom: i32 }`, where
   `right = initial_geometry.root_pos.0 + initial_geometry.resize_size.0` and
   `bottom = initial_geometry.root_pos.1 + initial_geometry.resize_size.1`.
   These are the same units the motion handler uses today
   (`x = root_pos.0 + (resize_size.0 - width)`). Initialise it to `None`
   everywhere `ManagedWindowState` is built (`state.rs` ≈1416,
   `xdg_session_manager_v1.rs` ≈379, `pointer_lock.rs` ≈511, and any test
   constructors).

2. When the floating `Resize` grab starts (where
   `ActiveGrabState::Resize { .. }` is first built), set `resize_anchor` if
   `edges & (4 | 1) != 0`.

3. In the `Resize` arm of the motion handler (`grab.rs:147-222`), stop
   changing the root position. Keep the size computation, the throttled
   configure and the `Warp` sync.

4. On commit, before the phase 3 snap, add
   `State::apply_resize_anchor(root)`:
   - read `resize_anchor`; return if `None`;
   - compute the committed `resize_size` the way
     `project_window_target_geometry` does (`root_geometry.rs` ≈163:
     `content_rect_global()` width and height);
   - new `x = right - width` if `edges & 4`, new `y = bottom - height` if
     `edges & 1`; otherwise keep the current coordinate;
   - if it differs, `set_root_position`, `mark_root_geometry_dirty`, and
     dispatch `RefreshSurfaceTreeOutputs { root }` as `place_grabbed_root`
     does (`grab.rs` ≈832).

   The phase 3 snap then sees both the new size and the new position, and
   warps to them in one step.

5. Clear `resize_anchor`:
   - on a commit where the window has no active `Resize` grab and its
     `XdgSurface` has no resize configure in flight or deferred
     (`resize_throttle.is_none() && !deferred_resize_configure`; add a small
     accessor on `XdgSurface` if needed). This is the commit of the final
     configure sent at release;
   - when a move grab or a new resize grab starts on the window;
   - when the window becomes tiled or fullscreen;
   - on grab cancel (`abort_pointer_interactive_grab`), after restoring the
     original geometry.

6. Check that `interactive_damage_rect` and the old and new bounds damage in
   the motion handler still make sense now that the motion handler no longer
   moves the root. The commit path damages the surface already; make sure the
   area the window left (on a shrink) is damaged too, using
   `request_outputs_for_rects` with the old and new bounds as the motion
   handler does.

### Tests

A state-level test that starts a left-edge resize, commits a narrower
geometry, and checks that `root_pos.0 + resize_size.0` is unchanged. Another
one checking the anchor is cleared after the final commit.

### Commit

`Keep the opposite edge fixed during a floating left or top resize.`

## Phase 5: verification

1. `cargo test` and `cargo clippy --all-targets` pass.
2. Ask the user to run a release build with their config and try:
   - dragging a tiled border between two Alacritty windows, fast and slow:
     the border tracks the pointer with no rubber-band lag, and the content
     catches up within 2-3 frames;
   - dragging a floating window's right or bottom edge, then stopping without
     releasing: the window is not stretched once it settles, and nothing
     animates after release;
   - (with phase 4) dragging the left and top edges: the right and bottom
     edges stay still;
   - opening a window, toggling a window between tiled and floating, and
     moving a window between workspaces: those still animate as before.
3. Report the results to the user. Do not commit anything in this phase.
