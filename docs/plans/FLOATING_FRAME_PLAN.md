# Floating windows positioned by their frame — implementation plan

## Goal

Today a floating window's position is its root `wl_surface` origin
(`WlSurface::root_position()`), and the window frame
(`CommittedRootGeometry::layout_rect_global`) is derived from it:
frame = root + client window-geometry offset − decoration insets. When a
floating client moves its window geometry inside its buffer, the frame moves.

Observed bug: GTK4 maps a dialog with its client-side shadow
(`set_window_geometry(20, 20, 320, 160)` in a 360×200 buffer). tema centers
that frame. The next commit drops the shadow (`set_window_geometry(0, 0, 320,
160)`, 320×160 buffer), the root stays, so the frame jumps 20 px up-left. The
jump becomes visible on the first commit after the opening animation settles
(usually the first hover redraw).

After this plan, a floating xdg window stores its **frame origin**
(`ManagedWindowState::floating_frame_origin`) and the root surface origin is
**derived** from it on every geometry build, the way tiled windows already
derive theirs from the tile. A commit that only moves the window geometry
inside the buffer leaves the frame where it is. This is how jay and Hyprland
work:

- jay `~/github/jay/src/ifs/wl_surface/xdg_surface.rs:350`
  `update_surface_position`: surface position = desired extents position −
  effective geometry position, recomputed from `update_effective_geometry`
  (`:633`) on every commit that changes the geometry.
- Hyprland `~/github/Hyprland/src/render/Renderer.cpp:3554`: the surface is
  drawn at the window position − `backend().geometry().box.pos()`.

## Rules for the implementer

- Do the phases **in order**, one commit per phase. After each phase
  `cargo build` has no new warnings and `cargo test` passes. Known failures in
  this environment that are not yours: the 10 `x11::gen::xml::tests` (no
  `/usr/share/xcb` in the toolbox) and, sometimes, one timing-dependent
  `xwayland::xwm::selection_tests` test. Any other failure must be fixed or
  reported.
- Every design choice is made below. If the plan is wrong against the code (a
  function moved, a type differs, the described code is not near the hinted
  line), **stop and report** instead of improvising.
- Line numbers are hints taken at commit `b0db80d` (without the uncommitted
  patch that phase 1 removes); search for the named symbol.
- Run `cargo fmt` before each commit (a pre-commit hook runs
  `cargo fmt -- --check`; never use `--no-verify`). Stage only the files the
  phase changed, by name, never `git add -A` / `git add .`: the tree has
  unrelated untracked files (`*_PLAN.md`, `NOTES.txt`, `.cursor/`, an emacs
  backup in `src/`). Commit with `git commit -F <file>` using the exact message
  of the phase's **Commit** block. No attribution lines.
- Implement this plan **before** `COMMIT_QUEUE_PLAN.md`: both edit the
  `wl_surface` commit tail. If `src/wayland_objects/wl_surface/commit_queue.rs`
  already exists, stop and report.

## Decisions (settled, do not revisit)

- **What is stored.** `ManagedWindowState::floating_frame_origin:
  Option<(i32, i32)>`: the global origin of the outer frame
  (`layout_rect_global.x`, `.y`) of a floating, non-fullscreen xdg window.
  The frame size still comes from the committed window geometry plus the
  decoration insets.
- **Derived root.** In `build_committed_root_geometry`, when there is no layout
  allocation (not tiled, not fullscreen) and the window is floating, not
  fullscreen, has `floating_frame_origin = Some(o)` and an effective window
  geometry `wg`:
  - insets `i` = `decoration_insets` (zero when
    `compositor_decorations_enabled(fullscreen)` is false);
  - content rect = `(o.0 + i.left, o.1 + i.top, wg.width, wg.height)`;
  - `layout_rect_global` = `(o.0, o.1, wg.width + i.left + i.right,
    wg.height + i.top + i.bottom)`;
  - `root_pos` = `(content.x − wg.x, content.y − wg.y)`.
  The `root_pos` override of `GeometryBuildOverrides` is ignored in this
  branch: every caller passes the surface's current root, which is exactly the
  value being replaced.
- **Who is frame-positioned.** Only windows whose root surface has an xdg role
  (`WlSurface::xdg_surface().is_some()`). X11 windows keep surface-origin
  positioning: the X window manager (`src/xwayland/xwm/window.rs` `place`,
  `:1358`, and the centering at `:810`) sets their root position from X
  geometry, and an X window has no window-geometry offset, so it cannot hit
  this bug.
- **When the origin is set (adoption).** Lazily: the first time
  `State::sync_floating_root_position` runs for a mapped, frame-positioned
  window whose origin is `None`, it stores the frame origin of the geometry
  built from the current root. Nothing moves at adoption. It runs in the
  `wl_surface` commit tail and in the relayout pass.
- **When the origin is cleared (`None`).** When the window leaves floating
  (`set_window_floating(window, false)`, `retile_window_after_drag`), when it
  enters floating for a tiled drag (`float_window_for_drag`), and when it
  enters fullscreen (`set_window_fullscreen(window, true)`). The next commit
  adopts a new origin. Leaving fullscreen or tiling with a remembered floating
  state sets the origin from `RememberedFloatingState::layout_rect`.
- **Moving a floating window.** Every production writer of a floating root
  position goes through two new `State` methods:
  `set_root_surface_position(root, root_pos)` and
  `translate_root_surface(root, dx, dy)`. For a frame-positioned window with an
  origin they move the origin and derive the root; otherwise they move the root
  as today. `place_grabbed_root` keeps its signature (root position), so its
  callers (move grab, tiled-drag preview, toplevel drag, dialog centering) do
  not change. The tiled-drag pickup also goes through
  `set_root_surface_position`: `float_window_for_drag` relayouts, and from
  phase 4 on that relayout already adopts an origin at the tile frame.
- **Move grab mid-drag offset change (accepted).** `move_grabbed_root` keeps
  computing `initial_root_pos + pointer delta`. If the client changes its
  window-geometry offset during a move, the frame shifts by that change on the
  next motion. Not fixed here.
- **Subsurface commits (accepted).** A commit on a subsurface of a floating
  window does not re-derive the root in the commit tail (the tail runs for the
  committed surface, and `managed_window` is `None` for a subsurface). The root
  is re-derived by the next root commit or relayout. Tiled windows have the
  same gap today.
- **Decoration insets change while floating** (border size config change, SSD ↔
  CSD switch): the frame origin stays, the content shifts by the inset delta.
- **Left/top interactive resize anchor** moves to frame space in its own phase
  (phase 5): the anchor stores the frame's right/bottom edges and the frame is
  moved so those edges stay put.
- **Uncommitted patch.** The commit-time correction currently in the working
  tree (`State::keep_floating_frame_origin`,
  `State::fresh_cached_root_geometry`, and their call in the commit tail) is
  removed in phase 1. Its test stays, ignored until phase 4 makes it pass.

## What already exists (reuse, do not rebuild)

- `src/root_geometry.rs`: `CommittedRootGeometry` (`:39`, fields
  `layout_rect_global`, `root_pos`, `surface_bounds_local`,
  `logical_window_local`, `decoration_mode`, `decoration_insets`,
  `tiled_edges`, `fullscreen`), `content_rect_global()` (`:72`),
  `GeometryBuildOverrides` (`:281`, derives `Default`),
  `build_committed_root_geometry` (`:432`; the floating branch is the `else`
  at `:498-516`), `compositor_decorations_enabled` (`:627`),
  `inflate_rect_with_insets` (`:701`).
- `src/state.rs`: `ManagedWindowState` (`:593`), `fresh_managed_window`
  (`:1470`), `managed_window` / `managed_window_mut` by root (`:1401`,
  `:1405`), `ResizeAnchor` (`:624`), `note_floating_resize_anchor` (`:2387`),
  `apply_resize_anchor` (`:2419`), `sync_anchored_root_position` (`:2515`, the
  tiled equivalent of what phase 4 adds), `mark_root_geometry_dirty` (`:2557`),
  `ensure_root_geometry_fresh` (`:2579`), `set_window_floating` (`:3740`),
  `float_window_for_drag` (`:3823`), `retile_window_after_drag` (`:3861`),
  `set_window_fullscreen` (`:3881`), `move_workspace_to_group_output`
  (`:4042`), `restore_root_surface_floating_state` (`:4124`).
- `src/input/grab.rs`: `anchored_grab_target` (`:442`, raw
  `set_root_position` at `:469`), the tiled-drag pickup (raw
  `set_root_position` at `:687`), `move_grabbed_root` (`:797`),
  `place_grabbed_root` (`:820`, raw `set_root_position` at `:830`),
  `start_interactive_resize` (`:880`).
- `src/wayland_objects/wl_surface.rs` commit tail: `if changed {` (`:3067`) and
  `let moved = state.apply_resize_anchor(resolved_surface) ||
  state.sync_anchored_root_position(resolved_surface);` (`:3090`).
- `src/tiling.rs` relayout: the loop that marks non-tiled, non-fullscreen roots
  dirty (`state.mark_root_geometry_dirty(*surface);`, `:1534`).
- Indexmap rule: `Resolved::try_ref` on a **grabbed** object panics
  (`src/indexmap.rs:351`). Check `self.objects.is_grabbed(root.object_id())`
  first wherever the root may be grabbed.
- Test fixtures: `state.rs` tests use `state_for_tests`, `root(&state,
  object_id)` (alias of `test_support::resolved_wl_surface`),
  `WlSurface::test_map(buffer, x, y, w, h)`, `register_root_surface`,
  `crate::test_support::insert_window(&mut state, root) -> WindowId` (see
  `remembered_floating_state_uses_root_pos_and_configure_size`, `:6825`).
  `src/wayland_objects/xdg_dialog_v1.rs` tests have `MapFixture` (a real xdg
  toplevel with an output, a parent and the commit path: `setup`,
  `set_parent`, `make_dialog`, `initial_configure_size`, `map_child`,
  `refresh_geometry`, `child_geometry`, `root_pos`).

---

## Phase 1 — Remove the commit-time correction, keep its test ignored

**Goal:** the working tree is back to `b0db80d` except for the acceptance test,
which is added with `#[ignore]`.

1. `src/state.rs`: delete the whole method `keep_floating_frame_origin` (with
   its doc comment, just before `clear_resize_anchor_if_idle`) and the whole
   method `fresh_cached_root_geometry` (with its doc comment, just before
   `refresh_root_geometry_for_closing`).
2. `src/wayland_objects/wl_surface.rs`:
   - delete the block that starts with the comment
     `// Root geometry before this commit, for \`keep_floating_frame_origin\`.`
     (the comment lines and the `let geometry_before_commit = …;` statement);
   - in the commit tail, restore
     ```rust
     let moved = state.apply_resize_anchor(resolved_surface)
         || state.sync_anchored_root_position(resolved_surface);
     ```
     (remove the `|| state.keep_floating_frame_origin(…)` operand).
3. Check: `git diff b0db80d -- src/state.rs src/wayland_objects/wl_surface.rs`
   is empty.
4. `src/wayland_objects/xdg_dialog_v1.rs`: keep the test
   `dropping_the_csd_shadow_after_map_keeps_the_dialog_frame_in_place`
   unchanged, and add above `fn`, below `#[test]`:
   `#[ignore = "passes once floating windows are frame-positioned"]`.

**Done when:** build and tests pass; `git diff b0db80d --stat` lists only
`src/wayland_objects/xdg_dialog_v1.rs`.

**Commit** (stage only this phase's files by name; message exactly):
```
Add an ignored test for dialogs that drop their CSD shadow

GTK maps a dialog with its client-side shadow in the window geometry and
drops it on the next commit. tema then moves the dialog frame by the
shadow width. The test replays that sequence and stays ignored until
floating windows are positioned by their frame.
```

---

## Phase 2 — Frame origin field and derived root in the geometry builder

**Goal:** the field exists, the builder derives the root from it, and the field
is cleared on every transition listed in Decisions. Nothing sets it yet: **no
behavior change**.

### 2a. Field (`src/state.rs`)

In `ManagedWindowState`, after `resize_anchor`:
```rust
    /// Global origin of the outer frame of a floating xdg window.
    ///
    /// The root surface origin is derived from it on every geometry build, so a
    /// commit that only moves the client's window geometry inside its buffer
    /// keeps the frame in place. `None` until the window has been mapped while
    /// floating, and cleared when it leaves floating or becomes fullscreen.
    /// X11 windows never set it.
    pub floating_frame_origin: Option<(i32, i32)>,
```
In `fresh_managed_window`, after `resize_anchor: None,`:
`floating_frame_origin: None,`.

Add the same `floating_frame_origin: None,` line to the two other
`ManagedWindowState { … }` literals: `src/wayland_objects/xdg_session_manager_v1.rs`
(`:380`) and `src/input/pointer_lock.rs` (`:512`). If the compiler reports
another one, do the same and list the file in the report.

### 2b. Clearing (`src/state.rs`)

- `set_window_floating`: in the existing `if !floating { managed.resize_anchor
  = None; }` block, add `managed.floating_frame_origin = None;`.
- `float_window_for_drag`: after `managed.tiled_content_basis = None;` add
  `managed.floating_frame_origin = None;`.
- `retile_window_after_drag`: after `managed.tiled_content_basis = None;` add
  `managed.floating_frame_origin = None;`.
- `set_window_fullscreen`, `if fullscreen` branch: after
  `managed.resize_anchor = None;` add `managed.floating_frame_origin = None;`.

### 2c. Builder (`src/root_geometry.rs` `build_committed_root_geometry`)

Replace the `else { … }` branch of the
`let (layout_rect_global, logical_window_rect_global, computed_root_pos,
tiled_edges) = if let Some(allocation) = layout_allocation { … } else { … };`
expression by:
```rust
        } else if let Some((origin, window_geometry)) =
            floating_frame_origin(state, surface_id).zip(effective_window_geometry)
        {
            // A floating xdg window is positioned by its frame. The root is derived,
            // so a window-geometry offset change does not move the frame.
            let insets = if compositor_decorations_enabled(fullscreen) {
                decoration_insets
            } else {
                DecorationInsets::default()
            };
            let content_rect_global = RectI {
                x: origin.0.saturating_add(insets.left.max(0)),
                y: origin.1.saturating_add(insets.top.max(0)),
                width: window_geometry.width,
                height: window_geometry.height,
            };
            let layout_rect_global =
                inflate_rect_with_insets(content_rect_global, insets);
            let computed_root_pos = (
                content_rect_global.x.saturating_sub(window_geometry.x),
                content_rect_global.y.saturating_sub(window_geometry.y),
            );
            (layout_rect_global, content_rect_global, computed_root_pos, 0)
        } else {
            // … the existing else body, unchanged …
        };
```
and add, next to `compositor_decorations_enabled`:
```rust
/// Frame origin of a floating, non-fullscreen managed window, when it has one.
fn floating_frame_origin(state: &State, surface_id: Resolved<WlSurfaceId>) -> Option<(i32, i32)> {
    let managed = state.managed_window(surface_id)?;
    (managed.mode == crate::state::ManagedWindowMode::Floating && !managed.fullscreen)
        .then_some(managed.floating_frame_origin)
        .flatten()
}
```
`RectI` (`src/region.rs:4`) has public `x, y, width, height` fields, and
`inflate_rect_with_insets` (`src/root_geometry.rs:701`) returns `RectI`.

`logical_window_local` is computed after this expression from
`effective_window_geometry` and stays unchanged.

### 2d. Tests (`src/state.rs` `mod tests`)

Set up like `remembered_floating_state_uses_root_pos_and_configure_size`:
`state_for_tests()`, one output `test_output_with_crtc_name(backend, 1, 0, 0,
1280, 720)`, a `WlSurface` (`WlSurfaceId::from(19u32)`, client 10, version 6)
mapped with `test_map(ObjectId::from(1usize), 0, 0, 120, 100)`,
`register_root_surface`, `crate::test_support::insert_window`, mode set to
`ManagedWindowMode::Floating`. Build with
`crate::root_geometry::build_committed_root_geometry(&state, root_surface,
root_surface.try_ref(&state).unwrap(), None, overrides)` where `overrides =
GeometryBuildOverrides { explicit_window_geometry: Some(RectI { x: 20, y: 20,
width: 80, height: 60 }), decoration_insets: Some(DecorationInsets { top: 3,
right: 2, bottom: 3, left: 2 }), ..Default::default() }`.

1. `a_floating_frame_origin_places_the_frame_and_derives_the_root`: with
   `floating_frame_origin = Some((300, 200))`: `layout_rect_global ==
   RectI { x: 300, y: 200, width: 84, height: 66 }`, `root_pos == (282, 183)`,
   `logical_window_local == Some(RectI { x: 20, y: 20, width: 80, height: 60 })`.
2. `the_frame_origin_survives_a_window_geometry_offset_change`: same origin,
   build once with the overrides above, once with
   `explicit_window_geometry: Some(RectI { x: 0, y: 0, width: 80, height: 60 })`:
   both `layout_rect_global` are equal; the second `root_pos == (302, 203)`.
3. `without_a_frame_origin_the_root_position_is_kept`: origin `None`:
   `root_pos` equals the surface's `root_position()`.
4. `leaving_floating_clears_the_frame_origin`: origin `Some((1, 2))`,
   `state.set_window_floating(window, false)`: the field is `None`.

**Done when:** build and tests pass, no new warnings.

**Commit** (stage only this phase's files by name; message exactly):
```
Derive a floating window's root position from a stored frame origin

ManagedWindowState gains floating_frame_origin. When it is set, the root
geometry builder places the frame there and derives the root surface
origin from the client's window geometry and the decoration insets. It is
cleared when the window leaves floating or goes fullscreen. Nothing sets
it yet, so behavior is unchanged.
```

---

## Phase 3 — Route floating moves through State position helpers

**Goal:** every production writer of a managed window's root position goes
through two helpers that understand the frame origin. Nothing sets the origin
yet, so the helpers take their "move the root" path: **no behavior change**.

### 3a. Helpers (`src/state.rs`, `impl State`, next to `apply_resize_anchor`)

```rust
    /// Floating, non-fullscreen window with an xdg role: positioned by
    /// `floating_frame_origin`. X11 windows keep root-origin positioning.
    /// False while the root is grabbed.
    pub(crate) fn is_frame_positioned_root(&self, root: Resolved<WlSurfaceId>) -> bool {
        if self.objects.is_grabbed(root.object_id()) {
            return false;
        }
        let floating = self.managed_window(root).is_some_and(|managed| {
            managed.mode == ManagedWindowMode::Floating && !managed.fullscreen
        });
        floating && root.try_ref(self).is_some_and(|surface| surface.xdg_surface().is_some())
    }

    /// Store a frame origin and move the root surface to the derived origin.
    fn apply_floating_frame_origin(
        &mut self,
        root: Resolved<WlSurfaceId>,
        origin: (i32, i32),
    ) -> bool {
        let Some(managed) = self.managed_window_mut(root) else {
            return false;
        };
        managed.floating_frame_origin = Some(origin);
        self.mark_root_geometry_dirty(root);
        let Some(geometry) = self.ensure_root_geometry_fresh(root) else {
            return false;
        };
        let Some(mut surface) = root.try_grab(self) else {
            return false;
        };
        surface.set_root_position(geometry.root_pos.0, geometry.root_pos.1);
        drop(surface);
        self.mark_root_geometry_dirty(root);
        true
    }

    /// Put `root`'s surface origin at `root_pos`. A frame-positioned window with
    /// a frame origin moves that origin by the same amount, measured against
    /// its current derived root. Returns false when the root is grabbed.
    pub(crate) fn set_root_surface_position(
        &mut self,
        root: Resolved<WlSurfaceId>,
        root_pos: (i32, i32),
    ) -> bool {
        if self.is_frame_positioned_root(root) {
            let origin = self
                .managed_window(root)
                .and_then(|managed| managed.floating_frame_origin);
            if let (Some(_), Some(geometry)) = (origin, self.ensure_root_geometry_fresh(root)) {
                let frame = geometry.layout_rect_global;
                let new_origin = (
                    root_pos.0 + frame.x - geometry.root_pos.0,
                    root_pos.1 + frame.y - geometry.root_pos.1,
                );
                return self.apply_floating_frame_origin(root, new_origin);
            }
        }
        let Some(mut surface) = root.try_grab(self) else {
            return false;
        };
        surface.set_root_position(root_pos.0, root_pos.1);
        drop(surface);
        self.mark_root_geometry_dirty(root);
        true
    }

    /// Move `root` by `(dx, dy)`: its frame origin when it has one, its surface
    /// origin otherwise. Returns false when the root is grabbed.
    pub(crate) fn translate_root_surface(
        &mut self,
        root: Resolved<WlSurfaceId>,
        dx: i32,
        dy: i32,
    ) -> bool {
        if self.is_frame_positioned_root(root) {
            if let Some(origin) = self
                .managed_window(root)
                .and_then(|managed| managed.floating_frame_origin)
            {
                return self.apply_floating_frame_origin(root, (origin.0 + dx, origin.1 + dy));
            }
        }
        let Some(mut surface) = root.try_grab(self) else {
            return false;
        };
        let (x, y) = surface.root_position();
        surface.set_root_position(x + dx, y + dy);
        drop(surface);
        self.mark_root_geometry_dirty(root);
        true
    }
```

### 3b. Writers

1. `src/input/grab.rs` `place_grabbed_root`: replace
   ```rust
   let Some(mut surface) = root_surface.try_grab(state) else {
       return false;
   };
   surface.set_root_position(root_pos.0, root_pos.1);
   drop(surface);
   note_root_position(state, dispatcher, root_surface);
   state.mark_root_geometry_dirty(root_surface);
   ```
   by
   ```rust
   if !state.set_root_surface_position(root_surface, root_pos) {
       return false;
   }
   note_root_position(state, dispatcher, root_surface);
   ```
   The rest of the function is unchanged.
2. `src/input/grab.rs` `anchored_grab_target`: replace the block
   ```rust
   let Some(mut surface) = target.root_surface.try_grab(state) else {
       return target;
   };
   let position = surface.root_position();
   surface.set_root_position(position.0 + dx, position.1 + dy);
   drop(surface);
   note_root_position(state, dispatcher, target.root_surface);
   state.mark_root_geometry_dirty(target.root_surface);
   ```
   by
   ```rust
   if !state.translate_root_surface(target.root_surface, dx, dy) {
       return target;
   }
   note_root_position(state, dispatcher, target.root_surface);
   ```
   The `target.geometry.*` adjustments after it stay.
3. The tiled-drag pickup in `src/input/grab.rs` (`tiled_drag_pickup`, right
   after `float_window_for_drag`, `:682-690`): replace
   ```rust
   let Some(mut surface) = root_surface.try_grab(state) else {
       tiled_drag_settle(state, dispatcher, *session, origin, TiledDragEnd::Cancel);
       session.picked_up = false;
       return Err(());
   };
   surface.set_root_position(root_pos.0, root_pos.1);
   drop(surface);
   note_root_position(state, dispatcher, root_surface);
   state.mark_root_geometry_dirty(root_surface);
   ```
   by
   ```rust
   if !state.set_root_surface_position(root_surface, root_pos) {
       tiled_drag_settle(state, dispatcher, *session, origin, TiledDragEnd::Cancel);
       session.picked_up = false;
       return Err(());
   }
   note_root_position(state, dispatcher, root_surface);
   ```
   The lines after it (the `sync_window_geometry_goal` comment and call) stay.
4. `src/state.rs` `move_workspace_to_group_output`: replace
   ```rust
   let Some(mut wl_surface) = surface.try_grab(self) else {
       continue;
   };
   let (x, y) = wl_surface.root_position();
   wl_surface.set_root_position(x + dx, y + dy);
   drop(wl_surface);
   self.mark_root_geometry_dirty(surface);
   ```
   by `self.translate_root_surface(surface, dx, dy);`.
5. `src/state.rs` `apply_resize_anchor`: replace
   ```rust
   let Some(mut surface) = root.try_grab(self) else {
       return false;
   };
   surface.set_root_position(x, y);
   drop(surface);
   self.mark_root_geometry_dirty(root);
   true
   ```
   by `self.set_root_surface_position(root, (x, y))`.
6. `src/state.rs` `restore_root_surface_floating_state`: replace
   ```rust
   let Some(mut wl_surface) = surface.try_grab(self) else {
       return false;
   };
   wl_surface.set_root_position(remembered_state.root_pos.0, remembered_state.root_pos.1);
   drop(wl_surface);
   self.mark_root_geometry_dirty(surface);
   ```
   by
   ```rust
   if !self.set_root_surface_position(surface, remembered_state.root_pos) {
       return false;
   }
   ```
7. Not changed: `src/xwayland/xwm/window.rs` (X11), `src/tiling.rs:1524`
   (tiled), `src/wayland_objects/zwlr_layer_surface_v1.rs` (layer surfaces),
   and every `set_root_position` inside `#[cfg(test)]` code.

### 3c. Tests (`src/state.rs` `mod tests`)

Fixture as in 2d (no xdg role).
1. `translating_a_root_without_a_frame_origin_moves_the_surface`:
   `test_map(…, 0, 0, 120, 100)`, root at `(10, 20)` (`set_root_position`),
   `translate_root_surface(root, 5, -3)` → `true`, root `(15, 17)`.
2. `a_surface_without_an_xdg_role_is_not_frame_positioned`: floating, origin
   `Some((0, 0))`: `is_frame_positioned_root` is false and
   `set_root_surface_position(root, (40, 50))` puts the surface at `(40, 50)`.

**Done when:** build and tests pass, no new warnings; `rg -n
"set_root_position" src/input/grab.rs` finds nothing outside `#[cfg(test)]`
code.

**Commit** (stage only this phase's files by name; message exactly):
```
Move floating windows through State position helpers

set_root_surface_position and translate_root_surface move a window's
frame origin when it has one and its root surface otherwise. The move
grab, the tiled-drag pickup, workspace moves, the resize anchor and the
floating restore use them. No window has a frame origin yet, so
behavior is unchanged.
```

---

## Phase 4 — Adopt the frame origin and keep the root in sync

**Goal:** floating xdg windows get a frame origin when mapped, and their root
follows it. This is the behavior change that fixes the dialog.

### 4a. `src/state.rs`, next to `sync_anchored_root_position`

```rust
    /// Keep a frame-positioned window's root surface at its derived origin.
    ///
    /// The first call for a mapped window without a frame origin adopts the
    /// frame of the geometry built from the current root, so nothing moves.
    /// Returns true when the root surface moved.
    pub(crate) fn sync_floating_root_position(&mut self, root: Resolved<WlSurfaceId>) -> bool {
        if !self.is_frame_positioned_root(root) {
            return false;
        }
        let mapped = root
            .try_ref(self)
            .is_some_and(|surface| surface.logical_size().is_some());
        if !mapped {
            return false;
        }
        let Some(geometry) = self.ensure_root_geometry_fresh(root) else {
            return false;
        };
        if geometry.logical_window_local.is_none() {
            return false;
        }
        let Some(managed) = self.managed_window_mut(root) else {
            return false;
        };
        if managed.floating_frame_origin.is_none() {
            managed.floating_frame_origin =
                Some((geometry.layout_rect_global.x, geometry.layout_rect_global.y));
            self.mark_root_geometry_dirty(root);
            return false;
        }
        let Some(mut surface) = root.try_grab(self) else {
            return false;
        };
        if surface.root_position() == geometry.root_pos {
            return false;
        }
        surface.set_root_position(geometry.root_pos.0, geometry.root_pos.1);
        drop(surface);
        self.mark_root_geometry_dirty(root);
        true
    }
```

### 4b. Commit tail (`src/wayland_objects/wl_surface.rs`)

1. `this` (the surface) is grabbed at this point, so do not read it. Replace
   the tail block's `if changed {` (`:3067`) by
   ```rust
   // A commit that only changes the window geometry still has to re-derive a
   // floating window's root from its frame origin.
   let floating_frame = state
       .managed_window(resolved_surface)
       .is_some_and(|managed| managed.floating_frame_origin.is_some());
   if changed || floating_frame {
   ```
   (`managed_window` does not touch the grabbed surface.)
2. In that block, `let anchored = state.is_tiled_root_surface(resolved_surface)
   && !state.root_surface_is_fullscreen(resolved_surface);` becomes
   ```rust
   let anchored = (state.is_tiled_root_surface(resolved_surface)
       && !state.root_surface_is_fullscreen(resolved_surface))
       || state
           .managed_window(resolved_surface)
           .is_some_and(|managed| managed.floating_frame_origin.is_some());
   ```
   (the old damage bounds of a derived root are taken at the previous root
   position, as for tiled windows).
3. In that block, the `moved` expression becomes
   ```rust
   let moved = state.apply_resize_anchor(resolved_surface)
       || state.sync_anchored_root_position(resolved_surface)
       || state.sync_floating_root_position(resolved_surface);
   ```
   Everything after it (damage, `position_changed`, snap) is unchanged.

### 4c. Relayout (`src/tiling.rs`, `:1534`)

In the loop
```rust
for surface in &workspace_surface_ids {
    if !state.is_tiled_root_surface(*surface) && !state.root_surface_is_fullscreen(*surface)
    {
        state.mark_root_geometry_dirty(*surface);
    }
}
```
add after `state.mark_root_geometry_dirty(*surface);`:
`state.sync_floating_root_position(*surface);`
(a relayout after a decoration-inset change re-derives the root).

### 4d. Restore from a remembered floating state (`src/state.rs`)

`restore_root_surface_floating_state`: keep the phase 3
```rust
        if !self.set_root_surface_position(surface, remembered_state.root_pos) {
            return false;
        }
```
(the origin was cleared when the window left floating or went fullscreen, so
this moves the surface itself: the root is right even before the window has a
committed geometry, which the session restore tests read), and add right after
it
```rust
        if self.is_frame_positioned_root(surface) {
            let frame = remembered_state.layout_rect;
            self.apply_floating_frame_origin(surface, (frame.x, frame.y));
        }
```
(When the window has no committed geometry yet, `apply_floating_frame_origin`
stores the origin and returns false; the next commit derives the root.)

### 4e. Tests

1. `src/wayland_objects/xdg_dialog_v1.rs`: remove the `#[ignore = …]` line of
   `dropping_the_csd_shadow_after_map_keeps_the_dialog_frame_in_place`. It must
   pass unchanged.
2. Same file, with `MapFixture`:
   `a_mapped_floating_dialog_adopts_its_frame_origin` — `setup()`,
   `set_parent(41)`, `make_dialog()`, `initial_configure_size()`,
   `map_child()`: `state.managed_window_state(window).unwrap()
   .floating_frame_origin == Some((g.x, g.y))` where
   `g = fixture.child_geometry()`.
3. Same file: `a_restored_floating_window_takes_its_remembered_frame_origin` —
   as test 2, then `state.set_window_floating(window, false)`, read
   `remembered_floating_state.unwrap().layout_rect` as `r`, then
   `state.set_window_floating(window, true)`: `floating_frame_origin ==
   Some((r.x, r.y))`.
4. `src/state.rs`: `a_root_without_an_xdg_role_never_adopts_a_frame_origin`
   — fixture of 2d, floating, mapped: `sync_floating_root_position` returns
   false and `floating_frame_origin` stays `None`.

5. Existing tests that place a floating xdg window by hand. From this phase
   on, `set_window_floating`'s relayout adopts an origin, so a later raw
   `set_root_position` is undone by the next sync. Change exactly these (and
   stage their files):
   - `src/seat.rs` `floating_move_keeps_its_size_and_follows_the_pointer`
     (`:6501`): replace the grab + `set_root_position(40, 50)` block by
     `state.set_root_surface_position(root(&state, wl_surface_object_id), (40, 50));`
     (use the surface variable/helper the test already has to build the
     `Resolved` root).
   - `src/seat.rs`
     `compositor_mouse_move_binding_uses_restored_floating_origin_after_tiled_promotion`
     (`:5348-5351`): same, with `(250, 180)`.
   - `src/seat.rs` `gap_between_tiles_resizes_until_a_floating_window_covers_it`
     (`:4942-4947`): replace the raw call by
     `state.set_root_surface_position(floating_root, (gap.0.round() as i32 - 40, gap.1.round() as i32 - 40));`.
   - `src/tiling.rs` `floating_left_resize_keeps_the_right_edge_and_clears_after_the_grab`
     (`:4025-4028`): after its `test_map(…, 40, 50, …)` block add
     `state.set_root_surface_position(surface, (40, 50));`.
   - `src/session.rs` `floating_record()` (`:699`): change the frame fields to
     `frame_x: 40, frame_y: 50, frame_width: 200, frame_height: 100` (the
     frame must match the root `(40, 50)` with the tests' zero border).
   Any other failure: stop and report.

**Done when:** build and tests pass, no new warnings; the acceptance test runs
(not ignored) and passes.

**Commit** (stage only this phase's files by name; message exactly):
```
Keep floating xdg windows at their frame on geometry offset changes

A floating xdg window adopts its frame origin when it maps, and its root
surface is derived from it on every commit and relayout. A client that
drops its CSD shadow after the first frame, like GTK dialogs, no longer
moves by the shadow width. A floating restore uses the remembered frame.
```

---

## Phase 5 — Left/top resize anchor in frame space

**Goal:** the anchor of a left or top interactive resize stores the frame's
right and bottom edges and moves the frame. Today it works in root space
(`right = root.x + content width`, then `root.x = right − new content
width`), which is consistent while the window-geometry offset stays the same,
but drifts by the change when the client changes that offset during the resize
(for example a client that drops its shadow while being resized).

1. Docs (`src/state.rs`):
   - `ResizeAnchor` (`:622`): replace the doc line by
     `/// Opposite frame edges of a floating left or top resize, in global coordinates, kept until the client commits.`
   - field `resize_anchor` of `ManagedWindowState` (`:606-607`): replace
     "Fixed edges of a floating resize, in root-position space, kept until
     the client commits the final size." by "Fixed frame edges of a floating
     resize, in global coordinates, kept until the client commits the final
     size."
2. `note_floating_resize_anchor`: new signature
   `pub(crate) fn note_floating_resize_anchor(&mut self, window: WindowId, edges: u32)`
   and body:
   ```rust
        let left_or_top = edges
            & (crate::protocol_generated::xdg_toplevel::ResizeEdge::Left as u32
                | crate::protocol_generated::xdg_toplevel::ResizeEdge::Top as u32);
        // Read the frame before borrowing the managed state mutably.
        let frame = self
            .window_root_surface(window)
            .and_then(|root| self.committed_root_geometry(root))
            .map(|geometry| geometry.layout_rect_global);
        let Some(managed) = self.managed_window_state_mut(window) else {
            return;
        };
        if left_or_top == 0 {
            managed.resize_anchor = None;
            return;
        }
        let Some(frame) = frame else {
            managed.resize_anchor = None;
            return;
        };
        managed.resize_anchor = Some(ResizeAnchor { edges, right: frame.x2(), bottom: frame.y2() });
   ```
   Callers: `src/input/grab.rs` `start_interactive_resize`
   (`state.note_floating_resize_anchor(window, edges);`; its
   `initial_geometry` parameter stays, it is still passed to
   `start_toplevel_resize`), and the two calls in `src/tiling.rs` tests
   (`:4051`, `:4090`) drop the third argument.
3. `apply_resize_anchor`: keep the start (window, anchor,
   `let Some(geometry) = self.ensure_root_geometry_fresh(root) else { return false; };`)
   and replace everything after it by:
   ```rust
        let frame = geometry.layout_rect_global;
        let mut dx = 0;
        let mut dy = 0;
        if anchor.edges & crate::protocol_generated::xdg_toplevel::ResizeEdge::Left as u32 != 0 {
            dx = anchor.right - frame.width - frame.x;
        }
        if anchor.edges & crate::protocol_generated::xdg_toplevel::ResizeEdge::Top as u32 != 0 {
            dy = anchor.bottom - frame.height - frame.y;
        }
        if (dx, dy) == (0, 0) {
            return false;
        }
        self.translate_root_surface(root, dx, dy)
   ```
   Update its doc to "Move a floating window so a left or top resize keeps the
   opposite frame edge fixed. Returns true when the window moved."
4. Tests:
   - `src/tiling.rs` `floating_left_resize_keeps_the_right_edge_and_clears_after_the_grab`
     must pass with the new signature (no other change).
   - `src/wayland_objects/xdg_dialog_v1.rs`, `MapFixture`:
     `a_left_resize_keeps_the_right_frame_edge_when_the_shadow_is_dropped`.
     Copy the acceptance test
     `dropping_the_csd_shadow_after_map_keeps_the_dialog_frame_in_place` up to
     and including `let centered = fixture.child_geometry();`, but write its
     `set_geometry` closure with two more parameters
     `|fixture: &mut MapFixture, x: i32, y: i32, w: i32, h: i32|` that it puts
     in the request instead of `80` and `60` (and pass `80, 60` in the first
     call). Then:
     ```rust
        fixture.state.note_floating_resize_anchor(
            fixture.window,
            crate::protocol_generated::xdg_toplevel::ResizeEdge::Left as u32,
        );
        set_geometry(&mut fixture, 0, 0, 60, 60);
        crate::wayland_objects::wl_surface::test_commit_new_buffer(
            &mut fixture.client,
            &mut fixture.state,
            &mut fixture.dispatcher,
            fixture.surface,
            60,
            60,
        );
        fixture.refresh_geometry(fixture.surface);
        let resized = fixture.child_geometry();
        assert_eq!(resized.x2(), centered.x2());
        assert_eq!(resized.y, centered.y);
        assert_eq!(resized.width, centered.width - 20);
     ```
     This test fails with the old root-space anchor (the shadow drop moves the
     frame by 20 px) and passes with this phase.

**Done when:** build and tests pass, no new warnings.

**Commit** (stage only this phase's files by name; message exactly):
```
Anchor left and top floating resizes on the frame edges

The resize anchor now stores the frame's right and bottom edges and moves
the frame so they stay put while the client resizes. It used to work in
root space, which drifted when the client changed its window-geometry
offset during the resize, for example by dropping its CSD shadow.
```

---

## Phase 6 — Documentation and manual check

1. `ARCHITECTURE.md` section `## 18. Windows`, after the paragraph that ends
   "Tema pins the edge that stayed." (`:1063`), add a subsection
   `### Floating position` explaining: the frame origin field and when it is
   adopted and cleared; the derived root (formula from Decisions); why X11
   windows are excluded; the two helpers every move goes through; the resize
   anchor in frame space; references to jay `update_surface_position` and
   Hyprland's render offset. In that same paragraph, replace "Floating windows
   keep the position they were given." with "Floating windows keep their frame
   where it was placed (see Floating position)."
2. `ARCHITECTURE.md` `:1304`: rewrite the sentence that starts
   "`position_changed` runs after `set_root_position` in …" as
   "`position_changed` runs after `translate_root_surface` in
   `anchored_grab_target`, and after `set_root_surface_position` in the
   tiled-drag pickup and in `place_grabbed_root`." Keep the rest of the
   paragraph.
3. Manual check, report each result (run on the host inside tema):
   - `python3 modal_dialog_test.py`: open the modal and the non-modal dialog;
     each appears centered on the parent and does **not** move when hovered.
   - Drag a dialog with the move binding; release; hover: no jump.
   - Resize a floating GTK window from its left edge and its top edge: the
     right/bottom edges stay put.
   - Toggle floating → tiled → floating on a GTK window: it returns to its
     floating frame.
   - Fullscreen a floating window, leave fullscreen: same frame as before.
   - Move a workspace with a floating window to another output: the window
     keeps its frame position relative to the output.
   - An X11 floating window (e.g. `xterm`) still moves and resizes normally.

**Done when:** the doc is written; the manual check results are reported.

**Commit** (stage only this phase's files by name; message exactly):
```
Document frame-positioned floating windows

ARCHITECTURE.md describes how floating xdg windows store their frame
origin, derive the root surface from it, and when the origin is adopted
or cleared. It also explains why X11 windows keep root positioning and
how left and top resizes anchor on the frame.
```

---

## Behavior changes

1. A floating xdg window whose client moves its window geometry inside its
   buffer (CSD shadow dropped or added) keeps its frame in place.
2. A left/top interactive resize keeps the frame's right/bottom edge fixed even
   when the client changes its window-geometry offset during the resize.
3. A floating restore (leaving tiled or fullscreen) places the remembered
   frame, not the remembered root position.
4. When decoration insets change on a floating window (border size, SSD ↔ CSD),
   the frame origin stays and the content shifts by the inset change. Today the
   content stays and the frame grows around it.

## Answered questions

1. **Insets change on a floating window:** the frame stays and the content
   shifts (user's answer). Decided above.
2. **X11 floating windows:** unchanged, root-positioned (user's answer).
3. **Order:** this plan is implemented before `COMMIT_QUEUE_PLAN.md` (user's
   answer).
