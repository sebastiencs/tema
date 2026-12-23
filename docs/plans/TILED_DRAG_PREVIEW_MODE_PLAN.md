# `ManagedWindowMode::TiledDragPreview` Refactor Plan

Replace the overloaded `ManagedWindowMode::Floating` + `ManagedWindowState::drag_preview_frame: Option<RectI>` representation with an explicit third enum variant `ManagedWindowMode::TiledDragPreview { frame: RectI }`. This makes transient tiled drag previews distinct from real floating windows at the type level, fixes the `xdg-session-management` bug where `session::sample` persisted a dragged tiled window as `"floating": { ... }` in `sessions.json`, and forces every `match managed.mode` to handle drag previews explicitly.

## Prerequisites

- Base branch: `wip` (at or after `fe54c59`).
- Working tree must be clean for all files listed in this plan (leave the user's uncommitted `config.toml.example` untouched).
- All existing unit tests pass (`cargo test --bin tema`).

## Read first

- `src/state.rs` — `ManagedWindowMode` & `ManagedWindowState` (lines 692–742), `sync_window_geometry_goal` / `window_has_drag_preview` / `set_window_drag_preview_frame` / `follow_window_drag_preview_frame` / `snap_settled_floating_geometry` (lines 2720–2820), `advance_visual_animations` (lines 3790–3825), `set_window_floating` / `float_window_for_drag` / `retile_window_after_drag` / `set_window_fullscreen` (lines 4611–4835), and `drag_preview_frame_survives_animation_settlement_and_floating_commits_until_retiled` (lines 9050–9165).
- `src/tiling.rs` — workspace layout sync `match mode` (lines 1820–1842).
- `src/session.rs` — `sample` (lines 39–72) and `note_window_changed` (lines 83–98).
- `src/input/grab.rs` — `tiled_drag_pickup` (lines 670–715) and `place_root` (lines 849–889).
- `src/input/pointer_lock.rs` — test `ManagedWindowState` literal (lines 575–600).
- `src/wayland_objects/xdg_session_manager_v1.rs` — test `ManagedWindowState` literal (lines 370–395).
- `src/window.rs` — `float_window_for_drag` test caller (line 899).

## What it is, and what it is not

- **What works when done:**
  - `ManagedWindowMode` has 3 variants: `Tiled`, `Floating`, and `TiledDragPreview { frame: RectI }`.
  - `ManagedWindowState::drag_preview_frame` is removed; `managed.mode.drag_preview_frame()` is the single source of truth.
  - `State::float_window_for_drag(&mut self, window: WindowId, frame: RectI) -> bool` atomically enters `ManagedWindowMode::TiledDragPreview { frame }` without ever passing through `ManagedWindowMode::Floating`.
  - `session::sample` returns `None` for `ManagedWindowMode::TiledDragPreview { .. }`, leaving any stored tiled record in `sessions.json` untouched during a drag.
  - `tiling.rs` keeps `TiledDragPreview` windows in `layout.floating` (out of the split tree) until `retile_window_after_drag` returns them to `Tiled`.
  - `set_window_fullscreen(window, true)` on a `TiledDragPreview` window transitions `mode` to `Tiled` so exiting fullscreen returns it to `Tiled`.
  - `set_window_floating(window, true)` on a `TiledDragPreview` window transitions `mode` to `Floating` without saving the drag preview geometry as `remembered_floating_state`.
  - `snap_settled_floating_geometry` and `advance_visual_animations` automatically ignore `TiledDragPreview` via `managed.mode == ManagedWindowMode::Floating` without a separate `drag_preview_frame` guard.
- **What is out of scope:**
  - Changing IPC snapshot schema (`ipc::snapshot` already checks `managed.mode == ManagedWindowMode::Floating`, so a dragged tiled window is no longer misreported as floating).
  - Cleaning up existing user `~/.local/state/tema/sessions.json` files on disk (users can press `Super+Space` or edit/delete `sessions.json`).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D1 | `ManagedWindowMode::TiledDragPreview { frame: RectI }` replaces `ManagedWindowState::drag_preview_frame: Option<RectI>` so illegal combinations (`Tiled` + `Some(frame)`) cannot exist. |
| D2 | `session::sample` returns `None` for `TiledDragPreview`, preserving the previously stored session record (matching `sample()`'s existing doc contract). |
| D3 | `tiling.rs` keeps `TiledDragPreview` windows in `layout.floating` so they leave the split tree and render in the floating layer above tiled siblings during the drag. |
| D4 | `set_window_fullscreen(window, true)` on a `TiledDragPreview` transitions `mode` to `Tiled` (not `Floating`), because the window was tiled before the drag started. |
| D5 | `sync_window_geometry_goal` checks `managed.mode.drag_preview_frame()` regardless of `motion` (`Warp` warps to `preview`, non-`Warp` animates to `preview` with `Layout`), so `geometry_animation` never diverges from `TiledDragPreview { frame }`. Only `retile_window_after_drag`, `set_window_floating`, or `set_window_fullscreen` exits `TiledDragPreview`. |

## Versions

No new dependencies.

## Dependency graph

```
Phase 1 (ManagedWindowMode::TiledDragPreview variant + delete drag_preview_frame + fix session::sample)
   │
   ▼
Phase 2 (Regression tests for session preservation, fullscreen/floating transitions, and tiling isolation)
```

Phases run sequentially (`1 → 2`).

---

## Phase 1: Replace `drag_preview_frame` with `ManagedWindowMode::TiledDragPreview`

**Goal:** Add `ManagedWindowMode::TiledDragPreview { frame: RectI }`, remove `ManagedWindowState::drag_preview_frame`, update `float_window_for_drag` and all exhaustive matches, and return `None` from `session::sample` during a tiled drag preview.

**Edit:**
- `src/state.rs`
- `src/tiling.rs`
- `src/session.rs`
- `src/input/grab.rs`
- `src/input/pointer_lock.rs`
- `src/wayland_objects/xdg_session_manager_v1.rs`
- `src/window.rs`

**Contracts:**

In `src/state.rs`:

```rust
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ManagedWindowMode {
    #[default]
    Tiled,
    Floating,
    /// Temporarily removed from the tiling tree and rendered as a GPU-scaled
    /// preview while the user drags a tiled window.
    TiledDragPreview {
        frame: RectI,
    },
}

impl ManagedWindowMode {
    pub fn drag_preview_frame(self) -> Option<RectI> {
        match self {
            Self::TiledDragPreview { frame } => Some(frame),
            Self::Tiled | Self::Floating => None,
        }
    }
}
```

In `src/state.rs` (`ManagedWindowState` and `State` methods):
- Remove `pub drag_preview_frame: Option<RectI>` from `ManagedWindowState` (and remove `drag_preview_frame: None` from `State::fresh_managed_window`, `src/input/pointer_lock.rs:591`, `src/wayland_objects/xdg_session_manager_v1.rs:384`, and all `managed.drag_preview_frame = None` lines in `src/state.rs`).
- `window_has_drag_preview(&self, window: WindowId) -> bool`:
  ```rust
  pub(crate) fn window_has_drag_preview(&self, window: WindowId) -> bool {
      self.managed_window_state(window)
          .is_some_and(|managed| managed.mode.drag_preview_frame().is_some())
  }
  ```
- `sync_window_geometry_goal`:
  - Check `managed.mode.drag_preview_frame()` **first** (before `if motion == WindowGeometryMotion::Warp`):
    ```rust
    if let Some(preview) = self
        .managed_window_state(window)
        .and_then(|managed| managed.mode.drag_preview_frame())
    {
        let Some(managed) = self.managed_window_state_mut(window) else {
            return;
        };
        let goal_motion = if motion == WindowGeometryMotion::Warp {
            WindowGeometryMotion::Warp
        } else {
            WindowGeometryMotion::Layout
        };
        managed.geometry_animation.set_goal(preview, goal_motion);
        return;
    }
    ```
  - Then on `WindowGeometryMotion::Warp`: clear `managed.hold_floating_layout = false`.
- `set_window_drag_preview_frame(&mut self, window: WindowId, frame: RectI, motion: WindowGeometryMotion)`:
  - Sets `managed.mode = ManagedWindowMode::TiledDragPreview { frame };` and `managed.geometry_animation.set_goal(frame, motion);`.
- `follow_window_drag_preview_frame(&mut self, window: WindowId, frame: RectI)`:
  - Sets `managed.mode = ManagedWindowMode::TiledDragPreview { frame };` and `managed.geometry_animation.follow_position(frame);`.
- `snap_settled_floating_geometry`: remove `|| managed.drag_preview_frame.is_some()` (already excluded by `managed.mode != ManagedWindowMode::Floating`).
- `advance_visual_animations`: remove `&& managed.drag_preview_frame.is_none()` (already excluded by `managed.mode == ManagedWindowMode::Floating`).
- `float_window_for_drag(&mut self, window: WindowId, frame: RectI) -> bool`:
  - Sets `managed.mode = ManagedWindowMode::TiledDragPreview { frame };` instead of `ManagedWindowMode::Floating`.
- `set_window_fullscreen`:
  - In `if fullscreen { ... }`: if `matches!(managed.mode, ManagedWindowMode::TiledDragPreview { .. })`, set `managed.mode = ManagedWindowMode::Tiled;` (so exiting fullscreen returns to `Tiled`).
  - In `else { ... }`: remove `managed.drag_preview_frame = None;`.

In `src/tiling.rs` (`sync_workspace_layout_candidates` around line 1826):

```rust
        match mode {
            ManagedWindowMode::Tiled => {
                if layout.is_floating_window(window) {
                    layout.set_floating(window, false);
                } else if !layout.contains_window(window) {
                    layout.insert_tiled(window);
                }
            }
            ManagedWindowMode::Floating | ManagedWindowMode::TiledDragPreview { .. } => {
                if !layout.is_floating_window(window) {
                    layout.set_floating(window, true);
                }
            }
        }
```

In `src/session.rs` (`sample` around line 54):

```rust
    let floating = match mode {
        ManagedWindowMode::Tiled => None,
        ManagedWindowMode::TiledDragPreview { .. } => return None,
        ManagedWindowMode::Floating if fullscreen => {
            remembered.map(|saved| floating_from_remembered(saved, origin))
        }
        ManagedWindowMode::Floating => {
            let root = state.window_root_surface(window)?;
            let geometry = state.committed_root_geometry(root)?;
            Some(floating_from_geometry(geometry, origin))
        }
    };
```

In `src/input/grab.rs` (`tiled_drag_pickup` line 682):
- Change `if !state.float_window_for_drag(window)` to `if !state.float_window_for_drag(window, frame)`.

In `src/window.rs` (line 899):
- Update test call `assert!(!state.float_window_for_drag(window, crate::region::RectI { x: 0, y: 0, width: 100, height: 100 }));`.

In `src/state.rs` (lines 9119–9121):
- Move `let preview = RectI::new(100, 80, 1088, 612).unwrap();` above `float_window_for_drag` and call `assert!(state.float_window_for_drag(window, preview));`.

**Steps:**
1. Update `ManagedWindowMode`, `ManagedWindowState`, and all `State` methods in `src/state.rs` per the contracts above.
2. Update `src/tiling.rs` `match mode` to keep `TiledDragPreview { .. }` in `layout.floating`.
3. Update `src/session.rs` `sample()` to return `None` for `ManagedWindowMode::TiledDragPreview { .. }`.
4. Update `src/input/grab.rs` (`float_window_for_drag(window, frame)`), `src/input/pointer_lock.rs`, `src/wayland_objects/xdg_session_manager_v1.rs`, and `src/window.rs`.
5. Run `cargo fmt -- --check` and `cargo test --bin tema`.

**Tests (existing suite + updated callers):**
- Existing `state::tests::drag_preview_frame_survives_animation_settlement_and_floating_commits_until_retiled` passes with `float_window_for_drag(window, preview)`.
- Existing `window::tests::*`, `tiling::*`, `session::*`, `clients::*`, `input::*` all pass.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema`

**Commit:** `Represent tiled drag previews as ManagedWindowMode::TiledDragPreview`

---

## Phase 2: Add regression tests for `TiledDragPreview` session and mode transitions

**Goal:** Add unit tests proving that `TiledDragPreview` never overwrites stored session records, transitions cleanly on fullscreen/floating changes, and stays isolated from the tiling split tree.

**Edit:**
- `src/session.rs`
- `src/state.rs`

**Steps:**
1. In `src/session.rs` tests, add `tiled_drag_preview_leaves_stored_session_record_unchanged`:
   - Set up a tiled live session toplevel (map the surface, call `confirm_window_mapped` and `relayout_dirty_workspaces()` so `window_is_tiled` is `true`) with a stored `ToplevelRecord` (`floating: None`) in `state.session_store`.
   - Call `assert!(state.float_window_for_drag(window, preview_frame))` and verify `session::sample(&state, window).is_none()`.
   - Call `session::note_window_changed(&mut state, &mut dispatcher)` and verify the stored record in `state.session_store` still has `floating: None`.
2. In `src/state.rs` tests, add `tiled_drag_preview_transitions_cleanly_to_fullscreen_and_floating`:
   - Start a mapped tiled window, enter `assert!(state.float_window_for_drag(window, preview_frame))` → verify `mode == ManagedWindowMode::TiledDragPreview { frame: preview_frame }`, `window_has_drag_preview(window)`, `!state.window_is_tiled(window)`, and `state.window_is_floating(window)` (isolated from the split tree in `layout.floating`).
   - Call `set_window_fullscreen(window, true)` → verify `fullscreen == true`, `mode == ManagedWindowMode::Tiled`, and `!window_has_drag_preview(window)`; then `set_window_fullscreen(window, false)` → verify `mode == ManagedWindowMode::Tiled` and `state.window_is_tiled(window)`.
   - Re-enter `assert!(state.float_window_for_drag(window, preview_frame))`, then call `set_window_floating(window, true)` → verify `mode == ManagedWindowMode::Floating`, `!window_has_drag_preview(window)`, and `remembered_floating_state.is_none()`.

**Tests:**
- `session::tests::tiled_drag_preview_leaves_stored_session_record_unchanged`
- `state::tests::tiled_drag_preview_transitions_cleanly_to_fullscreen_and_floating`

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema session::`
- `cargo test --bin tema state::`
- `cargo test --bin tema`

**Commit:** `Add tests for TiledDragPreview session preservation and mode transitions`
