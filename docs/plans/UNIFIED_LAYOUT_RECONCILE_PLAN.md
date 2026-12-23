# Unified `Phase::Layout` Reconciliation Plan

Unify `publish_workspace_state_changed`, `ClientManagerAction::PublishWorkspaceStateChanged`, `ClientManagerAction::WorkspaceStateChanged`, `ClientManagerAction::LayerShellLayoutChanged`, `ClientAction::WorkspaceStateChanged`, and `ClientAction::RefreshLayerSurfaces` into a single coalesced `Phase::Layout` pass driven by `State::pending_layout` (`PendingLayoutReconcile`) and `ClientManagerAction::ReconcileLayout`. Instead of running `relayout_dirty_workspaces()`, `idle_inhibit::refresh()`, focus refreshes, output redraw requests, and `XwaylandAction::Reconfigure` multiple times mid-tick or once per Wayland client, `EventHandling` actions record dirty layout flags on `State` and queue one coalesced `ClientManagerAction::ReconcileLayout` in `Phase::Layout`. When `Phase::Layout` runs on settled tick state, `ClientManager` reconciles the workspace/layer layout, focus, IPC, session store, idle inhibit, output redraws, Xwayland reconfigure, and per-client toplevel/layer/output/workspace sync in one pass.

## Prerequisites

- Base branch: `wip` (at or after `c24978a`, which includes the 4-phase `Runner` scheduler and `ManagedWindowMode::TiledDragPreview`).
- Working tree must be clean for all files listed in this plan (leave the user's uncommitted `config.toml.example` untouched).
- All existing unit tests pass (`cargo test --bin tema`).

## Read first

- `src/state.rs` — `State` struct definition (around lines 1218–1500).
- `src/clients.rs` — `ClientManagerAction` (lines 204–320), `ClientManager::process` (lines 835–875), `ClientAction` (lines 1270–1410), `reconfigure_mapped_toplevels` (lines 3486–3505), `Client::process` (lines 4480–4530), and `phase_routing_tests` (lines 9070–9240).
- `src/wayland_objects/ext_workspace_manager_v1.rs` — `publish_workspace_state_changed` (lines 29–52) and `ExtWorkspaceManagerV1::on(Commit)` (line 277).
- `src/wayland_objects/xdg_surface.rs` — `relayout_after_constraint_change` (lines 1897–1915) and `set_min_size_defers_workspace_relayout_to_client_manager` (lines 4470–4490).
- `src/config.rs` — `publish_workspace_outputs` / `move_focused_window_to_workspace` (lines 2440–2535) and tests (lines 4555, 5561, 5694).
- `src/drm.rs` — `publish_completed_workspace_transitions` (line 9819) and tests (lines 16210, 16539).
- `src/input/gesture.rs` — lines 420, 548.
- `src/output_management.rs` — lines 303, 431.
- `src/wayland_objects/zwlr_foreign_toplevel_handle_v1.rs` — lines 155–185, 220.

## What it is, and what it is not

- **What works when done:**
  - `State` holds `pub(crate) pending_layout: PendingLayoutReconcile` (`workspace`, `layer_shell`, `refresh_focus`, `affected_outputs`), populated via `State::schedule_workspace_reconcile`, `State::schedule_layer_shell_reconcile`, and `State::schedule_workspace_publish`.
  - All three helpers enqueue a single coalesced `ClientManagerAction::ReconcileLayout` in `Phase::Layout`.
  - `ClientManager::reconcile_layout` runs once per tick in `Phase::Layout`:
    1. Drains `state.take_pending_layout_reconcile()`.
    2. If `pending.layer_shell`: calls `ensure_layer_surface_output_assignments(state)` so newly created or reassigned layer surfaces with `requested_output_id == None` have their output assigned before workspace usable bounds are computed.
    3. Runs `state.relayout_dirty_workspaces()` once (+ `kick_visual_animation_pump` if any window opened).
    4. If `pending.refresh_focus`: runs per-seat `refresh_pointer_focus_only`, `keep_or_restore_keyboard_focus`, and `recheck_pointer_capture`.
    5. If `!affected_outputs.is_empty()`: sorts, dedups, and calls `request_outputs(...)` (which queues into `Phase::Present`).
    6. If `workspace`: calls `ipc::mark_dirty` and `session::note_window_changed`.
    7. Calls `idle_inhibit::refresh` once.
    8. Fans out `ClientAction::ReconcileLayout { workspace, layer_shell }` once per client, so each client runs `reconfigure_mapped_toplevels_for_client` **at most once** even when both workspace and layer-shell changed in the same tick.
    9. Dispatches `XwaylandAction::Reconfigure` once (instead of once per Wayland client).
  - `ClientManagerAction::{PublishWorkspaceStateChanged, WorkspaceStateChanged, LayerShellLayoutChanged}`, `ClientAction::{WorkspaceStateChanged, RefreshLayerSurfaces}`, and `ext_workspace_manager_v1::publish_workspace_state_changed` are deleted.
- **What is out of scope:**
  - `ClientManagerAction::TiledResizeStep { roots }` and `ClientAction::ReconfigureToplevelsForRoots { roots }` stay separate by design (fast-path per-motion resize of only the 1–2 resized subtrees without IPC/session/idle/protocol fan-out).
  - `ClientAction::OutputStateChanged` and `ClientAction::OutputRemoved` keep their existing direct handling.

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D1 | `PendingLayoutReconcile` lives on `State` (`pub(crate) pending_layout: PendingLayoutReconcile`) and is drained atomically at the start of `ClientManager::reconcile_layout`. If a re-entrant handler schedules another reconcile during the pass, it sets fresh flags and queues a new `ClientManagerAction::ReconcileLayout`. |
| D2 | `ClientManagerAction::ReconcileLayout` has `phase() == Phase::Layout` and `coalesce() == true`. `ClientAction::ReconcileLayout { workspace, layer_shell }` has `phase() == Phase::Layout` and `coalesce() == false` (because `ClientManager` fans it out at most once per `ReconcileLayout` pass with the merged `(workspace, layer_shell)` flags). |
| D3 | `move_focused_window_to_workspace` (`src/config.rs:2519–2529`) schedules `schedule_workspace_publish` and then calls `set_keyboard_focus(root)`. When `ReconcileLayout` runs in `Phase::Layout`, `keep_or_restore_keyboard_focus` sees `root` is usable on the newly active workspace and keeps it focused, then `recheck_pointer_capture` runs against the updated layout and pointer focus. |
| D4 | `Client::test_reconfigure_mapped_toplevels` (and `OutputStateChanged` / `OutputRemoved`) continue to call `Client::reconfigure_mapped_toplevels` (which runs `relayout_dirty_workspaces()` + `XwaylandAction::Reconfigure`), while `ClientAction::ReconcileLayout` calls `Client::reconfigure_mapped_toplevels_for_client` (skipping those two already-run global steps). |
| D5 | `TiledResizeStep` / `ReconfigureToplevelsForRoots` remain untouched as the narrow tiled-resize fast path. |
| D6 | `ClientManagerAction::OutputStateChanged` stays in `Phase::EventHandling`; `ReconcileLayout` runs in `Phase::Layout` immediately afterwards and refreshes surface outputs against the settled layout. |

## Versions

No new dependencies.

## Dependency graph

```
Phase 1 (PendingLayoutReconcile on State + ClientManagerAction/ClientAction::ReconcileLayout)
   │
   ▼
Phase 2 (Migrate all WorkspaceStateChanged & LayerShellLayoutChanged callers + remove old variants)
   │
   ▼
Phase 3 (Migrate publish_workspace_state_changed & PublishWorkspaceStateChanged + remove old path)
   │
   ▼
Phase 4 (Deduplicate per-client reconfigure_mapped_toplevels + unified Phase::Layout integration tests)
```

Phases run sequentially (`1 → 2 → 3 → 4`).

---

## Phase 1: Add `PendingLayoutReconcile` and `ReconcileLayout` actions

**Goal:** Add `PendingLayoutReconcile` and its scheduling helpers to `State`, and add `ClientManagerAction::ReconcileLayout` and `ClientAction::ReconcileLayout` alongside the existing actions (additive, zero behavior change yet).

**Edit:**
- `src/state.rs`
- `src/clients.rs`
- `src/wayland_objects/zwlr_layer_surface_v1.rs`

**Contracts:**

In `src/state.rs`:

```rust
/// Coalesced layout reconciliation work accumulated during `Phase::EventHandling`
/// and drained once in `Phase::Layout` by `ClientManagerAction::ReconcileLayout`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PendingLayoutReconcile {
    pub workspace: bool,
    pub layer_shell: bool,
    pub refresh_focus: bool,
    pub affected_outputs: Vec<OutputId>,
}

impl PendingLayoutReconcile {
    pub(crate) fn is_empty(&self) -> bool {
        !self.workspace
            && !self.layer_shell
            && !self.refresh_focus
            && self.affected_outputs.is_empty()
    }
}
```

Add field `pub(crate) pending_layout: PendingLayoutReconcile` to `State` (initialized with `PendingLayoutReconcile::default()` in `State::new` at `src/state.rs:1455`) and methods on `State` (using `crate::runner::Dispatcher` matching existing `State` methods):

```rust
impl State {
    pub(crate) fn schedule_workspace_reconcile(
        &mut self,
        dispatcher: &mut crate::runner::Dispatcher,
    ) {
        self.pending_layout.workspace = true;
        dispatcher.dispatch(crate::clients::ClientManagerAction::ReconcileLayout);
    }

    pub(crate) fn schedule_layer_shell_reconcile(
        &mut self,
        dispatcher: &mut crate::runner::Dispatcher,
    ) {
        self.pending_layout.layer_shell = true;
        dispatcher.dispatch(crate::clients::ClientManagerAction::ReconcileLayout);
    }

    pub(crate) fn schedule_workspace_publish(
        &mut self,
        dispatcher: &mut crate::runner::Dispatcher,
        affected_outputs: impl IntoIterator<Item = OutputId>,
    ) {
        self.pending_layout.workspace = true;
        self.pending_layout.refresh_focus = true;
        self.pending_layout.affected_outputs.extend(affected_outputs);
        dispatcher.dispatch(crate::clients::ClientManagerAction::ReconcileLayout);
    }

    pub(crate) fn take_pending_layout_reconcile(&mut self) -> PendingLayoutReconcile {
        std::mem::take(&mut self.pending_layout)
    }
}
```

In `src/wayland_objects/zwlr_layer_surface_v1.rs`:

```rust
pub(crate) fn ensure_layer_surface_output_assignments(state: &mut State) {
    let layer_surfaces: Vec<_> = state.layer_surface_objects.iter().copied().collect();
    for layer_surface in layer_surfaces {
        if layer_surface.exists(state) {
            layer_surface.ensure_output_assignment(state);
        }
    }
}
```

In `src/clients.rs`:
- Add `ClientManagerAction::ReconcileLayout` (`Phase::Layout`, `coalesce() == true`).
- Add `ClientAction::ReconcileLayout { workspace: bool, layer_shell: bool }` (`Phase::Layout`, `coalesce() == false`).
- Extract shared helper `fn reconcile_layout_with_clients(clients: impl IntoIterator<Item = ClientId>, state: &mut State, dispatcher: &mut Dispatcher)` and test entry point:
  ```rust
  #[cfg(test)]
  pub(crate) fn reconcile_layout_for_tests(state: &mut State, dispatcher: &mut Dispatcher) {
      reconcile_layout_with_clients(std::iter::empty(), state, dispatcher);
  }
  ```
- In `ClientManager::process`, `ReconcileLayout` calls `reconcile_layout_with_clients(self.set.iter().copied(), state, dispatcher)`.
- `reconcile_layout_with_clients` executes in exact order:
  1. `let mut pending = state.take_pending_layout_reconcile();`
  2. If `pending.is_empty()`, return immediately.
  3. If `pending.layer_shell`: call `crate::wayland_objects::zwlr_layer_surface_v1::ensure_layer_surface_output_assignments(state);` so layer surfaces with `requested_output_id == None` have their output assigned before `relayout_dirty_workspaces()` computes usable workspace bounds.
  4. `let opened = state.relayout_dirty_workspaces();`
     If `!opened.is_empty()`, call `crate::drm::kick_visual_animation_pump(dispatcher)`.
  5. If `pending.refresh_focus`:
     For each `seat` in `state.seats.ids()`:
     - `crate::input::focus::refresh_pointer_focus_only(state, dispatcher, seat);`
     - `crate::input::focus::keep_or_restore_keyboard_focus(state, dispatcher, seat);`
     - `crate::input::pointer_lock::recheck_pointer_capture(state, dispatcher, seat);`
  6. If `!pending.affected_outputs.is_empty()`:
     `pending.affected_outputs.sort_unstable();`
     `pending.affected_outputs.dedup();`
     `crate::drm::request_outputs(state, pending.affected_outputs.iter().copied(), dispatcher);`
  7. If `pending.workspace`:
     `crate::ipc::mark_dirty(state, dispatcher);`
     `crate::session::note_window_changed(state, dispatcher);`
  8. `crate::idle_inhibit::refresh(state, dispatcher, std::time::Instant::now());`
  9. If `pending.workspace || pending.layer_shell`:
     For each `client_id` in `clients`:
     `dispatcher.dispatch_to(client_id, ClientAction::ReconcileLayout { workspace: pending.workspace, layer_shell: pending.layer_shell });`
     `dispatcher.dispatch(crate::xwayland::XwaylandAction::Reconfigure);`
- In `Client::process`, handle `ClientAction::ReconcileLayout { workspace, layer_shell }`:
  - If `layer_shell`: `relayout_client_layer_surfaces(self, state, &mut dispatcher);`
  - If `workspace || layer_shell`: `self.reconfigure_mapped_toplevels(state, &mut dispatcher);` *(Phase 4 removes the redundant per-client relayout/Xwayland dispatch)*
  - If `workspace`:
    `self.refresh_surface_outputs(state, &mut dispatcher);`
    `self.refresh_workspace_protocols(state, &mut dispatcher);`

**Steps:**
1. Add `PendingLayoutReconcile`, `State::pending_layout`, and the 4 `State` methods in `src/state.rs`.
2. Add `ensure_layer_surface_output_assignments` in `src/wayland_objects/zwlr_layer_surface_v1.rs`.
3. Add `ClientManagerAction::ReconcileLayout`, `ClientAction::ReconcileLayout`, `reconcile_layout_with_clients`, `reconcile_layout_for_tests`, and their `ModelAction` + `process` arms in `src/clients.rs`.
4. Add unit tests in `src/clients.rs` verifying `schedule_*` coalesces into 1 `ClientManagerAction::ReconcileLayout` in `Phase::Layout`, merges `workspace` + `layer_shell` + `refresh_focus` + `affected_outputs`, and drains cleanly via `reconcile_layout_for_tests`.

**Tests (in `src/clients.rs`):**
- `reconcile_layout_coalesces_and_merges_pending_flags`: calling `schedule_workspace_reconcile`, `schedule_layer_shell_reconcile`, and `schedule_workspace_publish` in one tick queues exactly 1 `ClientManagerAction::ReconcileLayout` in `Phase::Layout`, merges `workspace == true`, `layer_shell == true`, `refresh_focus == true`, and all outputs, and calling `reconcile_layout_for_tests` drains `state.pending_layout` back to `is_empty()`.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema clients::`
- `cargo test --bin tema`

**Commit:** `Add PendingLayoutReconcile and unified ReconcileLayout actions`

---

## Phase 2: Migrate `WorkspaceStateChanged` and `LayerShellLayoutChanged` callers and remove old variants

**Goal:** Replace every `ClientManagerAction::WorkspaceStateChanged` and `ClientManagerAction::LayerShellLayoutChanged` dispatch with `state.schedule_workspace_reconcile(dispatcher)` / `state.schedule_layer_shell_reconcile(dispatcher)` and delete the superseded action variants.

**Edit:**
- `src/clients.rs`
- `src/config.rs`
- `src/drm.rs`
- `src/input/focus.rs`
- `src/input/grab.rs`
- `src/input/toplevel_drag.rs`
- `src/ipc/server.rs`
- `src/runner.rs`
- `src/seat.rs`
- `src/wayland_objects/ext_workspace_manager_v1.rs`
- `src/wayland_objects/wl_surface.rs`
- `src/wayland_objects/xdg_activation_v1.rs`
- `src/wayland_objects/xdg_surface.rs`
- `src/wayland_objects/zwlr_foreign_toplevel_handle_v1.rs`
- `src/wayland_objects/zwlr_layer_surface_v1.rs`
- `src/window.rs`
- `src/xwayland/xwm/window.rs`

**Steps:**
1. Replace all 23 production dispatches of `ClientManagerAction::WorkspaceStateChanged` with `state.schedule_workspace_reconcile(dispatcher)` (or `ctx.state.schedule_workspace_reconcile(ctx.dispatcher)` in `xwayland/xwm/window.rs`).
2. Replace all 5 production dispatches of `ClientManagerAction::LayerShellLayoutChanged` (`src/wayland_objects/wl_surface.rs:4736,5084`, `src/wayland_objects/zwlr_layer_surface_v1.rs:829,855,1537`) with `state.schedule_layer_shell_reconcile(dispatcher)`.
3. Delete `ClientManagerAction::WorkspaceStateChanged`, `ClientManagerAction::LayerShellLayoutChanged`, `ClientAction::WorkspaceStateChanged`, and `ClientAction::RefreshLayerSurfaces` (plus their `ModelAction` and `process` arms, and update the doc comment at `src/clients.rs:286`).
4. Update the unit tests that dispatched or asserted on the deleted variants:
   - `src/ipc/server.rs:548-550`: replace `fixture.dispatcher.dispatch(ClientManagerAction::WorkspaceStateChanged)` with `fixture.state.schedule_workspace_reconcile(&mut fixture.dispatcher)` (so `pending_layout.workspace` is `true` when `drain` runs `ClientManager::process(ReconcileLayout)`).
   - `src/clients.rs:9075-9145` (`workspace_state_changed_coalesces_in_layout_phase`): update to test `ClientManagerAction::ReconcileLayout` coalescing in `Phase::Layout`.
   - `src/clients.rs:9146-9239` (`client_layout_and_flush_actions_route_to_expected_phases`): replace `ClientAction::WorkspaceStateChanged` and `ClientAction::RefreshLayerSurfaces` dispatches with `ClientAction::ReconcileLayout { workspace: true, layer_shell: true }`, verify `test_queued_phase` is `Some(Phase::Layout)`, and assert that `FlushCommitQueues` coalesces to 1 per client while `ReconcileLayout` does not coalesce (per D2).
   - `src/config.rs:4557`, `src/drm.rs:16234,16551,16591,16607`, `src/input/focus.rs:2277`, `src/runner.rs:1844-1875`, `src/seat.rs:8881`, `src/wayland_objects/wl_surface.rs:6331,7356,8232,8336,8385`, `src/wayland_objects/xdg_activation_v1.rs:355`, `src/wayland_objects/xdg_surface.rs:4585`, `src/wayland_objects/zwlr_layer_surface_v1.rs:2536`, `src/window.rs:393`: update to assert on `ClientManagerAction::ReconcileLayout` and `state.pending_layout.workspace` / `state.pending_layout.layer_shell`.

**Tests:**
- All updated existing tests pass without weakening any assertion (tests that asserted workspace change now assert both `ReconcileLayout` queued AND `state.pending_layout.workspace`; layer tests assert `ReconcileLayout` queued AND `state.pending_layout.layer_shell`; negative tests like `tiled_resize_step_dispatches_narrow_action` and `destroying_the_toplevel_releases_both_maps` assert `!has_queued(ReconcileLayout)`).

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema`

**Commit:** `Migrate WorkspaceStateChanged and LayerShellLayoutChanged to ReconcileLayout`

---

## Phase 3: Migrate `publish_workspace_state_changed` and `PublishWorkspaceStateChanged`

**Goal:** Replace `publish_workspace_state_changed` and `ClientManagerAction::PublishWorkspaceStateChanged` with `state.schedule_workspace_publish(dispatcher, affected_outputs)` so workspace publication runs once in `Phase::Layout` instead of synchronously mid-tick.

**Edit:**
- `src/clients.rs`
- `src/config.rs`
- `src/drm.rs`
- `src/input/gesture.rs`
- `src/output_management.rs`
- `src/wayland_objects/ext_workspace_manager_v1.rs`
- `src/wayland_objects/xdg_surface.rs`
- `src/wayland_objects/zwlr_foreign_toplevel_handle_v1.rs`

**Steps:**
1. Replace all 8 direct calls to `publish_workspace_state_changed(state, dispatcher, affected_outputs)` (`src/config.rs:2453`, `src/drm.rs:9819`, `src/input/gesture.rs:420,548`, `src/output_management.rs:303,431`, `src/wayland_objects/ext_workspace_manager_v1.rs:277`, `src/wayland_objects/zwlr_foreign_toplevel_handle_v1.rs:160`) with `state.schedule_workspace_publish(dispatcher, affected_outputs)`.
2. In `src/wayland_objects/xdg_surface.rs:1914` (`relayout_after_constraint_change`), replace `dispatcher.dispatch(ClientManagerAction::PublishWorkspaceStateChanged { affected_outputs })` with `state.schedule_workspace_publish(dispatcher, affected_outputs)`.
3. Delete `ClientManagerAction::PublishWorkspaceStateChanged` (and the `publish_workspace_state_changed` import at `src/clients.rs:51`) and `pub fn publish_workspace_state_changed` (from `src/wayland_objects/ext_workspace_manager_v1.rs`, along with now-unused imports).
4. In `src/input/gesture.rs:546-554` (`settle_tracked_swipe`, `Dropped` arm), replace lines 547–553 with `let outputs = state.workspace_group_output_ids(group_id); state.schedule_workspace_publish(dispatcher, outputs);` (removing the redundant `request_outputs` call).
5. In `src/config.rs:2510-2530` (`move_focused_window_to_workspace`), remove the redundant synchronous `recheck_pointer_capture(state, dispatcher, seat)` at line 2529 (since `ReconcileLayout` runs `recheck_pointer_capture` against the updated layout and pointer focus in `Phase::Layout`) and update the comment at lines 2510–2512.
6. In `src/wayland_objects/zwlr_foreign_toplevel_handle_v1.rs:156-183` (`activate`), when `state.activate_workspace(workspace_id)` succeeds, call `let opened = state.relayout_dirty_workspaces(); if !opened.is_empty() { crate::drm::kick_visual_animation_pump(dispatcher); }` before `state.schedule_workspace_publish(dispatcher, affected_outputs)` so `root_surface_surface_bounds_global` on line 177 sees up-to-date bounds and open animations still get kicked.
7. Update the unit tests that checked synchronous `request_outputs` or `PublishWorkspaceStateChanged`:
   - `src/wayland_objects/xdg_surface.rs:4477` (`set_min_size_defers_workspace_relayout_to_client_manager`): assert `ClientManagerAction::ReconcileLayout` queued and `state.pending_layout.affected_outputs == vec![output_id]` and `state.pending_layout.workspace && state.pending_layout.refresh_focus`.
   - `src/config.rs:5561` (`workspace_index_slides_within_the_active_output_group`): call `crate::clients::reconcile_layout_for_tests(&mut state, &mut dispatcher)` after `execute_action` and then assert `output_frame_requested(&dispatcher, left)` and `!output_frame_requested(&dispatcher, right)`.
   - `src/config.rs:5694` (`move_to_workspace_publishes_the_source_and_destination_outputs`): attach a buffer (`surface.ref_mut(&mut state).test_map(...)`) so `keyboard_focus_is_usable` holds across `ReconcileLayout`, call `crate::clients::reconcile_layout_for_tests(&mut state, &mut dispatcher)` after `execute_action`, and assert `keyboard_surface(&state) == Some(surface)`, `output_frame_requested(&dispatcher, left)`, and `output_frame_requested(&dispatcher, right)`.
   - `src/drm.rs:16539` (`completion_publishes_once_and_output_local_kicks_do_not_double_advance`): verify `ReconcileLayout` is queued and `state.pending_layout.affected_outputs` contains `output_id` (note: line 16588 `queues_animation_frame` already passes before reconciliation via `publish_animation_damage`); call `crate::clients::reconcile_layout_for_tests(&mut state, &mut dispatcher)` before the second `advance_and_schedule` so `state.pending_layout.is_empty()` is also verified.
   - Remove the `PublishWorkspaceStateChanged` assertion from `src/clients.rs:9120`.

**Tests:**
- All updated unit tests in `xdg_surface.rs`, `config.rs`, `drm.rs`, `clients.rs`, `gesture.rs`, `output_management.rs`, and `capture.rs` pass.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema`

**Commit:** `Unify publish_workspace_state_changed into Phase::Layout ReconcileLayout`

---

## Phase 4: Deduplicate per-client reconfigure work and add end-to-end layout tests

**Goal:** Avoid running `relayout_dirty_workspaces()` and `XwaylandAction::Reconfigure` once per Wayland client during `ReconcileLayout`, and add end-to-end tests verifying single-pass layout reconciliation and `move_focused_window_to_workspace` focus preservation.

**Edit:**
- `src/clients.rs`
- `src/config.rs`

**Steps:**
1. In `src/clients.rs`, split `reconfigure_mapped_toplevels` into:
   - `fn reconfigure_mapped_toplevels_for_client(&mut self, state: &mut State, dispatcher: &mut ClientDispatcher)`: iterates `state.xdg_toplevels_of_client(self.id)` and calls `self.reconfigure_mapped_toplevel(...)` (no `relayout_dirty_workspaces()`, no `XwaylandAction::Reconfigure`).
   - `fn reconfigure_mapped_toplevels(&mut self, state: &mut State, dispatcher: &mut ClientDispatcher)`: runs `relayout_dirty_workspaces()` (+ `kick_visual_animation_pump` if opened), calls `self.reconfigure_mapped_toplevels_for_client(state, dispatcher)`, and dispatches `XwaylandAction::Reconfigure` (kept for `OutputStateChanged`, `OutputRemoved`, and `test_reconfigure_mapped_toplevels`).
   - Update `Client::process(ClientAction::ReconcileLayout { workspace, layer_shell })` to call `self.reconfigure_mapped_toplevels_for_client(state, &mut dispatcher)` instead of `self.reconfigure_mapped_toplevels(...)`.
2. Add integration tests:
   - `src/clients.rs`: `reconcile_layout_runs_once_for_combined_workspace_and_layer_changes` — schedule workspace reconcile, layer-shell reconcile, and workspace publish (with duplicate outputs) in one tick, run `ClientManager::process(ReconcileLayout)` with 2 clients, and verify:
     - each client receives exactly 1 `ClientAction::ReconcileLayout { workspace: true, layer_shell: true }`,
     - `XwaylandAction::Reconfigure` is queued exactly once,
     - each deduplicated output receives `OutputSchedulerAction::RequestFrame` once,
     - `state.pending_layout.is_empty()` afterwards.
   - `src/config.rs`: `move_focused_window_to_workspace_keeps_focus_after_reconcile_layout` — set up a mapped window with a committed buffer (non-empty `logical_size` so `keyboard_focus_is_usable` holds), execute `MoveToWorkspace`, run `crate::clients::reconcile_layout_for_tests(&mut state, &mut dispatcher)`, and verify keyboard focus remains on the moved window.

**Tests:**
- `clients::phase_routing_tests::reconcile_layout_runs_once_for_combined_workspace_and_layer_changes`
- `config::tests::move_focused_window_to_workspace_keeps_focus_after_reconcile_layout`

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema clients::`
- `cargo test --bin tema config::`
- `cargo test --bin tema`

**Commit:** `Deduplicate per-client reconfigure in ReconcileLayout and add integration tests`
