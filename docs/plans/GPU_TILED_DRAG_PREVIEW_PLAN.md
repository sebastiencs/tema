# GPU-Scaled Tiled Drag Preview Plan

Switch tiled window drags from sending a client-side 85% resize `configure` on pickup to visually scaling the window's existing 100% buffer on the GPU via `WindowGeometryAnimation`, and expose `[tiling.drag].preview_scale` (default `0.85`, clamped to `0.1..=1.0`) in `config.toml`. This eliminates client reflows, Firefox content-process checkerboarding, and terminal `SIGWINCH` blank frames when picking up and dropping tiled windows back into the same slot, while sending at most one resize configure when dropped into a differently sized slot.

**Prerequisites**
- Base branch: `wip` at `ef26fdc` (`Start tiled drag drop redraw immediately and keep stretch accurate across configure races`).
- Worktree: `/home/sebastien/travaux/tema/.claude/worktrees/gpu-tiled-drag-preview` on branch `gpu-tiled-drag-preview`.

**Read first**
- `src/config.rs`: `TilingDragConfig`, `SplitRatio` (lines 315–365), `TilingDragConfigFile` (lines 677–684), `RuntimeConfig::compile` (lines 1101–1107), `Default` impls (lines 1285–1305), and `omitted_tiling_drag_uses_hyprland_defaults` / `tiling_drag_settings_reload_and_out_of_range_values_clamp` (lines 4700–4745).
- `src/state.rs`: `ManagedWindowState` (lines 700–736), `State::sync_window_geometry_goal` / `follow_window_geometry_position` / `snap_settled_floating_geometry` (lines 2707–2785), `State::window_render_mapping_for_animated_frame` (lines 3430–3468), `State::advance_window_animations` (`check_floating_settled`, lines 3770–3795), and `set_window_floating` / `float_window_for_drag` / `retile_window_after_drag` / `set_window_fullscreen` (lines 4582–4755).
- `src/clients.rs`: `reconfigure_mapped_toplevel` (lines 3470–3552).
- `src/xwayland/xwm/window.rs`: `configure_target` (lines 1195–1240).
- `src/input/grab.rs`: `TiledDragSession` (lines 42–60), `tiled_drag_settle` (lines 328–380), `tiled_drag_pickup` / `tiled_drag_motion` / `scaled_tiled_preview_frame` / `preview_geometry` / `place_root` (lines 588–925), and unit tests (lines 1242–1298).
- `src/input/toplevel_drag.rs`: `pickup_tiled` (lines 139–183).
- `src/wayland_objects/xdg_toplevel_drag_v1.rs`: `a_tiled_window_is_picked_up_immediately_and_ignores_the_offset` (lines 1515–1567) and `scaled_preview` (lines 1894–1899).
- `src/seat.rs`: `compositor_mouse_move_binding_uses_restored_floating_origin_after_tiled_promotion` (lines 6822–6931) and `tiled_drag_*` tests (lines 7141–8180).

## What it is, and what it is not

**When done:**
- `[tiling.drag].preview_scale` is parsed, sanitized (`0.1..=1.0`, default `0.85`, non-finite falls back to `0.85`), hot-reloaded with `RuntimeConfig`, and documented in `config.toml.example`.
- Picking up a tiled window floats it without sending an `InteractiveResizeConfigure` (or `WorkspaceStateChanged` reconfigure / Xwayland `ConfigureWindow` resize) to the dragged client; instead `ManagedWindowState::drag_preview_frame` holds the pointer-centered scaled frame (`tile * preview_scale`) and drives `WindowGeometryAnimation`, so the GPU smoothly scales the existing 100% buffer, border, shadow, and rounded clip down to `preview_scale`.
- Moving the pointer during a tiled drag updates `drag_preview_frame` and follows smoothly during the pickup animation (`follow_position`), then tracks 1:1 once settled. Neither `advance_window_animations` settlement checks nor normal client commits during the drag snap the visual preview back to 100%.
- Dropping or cancelling clears `drag_preview_frame` and retiles the window, smoothly animating from the preview back to the destination tile. Dropping back into a same-sized tile sends zero resize configures.

**Out of scope:**
- Post-logic render phase in `Runner` (`src/runner.rs`): separate follow-up plan.
- Changing normal floating window moves (`ActiveGrabState::Move`) or interactive resizes (`ActiveGrabState::Resize` / `ResizeSplit`).
- Changing `xdg-toplevel-drag` floating (non-tiled) drag behavior.

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D1 | Visually scale the existing 100% buffer via `WindowGeometryAnimation` + `ManagedWindowState::drag_preview_frame: Option<RectI>` instead of sending `toplevel.interactive_resize` on tiled drag pickup. |
| D2 | Add `[tiling.drag].preview_scale` as a `PreviewScale(f32)` newtype following `SplitRatio`'s exact pattern: default `0.85`, clamped to `0.1..=1.0`, non-finite falls back to `0.85`. |
| D3 | Because the client is not resized during tiled drag, `size_constraints` clamping is not applied to the visual preview frame (it scales `tile.width`/`tile.height` by `preview_scale`, clamped to `.max(1)`), and unused `size_constraints` / `preview_geometry` plumbing is removed from `TiledDragSession` and `grab.rs`. |
| D4 | Keep `surface.set_root_position(root_pos)` updating on pickup and motion so `RefreshSurfaceTreeOutputs` and output membership follow the pointer across outputs, while `drag_preview_frame` overrides the visual geometry goal. |
| D5 | Skip `reconfigure_mapped_toplevel` (`src/clients.rs`) and Xwayland `configure_target` (`src/xwayland/xwm/window.rs`) while `state.window_has_drag_preview(window)` is `true`, preventing spurious `configure_bounds` spam on Wayland clients and preventing Xwayland windows with a remembered `floating_size` from being resized during pickup. |

## Versions

No new dependencies.

## Phase dependency graph

```
Phase 1 (config.rs + config.toml.example)
   |
   v
Phase 2 (state.rs, clients.rs, xwayland/xwm/window.rs, input/grab.rs, input/toplevel_drag.rs,
         xdg_session_manager_v1.rs, input/pointer_lock.rs, xdg_toplevel_drag_v1.rs, seat.rs)
```

- Phase 2 depends on Phase 1 (`state.config.tiling.drag.preview_scale`).

---

## Phase 1: Add `[tiling.drag].preview_scale` configuration

**Goal:** Add `PreviewScale` and `[tiling.drag].preview_scale` (default `0.85`, clamped to `0.1..=1.0`) to `RuntimeConfig` and document it in `config.toml.example`.

**Edit:**
- `src/config.rs`
- `config.toml.example`

**Contracts:**
```rust
#[derive(Clone, Copy, Debug, PartialOrd)]
pub struct PreviewScale(f32);

impl PreviewScale {
    pub const DEFAULT: Self = Self(0.85);
    pub const MIN: f32 = 0.1;
    pub const MAX: f32 = 1.0;

    pub fn sanitize(raw: f32) -> Self {
        if raw.is_finite() {
            Self(raw.clamp(Self::MIN, Self::MAX))
        } else {
            Self::DEFAULT
        }
    }

    pub const fn get(self) -> f32 {
        self.0
    }
}

impl Default for PreviewScale {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl PartialEq for PreviewScale {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for PreviewScale {}
```

Add `pub preview_scale: PreviewScale` to `TilingDragConfig` and `preview_scale: f32` to `TilingDragConfigFile`.

**Steps:**
1. In `src/config.rs`, define `PreviewScale` right after `SplitRatio` (matching `SplitRatio`'s derives, `sanitize`, `get`, `Default`, `PartialEq`, `Eq`).
2. Add `pub preview_scale: PreviewScale` to `TilingDragConfig` with doc comment: `/// Visual scale of a picked-up tiled window, clamped to 0.1..=1.0. 1.0 keeps full size.`
3. Add `preview_scale: f32` to `TilingDragConfigFile`.
4. Wire `preview_scale: PreviewScale::sanitize(parsed.tiling.drag.preview_scale)` in `RuntimeConfig::compile`.
5. Initialize `preview_scale: PreviewScale::DEFAULT` in `Default for TilingDragConfig` and `preview_scale: defaults.preview_scale.get()` in `Default for TilingDragConfigFile`.
6. Update `config.toml.example` under `[tiling.drag]` to document `preview_scale = 0.85` (visual scale of the dragged tiled preview, clamped to `0.1..=1.0`, `1.0` keeps full size).
7. Extend `omitted_tiling_drag_uses_hyprland_defaults` and `tiling_drag_settings_reload_and_out_of_range_values_clamp` in `src/config.rs` (lines 4700–4745) and add unit tests for `PreviewScale`.

**Tests:**
- `omitted_tiling_drag_uses_hyprland_defaults` asserts `config.tiling.drag.preview_scale == PreviewScale::DEFAULT` (`0.85`).
- `tiling_drag_settings_reload_and_out_of_range_values_clamp` tests reloading `preview_scale = 0.6`, clamping `0.0` -> `0.1`, `2.5` -> `1.0`, and `PreviewScale::sanitize(f32::NAN)` / `f32::INFINITY` -> `PreviewScale::DEFAULT`.

**Done when:**
- `cargo fmt -- --check && cargo test --bin tema -- config::`

**Commit:** `Add tiling.drag.preview_scale configuration option`

---

## Phase 2: Visually scale tiled drag previews on the GPU without resizing clients

**Goal:** Track `drag_preview_frame` on `ManagedWindowState`, suppress client reconfigures while a tiled drag preview is active, drive tiled drag pickup/motion from `preview_scale` without `toplevel.interactive_resize`, and update all tiled-drag tests.

**Edit:**
- `src/state.rs`
- `src/wayland_objects/xdg_session_manager_v1.rs`
- `src/input/pointer_lock.rs`
- `src/clients.rs`
- `src/xwayland/xwm/window.rs`
- `src/input/grab.rs`
- `src/input/toplevel_drag.rs`
- `src/wayland_objects/xdg_toplevel_drag_v1.rs`
- `src/seat.rs`

**Contracts:**
In `src/state.rs`:
- Add field to `ManagedWindowState`:
  ```rust
  /// Visual frame of a tiled window while it is being dragged as a GPU-scaled preview.
  ///
  /// While `Some`, geometry animation targets this frame instead of the client's 100%
  /// logical layout rect, and floating settlement/commit snaps do not revert it to 100%.
  /// Cleared when the window leaves the drag (retiled, floated explicitly, or fullscreened).
  pub drag_preview_frame: Option<RectI>,
  ```
- Add methods on `State` (and remove the now-unused `State::follow_window_geometry_position`):
  ```rust
  pub(crate) fn window_has_drag_preview(&self, window: WindowId) -> bool

  pub(crate) fn set_window_drag_preview_frame(
      &mut self,
      window: WindowId,
      frame: RectI,
      motion: WindowGeometryMotion,
  )

  pub(crate) fn follow_window_drag_preview_frame(&mut self, window: WindowId, frame: RectI)
  ```

In `src/input/grab.rs`:
- Remove `size_constraints: InteractiveSizeConstraints` from `TiledDragSession`, `tiled_drag_session_new`, `start_tiled_drag`, and its call site in `apply_interaction_intent` (`grab.rs:85–101`; keep `size_constraints` for `ActiveGrabState::Resize` / `start_interactive_resize`).
- Remove `const TILED_DRAG_PREVIEW_SCALE: f64 = 0.8489;`, `fn preview_geometry`, and the unused `CommittedRootGeometry` import.
- Update helpers and `RootPlacementMotion`:
  ```rust
  fn scaled_tiled_preview_frame(
      tile: crate::region::RectI,
      pointer: (f64, f64),
      scale: f64,
  ) -> crate::region::RectI

  fn preview_frame_for_pointer(
      pointer: (f64, f64),
      preview_size: (i32, i32),
  ) -> crate::region::RectI

  #[derive(Clone, Copy)]
  enum RootPlacementMotion {
      Warp,
      FollowPreview(RectI),
  }
  ```

**Steps:**
1. **`src/state.rs`, `src/wayland_objects/xdg_session_manager_v1.rs`, `src/input/pointer_lock.rs`:**
   - Add `pub drag_preview_frame: Option<RectI>` to `ManagedWindowState` and initialize `drag_preview_frame: None` in all 3 `ManagedWindowState { ... }` literals (`state.rs`, `xdg_session_manager_v1.rs`, `pointer_lock.rs`).
   - Clear `managed.drag_preview_frame = None` in `State::set_window_floating`, `State::float_window_for_drag`, `State::retile_window_after_drag`, and `State::set_window_fullscreen`.
   - Implement `State::window_has_drag_preview(&self, window: WindowId) -> bool` returning `self.managed_window_state(window).is_some_and(|managed| managed.drag_preview_frame.is_some())`.
   - Implement `State::set_window_drag_preview_frame(&mut self, window: WindowId, frame: RectI, motion: WindowGeometryMotion)`: look up `managed_window_state_mut(window)`, set `managed.drag_preview_frame = Some(frame)`, and call `managed.geometry_animation.set_goal(frame, motion)`.
   - Replace `State::follow_window_geometry_position` with `State::follow_window_drag_preview_frame(&mut self, window: WindowId, frame: RectI)`: look up `managed_window_state_mut(window)`, set `managed.drag_preview_frame = Some(frame)`, and call `managed.geometry_animation.follow_position(frame)`.
   - In `State::sync_window_geometry_goal`:
     - When `motion == WindowGeometryMotion::Warp`, clear `managed.drag_preview_frame = None` alongside `managed.hold_floating_layout = false`.
     - Otherwise, if `managed.drag_preview_frame` is `Some(preview)`, call `managed.geometry_animation.set_goal(preview, WindowGeometryMotion::Layout)` and return early.
   - In `State::snap_settled_floating_geometry`: add `|| managed.drag_preview_frame.is_some()` to the early-return guard.
   - In `State::advance_window_animations` (`check_floating_settled` at line 3771): add `&& managed.drag_preview_frame.is_none()` so settling the pickup animation does not immediately warp `geometry_animation` back to 100%.
2. **`src/clients.rs` & `src/xwayland/xwm/window.rs`:**
   - In `reconfigure_mapped_toplevel` (`src/clients.rs:3488`), right after `let window = toplevel_ref.window();`, add `if state.window_has_drag_preview(window) { return; }`.
   - In `configure_target` (`src/xwayland/xwm/window.rs:1203`), add `|| ctx.state.window_has_drag_preview(tema_window)` to the early-return `None` guard.
3. **`src/input/grab.rs` & `src/input/toplevel_drag.rs`:**
   - Remove `size_constraints` from `TiledDragSession`, `tiled_drag_session_new`, `start_tiled_drag`, `apply_interaction_intent`, and the caller in `src/input/toplevel_drag.rs` (`pickup_tiled`). Also remove unused `InteractiveSizeConstraints` if no longer referenced in `toplevel_drag.rs` (check imports).
   - Remove `const TILED_DRAG_PREVIEW_SCALE`, `fn preview_geometry`, and the unused `CommittedRootGeometry` import in `src/input/grab.rs`.
   - Update `scaled_tiled_preview_frame(tile, pointer, scale)` to multiply `tile.width`/`tile.height` by `scale` (`.floor().max(1.0) as i32`) and center on `pointer`.
   - Add `preview_frame_for_pointer(pointer, preview_size) -> RectI`.
   - In `tiled_drag_pickup`:
     - Read `let scale = f64::from(state.config.tiling.drag.preview_scale.get());`.
     - Compute `let frame = scaled_tiled_preview_frame(geometry.layout_rect_global, pointer, scale);`.
     - Compute `frame_from_root = (geometry.layout_rect_global.x - geometry.root_pos.0, geometry.layout_rect_global.y - geometry.root_pos.1)`.
     - Compute `preview_size = (frame.width, frame.height)` and `root_pos = preview_root_for_pointer(pointer, preview_size, frame_from_root)`.
     - After `float_window_for_drag(window)` and `set_root_surface_position(root_surface, root_pos)` + `note_root_position`:
       - Call `state.set_window_drag_preview_frame(window, frame, crate::visual_animation::WindowGeometryMotion::Layout)`.
       - Remove the `toplevel.interactive_resize(dispatcher, clamped, false)` call.
       - Keep `dispatcher.dispatch(ClientManagerAction::WorkspaceStateChanged);`.
       - Call `kick_visual_animation_pump(dispatcher);` before `request_outputs_for_rects(...)` / `request_active_output_for_seat(...)`.
   - In `tiled_drag_motion`:
     - Compute `let preview_frame = preview_frame_for_pointer(state.seats[seat].pointer_pos, session.preview_size);` and `root_pos = preview_root_for_pointer(state.seats[seat].pointer_pos, session.preview_size, session.frame_from_root);`.
     - Call `place_root(state, dispatcher, Some(seat), session.root_surface, root_pos, RootPlacementMotion::FollowPreview(preview_frame))`.
   - In `place_root`: for `RootPlacementMotion::FollowPreview(frame)`, call `state.follow_window_drag_preview_frame(window, frame)`.
4. **Tests (`src/state.rs`, `src/input/grab.rs`, `src/wayland_objects/xdg_toplevel_drag_v1.rs`, `src/seat.rs`):**
   - In `src/state.rs`, add unit tests for `drag_preview_frame` preservation across `advance_window_animations` settlement, `sync_window_geometry_goal(..., Layout)`, `snap_settled_floating_geometry`, and clearing on `retile_window_after_drag`.
   - In `src/input/grab.rs`, update `tiled_drag_preview_is_hyprland_scale_centered_on_the_pointer` to pass `0.85` (verifying `170 × 85`) and `1.0` (verifying `200 × 100`).
   - In `src/wayland_objects/xdg_toplevel_drag_v1.rs`, update `scaled_preview(tile, scale)` (lines 1894–1899) to use `f64::from(fix.state.config.tiling.drag.preview_scale.get())` in `a_tiled_window_is_picked_up_immediately_and_ignores_the_offset`.
   - In `src/seat.rs`, update every `tiled_drag_*` test (using `f64::from(state.config.tiling.drag.preview_scale.get())` instead of `0.8489`):
     - `compositor_mouse_move_binding_uses_restored_floating_origin_after_tiled_promotion` (lines 6822–6931): assert NO `InteractiveResizeConfigure` is queued, and assert `geometry_animation.goal_rect()` has the scaled preview size centered on `(70.0, 80.0)`.
     - `tiled_drag_waits_for_the_pointer_threshold_then_floats_the_preview` (lines 7141–7257): use `preview_scale`, assert no `InteractiveResizeConfigure`, and check `geometry_animation.goal_rect()`.
     - `tiled_drag_preview_follows_the_pointer_onto_another_output` (lines 7318–7365): use `preview_scale`.
     - `tiled_drag_pickup_follows_pointer_smoothly_then_warps_once_settled` (lines 7562–7611): compare `window_visual` against `goal_rect` (the 85% preview frame) instead of `layout_rect`, and verify `window_visual` stays at 85% after settling (`advance_visual_animations` does not warp back to 100%).
     - `tiled_drag_drop_animates_from_the_preview_into_the_tile` (lines 7613–7658): verify drop animates from the 85% `visual_rect` back to the 100% tile `layout_rect`.
     - `tiled_drag_motion_warps_the_preview_onto_the_neighbor_output` (lines 7689–7738): compare `window_visual` against `goal_rect` on the neighbor output.
     - `tiled_drag_pickup_during_a_drop_warps_to_the_new_preview` (lines 7740–7812): compare `window_visual` against `goal_rect` and assert `visual.width < tile.width`.
     - `tiled_drag_preview_clamps_to_max_size` & `tiled_drag_pickup_lets_the_other_tile_fill_the_old_slot_and_clamps_to_min_size` (lines 8081–8180): update to assert that pickup does **not** send `InteractiveResizeConfigure` regardless of `min_size`/`max_size`, lets the sibling tile fill the old slot, and sets `geometry_animation.goal_rect()` to the scaled preview size.
     - Add `tiled_drag_preview_scale_one_keeps_full_tile_size_without_resize_configure` verifying `preview_scale = 1.0` keeps `goal_rect` at full tile size and queues zero `InteractiveResizeConfigure`.

**Tests:**
- `drag_preview_frame_survives_animation_settlement_and_floating_commits_until_retiled` (`src/state.rs`)
- `tiled_drag_preview_scale_one_keeps_full_tile_size_without_resize_configure` (`src/seat.rs`)
- All existing `tiled_drag_*`, `xdg_toplevel_drag_v1::`, `xwayland::`, `clients::`, and `state::` tests.

**Done when:**
- `cargo fmt -- --check && cargo check --bins && cargo check --tests && cargo test -- --test-threads=1`

**Commit:** `Visually scale tiled drag preview on GPU without resizing client`
