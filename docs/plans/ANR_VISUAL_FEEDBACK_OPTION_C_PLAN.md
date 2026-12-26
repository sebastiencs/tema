# ANR Visual Feedback (Option C) Plan

Add three cohesive visual cues for unresponsive (ANR) windows matching Option C of `anr_busy_dimming_mockups.html`:
1. Override the seat pointer cursor to `wait` / `watch` while hovering an unresponsive window (restoring normal cursor on leave, pong, wait, or close).
2. Apply a subtle linear dim + desaturation (`brightness ≈ 0.76, saturation ≈ 0.45`) to surfaces of unresponsive windows via `ColorTransformResult::with_post_linear_matrix` (works across GLES, Vulkan, and AMDGPU with zero shader changes).
3. Render a click-through frosted `"Not responding"` pill with an animated amber spinner dot anchored to the top-right corner of any visible unresponsive window in `tema-shell` (visible on the hung window's top-right corner while ANR is active, and hidden when the window is on an inactive workspace or ANR clears).

## Prerequisites

- M2 (ANR detection + `tema-shell` ANR modal) merged on `wip`.
- No new Cargo dependencies.

## Read first

- `src/anr.rs` (lines 1–330)
- `src/seat.rs` (lines 425–455, 1565–1605, 2930–2985) & `src/cursor.rs` (lines 215–240)
- `src/wayland_objects/wl_pointer.rs` (lines 175–240) & `src/wayland_objects/wp_cursor_shape_device_v1.rs` (lines 65–105)
- `src/drm.rs` (lines 1180–1205, 12565–12880, 14360–14535, 14925–14960) & `src/color/transform.rs` (lines 50–105)
- `crates/tema-ipc/src/lib.rs` (lines 175–190, 260–355)
- `crates/tema-shell/src/ui/anr_modal.rs`, `crates/tema-shell/src/ui/mod.rs`, `crates/tema-shell/src/bin/tema-shell.rs` (around `ScreenshotCountdownSurface` L1750–1810, `LayerClosed` L9314, `LayerConfigure` L9845, `OutputRemoved` L10106, `SurfaceScale`/`PreferredScale` L10428, `BufferRelease` L10639/11269, `FrameDone` L15060, GPU recreate L8260/13811/16538, shutdown L16825/16847, and `sync_anr_modal` L4758)

## What it is, and what it is not

**What works when done:**
- Hovering over an unresponsive window (Wayland or XWayland) overrides the pointer cursor to `["wait", "watch", "clock"]`; client `wl_pointer.set_cursor` / `wp_cursor_shape_device_v1.set_shape` requests from that client are ignored while hovering the unresponsive window; moving off the window (including onto empty desktop) or exiting ANR restores the normal cursor cleanly and requests an output repaint.
- Surfaces belonging to an unresponsive window are composited with a subtle linear dim + desaturation 3×3 matrix (composed cleanly after any color-management / night-light transform), tracked in `SceneItemState.anr_dim` so incremental damage repaints the window immediately on ANR enter/exit.
- `tema-shell` displays a click-through (`set_input_region(&[])`) `Top`-layer frosted `"Not responding"` pill with an animated amber spinner dot in the top-right corner of the visible unresponsive window (using output-local `tema_ipc::Window.rect`), automatically updating if the window moves/resizes and hiding when the window is on an inactive workspace or when ANR clears.

**Out of scope:**
- Changing ANR timeout or `wait_window` snooze semantics.
- Multiple simultaneous corner pills (showing the badge for the first visible unresponsive window on an active workspace keeps `tema-shell` surface management simple and clean).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| Option C | User selected Option C from `anr_busy_dimming_mockups.html`: busy `wait` cursor + subtle window dimming/desaturation + click-through corner `"Not responding"` pill. |
| Zero Shader Changes | Dimming + desaturation uses `ColorTransformResult::with_post_linear_matrix` (Rec. 709 linear luma blend × 0.76 brightness) so all 3 GPU backends work identically. |
| Badge Alongside Modal | The corner pill is anchored to the hung window's top-right corner while the ANR modal is screen-centered, so both remain visible together (and if another modal like Polkit/Pinentry defers the ANR modal, the corner pill still clearly marks the hung window). |

## Versions

No new dependencies.

## Phase dependency graph

```
Phase 1 (Busy wait/watch cursor on unresponsive windows)  ──┐
                                                             ├──► Done
Phase 2 (Subtle linear dim + desaturation on ANR windows) ──┤
                                                             │
Phase 3 (tema-shell click-through "Not responding" pill)  ──┘
```

- **Phase 3** touches only `crates/tema-shell/` and is **100% disjoint** from Phases 1 & 2 (can run in parallel).
- **Phase 1** and **Phase 2** share `src/anr.rs`, so run Phase 1 → Phase 2 sequentially while Phase 3 runs in parallel.

| Phase | Files touched |
|---|---|
| Phase 1 | `src/anr.rs`, `src/seat.rs`, `src/wayland_objects/wl_pointer.rs`, `src/wayland_objects/wp_cursor_shape_device_v1.rs` |
| Phase 2 | `src/anr.rs`, `src/drm.rs`, `src/drm/render_planner.rs`, `src/drm/overlay_alloc.rs` |
| Phase 3 | `crates/tema-shell/src/ui/anr_badge.rs` (create), `crates/tema-shell/src/ui/mod.rs`, `crates/tema-shell/src/bin/tema-shell.rs` |

---

## Phase 1: Busy `wait`/`watch` cursor override on unresponsive windows

**Goal:** Show the compositor `["wait", "watch", "clock"]` cursor whenever a seat's pointer hovers over an unresponsive window, and restore normal cursor handling when leaving (including onto empty desktop) or when ANR clears.

**Edit:**
- `src/anr.rs`
- `src/seat.rs`
- `src/wayland_objects/wl_pointer.rs`
- `src/wayland_objects/wp_cursor_shape_device_v1.rs`

### Contracts

In `src/anr.rs`:
```rust
pub(crate) const ANR_BUSY_CURSOR_ICONS: &[&str] = &["wait", "watch", "clock"];

pub(crate) fn is_window_unresponsive(state: &State, window: WindowId) -> bool {
    state.anr.unresponsive.contains_key(&window)
}

pub(crate) fn is_surface_unresponsive(state: &State, surface: Resolved<WlSurfaceId>) -> bool
```
(`is_surface_unresponsive` resolves `state.root_surface_for_surface(surface).unwrap_or(surface)` -> `state.window_for_root(root)` -> `is_window_unresponsive`.)

In `src/seat.rs`:
```rust
/// Apply or clear the compositor ANR busy cursor for `seat` based on whether its
/// current pointer focus belongs to an unresponsive window.
pub(crate) fn sync_anr_pointer_cursor(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
)
```

### Steps

1. In `src/anr.rs`:
   - Add `ANR_BUSY_CURSOR_ICONS`, `is_window_unresponsive`, and `is_surface_unresponsive`.
   - Whenever `state.anr.unresponsive` changes (`on_timer_fired` when `moved_any`, `finish_pong` when `unresponsive_changed`, `wait_window` when `unresponsive_removed`, and `kill_window` using `let unresponsive_removed = remove_window(state, window);` when `unresponsive_removed`): for each `seat` in `state.seats.ids()`, call `crate::seat::sync_anr_pointer_cursor(state, dispatcher, seat)`.
2. In `src/seat.rs`:
   - Implement `sync_anr_pointer_cursor(state, dispatcher, seat)`:
     - Skip if `state.seats[seat].pointer_interactive_grab.is_some()` or `state.session_lock.input_gated()`.
     - Check if `state.seats[seat].pointer_focus` targets a surface where `crate::anr::is_surface_unresponsive(state, focus.target.surface)` is true.
     - If true:
       - Record `previous_cursor_owner = visible_cursor_owner_client(state, seat)`.
       - Call `state.seats[seat].set_compositor_named_cursor(crate::anr::ANR_BUSY_CURSOR_ICONS)`.
       - If changed: if `let Some(prev) = previous_cursor_owner`, dispatch `ClientAction::RefreshSurfaceOutputs`, and call `request_outputs_for_points(state, [state.seats[seat].pointer_position()], dispatcher)`.
     - If false and the seat currently shows the compositor ANR busy cursor (`matches!(state.seats[seat].visible_cursor_source(), Some(CursorSourceRef::Named { owner_client_id: None, name, .. }) if crate::anr::ANR_BUSY_CURSOR_ICONS.contains(&name))`):
       - If `state.seats[seat].pointer_focus.is_none()`: apply `decoration_hover_cursor_icon_names(state, seat)` via `set_compositor_named_cursor(icons)` if `Some`, otherwise call `state.seats[seat].reset_default_cursor()` (NOT `set_default_cursor()`, which is a no-op while `CursorOwner::Compositor` is active!).
       - If `state.seats[seat].pointer_focus.is_some()`: call `state.seats[seat].reset_default_cursor()`.
       - Call `request_outputs_for_points(state, [state.seats[seat].pointer_position()], dispatcher)`.
   - Call `sync_anr_pointer_cursor(state, dispatcher, seat)` at the end of `refresh_pointer_focus_at` (`src/seat.rs:2977`, which all pointer motion, button, and `refresh_pointer_focus` paths flow through).
3. In `src/wayland_objects/wl_pointer.rs` (`SetCursor`) and `src/wayland_objects/wp_cursor_shape_device_v1.rs` (`SetShape`):
   - In `wl_pointer.rs` (`SetCursor`): before applying a client cursor change on `seat`, if `state.seats[seat].pointer_focus.is_some_and(|f| crate::anr::is_surface_unresponsive(state, f.target.surface))`, return `Ok(())` so the busy cursor stays active until ANR clears.
   - In `wp_cursor_shape_device_v1.rs` (`SetShape`): **after** `cursor_icon_names(shape, version)` validation (`L81–89`, so invalid shapes still raise `InvalidShape` protocol errors), if `state.seats[seat].pointer_focus.is_some_and(|f| crate::anr::is_surface_unresponsive(state, f.target.surface))`, return `Ok(())`.

### Tests

1. `src/seat.rs`: `anr_unresponsive_window_overrides_pointer_cursor_to_wait_and_restores_on_leave_and_pong` (tests hovering unresponsive window -> `wait` cursor, leaving onto empty desktop -> resets to `default`, and `on_wayland_pong` -> resets to `default`).

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema anr -- --test-threads=8 && cargo test --bin tema seat:: -- --test-threads=8
```

**Commit:** `anr,seat: show busy wait cursor while hovering unresponsive windows`

---

## Phase 2: Subtle linear dim + desaturation on unresponsive window surfaces

**Goal:** Dim and partially desaturate unresponsive window surfaces (`brightness 0.76, saturation 0.45`) using `ColorTransformResult::with_post_linear_matrix`, track `anr_dim` in `SceneItemState` for immediate incremental damage repaints, and request output redraws on ANR state transitions.

**Edit:**
- `src/anr.rs`
- `src/drm.rs`
- `src/drm/render_planner.rs`
- `src/drm/overlay_alloc.rs`

### Contracts

In `src/anr.rs`:
```rust
/// Linear-light 3×3 matrix combining ~24% dimming (`0.76`) and ~55% Rec. 709
/// desaturation (`sat = 0.45`, luma weights `0.2126, 0.7152, 0.0722`).
pub(crate) const ANR_DIM_DESAT_MATRIX: [[f64; 3]; 3] = [
    [0.76 * (0.45 + 0.55 * 0.2126), 0.76 * (0.55 * 0.7152), 0.76 * (0.55 * 0.0722)],
    [0.76 * (0.55 * 0.2126), 0.76 * (0.45 + 0.55 * 0.7152), 0.76 * (0.55 * 0.0722)],
    [0.76 * (0.55 * 0.2126), 0.76 * (0.55 * 0.7152), 0.76 * (0.45 + 0.55 * 0.0722)],
];
```

In `src/drm.rs`:
- Add `anr_dim: bool` to `SceneItemState` (`L1183–1199`) so per-surface state-diff damage detects ANR enter/exit immediately even when the hung client commits no new buffers.
- Add `anr_dim: bool` parameter to `push_scene_items_from_snapshots` (`L12568`) and `push_scene_items_from_snapshots_with` (`L12684`).

### Steps

1. In `src/anr.rs`:
   - Add `ANR_DIM_DESAT_MATRIX` and `request_all_outputs_redraw(state: &mut State, dispatcher: &mut Dispatcher)` which collects all enabled `OutputId`s into a `Vec<OutputId>` and calls `crate::drm::request_outputs(state, outputs, dispatcher)` (avoiding simultaneous borrows of `state`).
   - Call `request_all_outputs_redraw(state, dispatcher)` whenever `unresponsive` changes (`on_timer_fired` when `moved_any`, `finish_pong` when `unresponsive_changed`, `wait_window` when `unresponsive_removed`, and `kill_window` when `unresponsive_removed`).
2. In `src/drm.rs`, `src/drm/render_planner.rs`, and `src/drm/overlay_alloc.rs`:
   - Add `anr_dim: bool` to `SceneItemState` (initializing `anr_dim: false` in non-window/test `SceneItemState` literals in `src/drm.rs`, `src/drm/render_planner.rs:796`, and `src/drm/overlay_alloc.rs:416`).
   - In `src/drm/render_planner.rs:713–722` (field-by-field `SceneItemState` diff): add `|| current.state.anr_dim != previous.anr_dim` so ANR enter/exit immediately damages the window even when the hung client commits no new buffers!
   - Add `anr_dim: bool` to `push_scene_items_from_snapshots` and `push_scene_items_from_snapshots_with`:
     - At window surface call sites (`src/drm.rs:14936` for window root surfaces using `root_surface`, and `src/drm.rs:14366` for popups using `popup.surface`): compute `let anr_dim = crate::anr::is_surface_unresponsive(state, ...);` **before** split-borrowing `(&mut state.objects, &mut state.drm)`.
     - Pass `false` at the other 4 non-window production sites (`src/drm.rs:8951, 11382, 13122, 14430`) and update the 9 test callers (`src/drm.rs:16528, 19100, 21123, 21152, 21280, 21312, 21346, 21381, 21460`).
   - Inside `push_scene_items_from_snapshots_with` (`L12781`), compose:
     ```rust
     let color_result = if anr_dim {
         color_result.with_post_linear_matrix(
             output_color.map_or(
                 crate::color::TransferFunction::Gamma22,
                 |o| o.transfer_function(),
             ),
             Some(crate::anr::ANR_DIM_DESAT_MATRIX),
         )
     } else {
         color_result
     };
     ```
     and store `anr_dim` on `SceneItemState`.

### Tests

1. `src/anr.rs`: `anr_dim_desat_matrix_preserves_neutral_gray_luminance_at_76_percent` (verifies `[1, 1, 1] -> [0.76, 0.76, 0.76]` and reduces chroma on saturated red `[1, 0, 0]`).
2. `src/drm.rs`: `anr_unresponsive_surface_receives_dim_desat_color_transform_and_marks_scene_state`.

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema anr -- --test-threads=8 && cargo test --bin tema drm:: -- --test-threads=8
```

**Commit:** `drm,anr: apply subtle linear dim and desaturation to unresponsive windows`

---

## Phase 3: Click-through frosted `"Not responding"` corner pill in `tema-shell` *(Parallel with Phases 1–2)*

**Goal:** Render a click-through `Top`-layer frosted `"Not responding"` pill with an animated amber spinner dot anchored to the top-right corner of a visible unresponsive window in `tema-shell`.

**Edit:**
- `crates/tema-shell/src/ui/anr_badge.rs` (create)
- `crates/tema-shell/src/ui/mod.rs`
- `crates/tema-shell/src/bin/tema-shell.rs`

### Contracts

In `crates/tema-shell/src/ui/anr_badge.rs`:
```rust
pub const ANR_BADGE_LOGICAL_W: u32 = 136;
pub const ANR_BADGE_LOGICAL_H: u32 = 28;
pub const ANR_BADGE_INSET_X: i32 = 12;
pub const ANR_BADGE_INSET_Y: i32 = 12;

pub struct AnrBadgeView {
    last_layout: LayoutOutput,
}

impl AnrBadgeView {
    pub fn new() -> Self
    pub fn layout(
        &mut self,
        config: &ShellConfig,
        width: f32,
        height: f32,
        scale: f32,
        elapsed_secs: f32,
        text: &mut TextEngine,
    )
    pub fn last_layout(&self) -> &LayoutOutput
}

/// Compute `(output_name, left_margin, top_margin)` for the top-right corner badge
/// of the first visible unresponsive window on an active workspace (returning `None`
/// if no unresponsive window has a visible rect on an active workspace).
/// Note: `tema_ipc::Window.rect` is ALREADY output-local (`src/ipc/snapshot.rs:209`),
/// `tema_ipc::Window.workspace` is `Option<String>` matching `tema_ipc::Workspace.id`,
/// and `tema_ipc::Window.output` is `Option<String>`.
pub fn badge_placement_for_anr(
    anr_windows: &[tema_ipc::AnrWindow],
    windows: &[tema_ipc::Window],
    workspaces: &[tema_ipc::Workspace],
) -> Option<(Option<String>, i32, i32)>
```

### Steps

1. Create `crates/tema-shell/src/ui/anr_badge.rs` and export from `crates/tema-shell/src/ui/mod.rs`:
   - `AnrBadgeView::layout`: renders a frosted dark rounded pill (`radius = height * 0.5`, translucent dark fill `rgba(18, 26, 32, 0.90)` with subtle amber border `rgba(230, 169, 92, 0.50)`), an animated amber pulsing/orbiting spinner indicator on the left (driven by `elapsed_secs`), and `"Not responding"` text in warm amber (`#f6c884`).
   - `badge_placement_for_anr`: finds the first `anr_win` whose matching `tema_ipc::Window` (by `id == anr_win.window_id`) has `win.workspace.as_deref() == Some(ws.id.as_str())` for an `active == true` `tema_ipc::Workspace` and has `rect: Some(r)`:
     - Because `r.x`/`r.y` are already output-local and `r.width` is `u32`, compute:
       - `left = (r.x + r.width as i32 - ANR_BADGE_LOGICAL_W as i32 - ANR_BADGE_INSET_X).max(0)`
       - `top = (r.y + ANR_BADGE_INSET_Y).max(0)`
     - Resolve `out_name = win.output.clone().or_else(|| ws.outputs.first().cloned())` and return `Some((out_name, left, top))`.
2. In `crates/tema-shell/src/bin/tema-shell.rs`:
   - Add `AnrBadgeSurface` (mirroring `ScreenshotCountdownSurface`: `ids`, `output_id`, `output_name: Option<String>`, `margins: (i32, i32)`, `configured`, `scale_120`, `targets`, `swapchain`, `swapchain_generation`, `view: AnrBadgeView`, `started_at: Instant`, `frame_pending: bool`, `dirty: bool`).
   - Resolve `output_name: Option<&str>` -> `output_id: Option<u32>` via `output_name.and_then(|name| bars.iter().find(|b| b.output_name.as_deref() == Some(name)).map(|b| b.output_id))`.
   - Create as `zwlr_layer_shell_v1::LAYER_TOP`, namespace `"tema-shell-anr-badge"`, `Anchor::TOP | Anchor::LEFT`, `exclusive_zone = -1`, `KB_NONE`, `client.set_input_region(ids.surface_id, &[])` (100% click-through!).
   - In `sync_anr_badge(...)`:
     - Show whenever `badge_placement_for_anr(&tema.anr_windows, &tema.windows, &tema.workspaces)` returns `Some((out_name, left, top))` (shown alongside the centered `anr_modal` so the hung window's corner is clearly marked!).
     - If already open on the same `output_name` and margins changed: call `client.set_layer_margins(ids.layer_surface_id, top, 0, 0, left)`, update `badge.margins = (left, top)`, and if `badge.configured.is_some()` re-present via `present_anr_badge(...)` (if not yet configured, `LayerConfigure` will commit the queued margins).
     - If `output_name` changed or placement is `None`: destroy cleanly (`cleanup_anr_badge`).
   - Wire `anr_badge` into all `tema-shell.rs` lifecycle sites (mirroring `screenshot_countdown`):
     - IPC updates (`Anr`, `Windows`, `Workspaces` -> call `sync_anr_badge`)
     - `LayerClosed`, `LayerConfigure`, `OutputRemoved`, `SurfaceScale`/`PreferredScale`, `BufferRelease` (re-presenting when `badge.dirty` is true after `acquire_gpu_slot` returns `Ok(None)`), `FrameDone` (driving smooth monitor-rate animation via `request_frame` while visible), GPU loss/recreation, and shutdown cleanup.

### Tests

1. `crates/tema-shell/src/ui/anr_badge.rs`:
   - `anr_badge_layout_fits_within_logical_bounds`
   - `badge_placement_uses_output_local_rect_and_skips_inactive_workspace`

### Done when

```bash
cargo fmt -- --check && cargo test -p tema-shell -- --test-threads=8
```

**Commit:** `tema-shell: add click-through frosted Not responding corner pill for ANR windows`
