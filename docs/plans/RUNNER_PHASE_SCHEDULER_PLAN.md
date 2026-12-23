# 4-Phase Runner Scheduler Plan

Introduce a 4-phase priority scheduler (`EventHandling → Layout → Flush → Present`) and opt-in per-phase action coalescing in `src/runner.rs`, replacing the single flat FIFO `VecDeque<AnyAction>` in `Dispatcher`. Every `Model::Action` implements `ModelAction` so routing (`phase()`) and deduplication (`coalesce_key()`) live on the action type itself rather than being duplicated across call sites. Layout reconciliation (`WorkspaceStateChanged`, `LayerShellLayoutChanged`, `TiledResizeStep`, `XwaylandAction::Reconfigure`, etc.) runs in `Phase::Layout`, coalesced Wayland socket flushes (`ClientAction::Flush`) run in `Phase::Flush`, and frame scheduling / rendering (`DrmAction::RenderFrame`, `OutputSchedulerAction::RequestFrame` / `Fired`, `VisualAnimationPumpAction::Kick` / `KickOutput`) runs in `Phase::Present`, ensuring frames always render against settled tick state and client sockets flush with minimal latency.

## Prerequisites

- Base branch: `wip` (at or after `f4e1a68`).
- Working tree must be clean for all files listed in this plan (leave the user's uncommitted `config.toml.example` untouched).
- All existing unit tests pass (`cargo test --bin tema`).

## Read first

- `src/runner.rs` — `Dispatcher` (lines 189–480), `Redispatcher` (lines 482–566), `Runner` (lines 660–840), `AnyAction` / `Model` (lines 842–978), `shutdown_tests` (lines 1042–1224).
- `src/clients.rs` — `ClientManagerAction` (lines 204–300), `ClientManager::process` (lines 819–863), `ClientAction` (lines 1132–1360), `Client::process` (lines 4479–4849).
- `src/xwayland/mod.rs` — `XwaylandAction` (lines 98–154).
- `src/drm.rs` — `DrmAction` (lines 9340–9360), `VisualAnimationPumpAction` (lines 9362–9368), `VisualAnimationPump` / `DrmOutputModel` (lines 9613–9845).
- `src/scheduler/output_scheduler.rs` — `OutputSchedulerAction` (lines 106–135).

## What it is, and what it is not

- **What works when done:**
  - `Dispatcher` maintains 4 FIFO queues indexed by `Phase` (`EventHandling = 0`, `Layout = 1`, `Flush = 2`, `Present = 3`).
  - `Runner::run` always pops the next action from the highest-priority (lowest-numbered) non-empty phase; if a later phase enqueues work into an earlier phase, the runner drains the earlier phase before proceeding or calling `IoUringAction::WaitForCompletion`.
  - Every `Model::Action` implements `ModelAction` (`phase()` defaults to `Phase::EventHandling`, `coalesce_key()` defaults to `None`), so `Dispatcher::dispatch`, `Dispatcher::dispatch_to`, `Redispatcher::to`, and `Redispatcher::to_instance` automatically route and coalesce actions without call-site changes.
  - Layout actions (`WorkspaceStateChanged`, `PublishWorkspaceStateChanged`, `TiledResizeStep`, `LayerShellLayoutChanged`, `RefreshLayerSurfaces`, `ReconfigureToplevelsForRoots`, `FlushCommitQueues`, `FlushDeferredResizeConfigure`, `XwaylandAction::Reconfigure`) run in `Phase::Layout`, with duplicate `WorkspaceStateChanged`, `LayerShellLayoutChanged`, `RefreshLayerSurfaces`, `FlushCommitQueues`, and `XwaylandAction::Reconfigure` coalesced per tick.
  - `ClientAction::Flush` runs in `Phase::Flush` (before `Present` for low input-to-client latency, and re-drained after `Present` if `render_frame` queues frame callbacks or buffer releases).
  - `DrmAction::RenderFrame`, `OutputSchedulerAction::RequestFrame` / `Fired`, and `VisualAnimationPumpAction::Kick` / `KickOutput` run in `Phase::Present`, with duplicate `VisualAnimationPumpAction::Kick` coalesced per tick.
- **What is out of scope:**
  - Splitting `WorkspaceStateChanged` into finer-grained dirty bits per subsystem or per client (can be done later if profiling ever warrants it).
  - Changing how `Client::outbox.flush_scheduled` works (it stays intact alongside `Phase::Flush`).
  - Changing `IoUringAction` batching or shutdown phase ordering (`Runner::run` still drains all queued phases before advancing shutdown stages or calling `IoUringAction::WaitForCompletion`).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D1 | 4 phases in strict priority order: `EventHandling (0) → Layout (1) → Flush (2) → Present (3)`. `Flush` precedes `Present` so input/configures reach clients before `render_frame` runs; `Present`-queued `Flush` (frame callbacks, buffer releases) still drains before `IoUringAction::WaitForCompletion` because the runner loops back to the lowest non-empty phase. |
| D2 | Action routing and coalescing live on `trait ModelAction` (supertrait of `Model::Action`), not at call sites. `AnyAction::from<T: 'static>` keeps defaulting to `Phase::EventHandling` / `coalesce_key: None` so test-only `Redispatcher::to_any(AnyAction::from)` usages in `src/x11/` remain untouched. |
| D3 | Coalescing uses `ModelAction::coalesce(&self) -> bool` (default `false`), extracting the enum discriminant tag via a zero-dependency no-op `DiscriminantHasher` into `BTreeSet<(ActionId, u64)>` on `Dispatcher`. Dispatching a coalesced variant while `(action.id, tag)` is in `coalesced` drops the duplicate in O(log N) / single-leaf time; popping or taking the action removes it from `coalesced`. |
| D4 | `DrmAction::FlipComplete`, `DrmAction::FlipWatchdog`, `OutputSchedulerAction::FrameCompleted`, `SessionChanged`, `Disarm`, `Restored`, and `Stop` remain in `Phase::EventHandling` so page-flip completions and lifecycle transitions settle before layout and rendering. |
| D5 | `ClientAction::Close` already flushes the client outbox synchronously before closing the fd (`src/clients.rs:4844-4847`), so `send_wl_display_error` remains safe with `ClientAction::Flush` in `Phase::Flush`. |

## Versions

No new dependencies.

## Dependency graph

```
Phase 1 (Runner 4-phase queues + ModelAction trait across all models)
   │
   ├──► Phase 2 (Layout + Flush phase routing & coalescing)
   │       │
   │       ▼
   └──► Phase 3 (Present phase routing, coalescing & end-to-end 4-phase tests)
```

Phases run sequentially (`1 → 2 → 3`). Phase 1 is purely structural/behavior-preserving (all actions remain `Phase::EventHandling` with `coalesce_key() -> None`), Phase 2 enables `Phase::Layout` and `Phase::Flush`, and Phase 3 enables `Phase::Present` and adds full 4-phase integration tests.

---

## Phase 1: Add `Phase`, `ModelAction`, 4-phase `Dispatcher` queues, and coalescing

**Goal:** Replace `Dispatcher`'s single `VecDeque` with a 4-phase priority queue and add the `ModelAction` trait to every `Model::Action` type with default `Phase::EventHandling` / `coalesce_key() -> None` so existing behavior is preserved.

**Edit:**
- `src/runner.rs`
- `src/capture_dmabuf.rs`
- `src/clients.rs`
- `src/commit_gate.rs`
- `src/config.rs`
- `src/content_type_timer.rs`
- `src/dbus.rs`
- `src/drm.rs`
- `src/io_uring/model.rs`
- `src/ipc/connection.rs`
- `src/ipc/server.rs`
- `src/libinput.rs`
- `src/process/manager.rs`
- `src/scheduler/idle_scheduler.rs`
- `src/scheduler/output_scheduler.rs`
- `src/session_store/model.rs`
- `src/signals.rs`
- `src/sync.rs`
- `src/udev.rs`
- `src/xwayland/mod.rs`

**Contracts:**

In `src/runner.rs`:

```rust
/// Execution priority phase for queued model actions.
///
/// The runner always drains the lowest-numbered non-empty phase before
/// advancing to the next phase or sleeping in `IoUringAction::WaitForCompletion`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(usize)]
pub enum Phase {
    EventHandling = 0,
    Layout = 1,
    Flush = 2,
    Present = 3,
}

impl Phase {
    pub const COUNT: usize = 4;
}

/// Scheduling metadata implemented by every [`Model::Action`].
pub trait ModelAction: Sized + 'static {
    /// Phase in which this action should be processed.
    fn phase(&self) -> Phase {
        Phase::EventHandling
    }

    /// When `true`, at most one queued action with the same `(ActionId, variant)`
    /// is kept in [`Self::phase`]; later duplicates are dropped until popped.
    fn coalesce(&self) -> bool {
        false
    }
}

#[derive(Default)]
struct DiscriminantHasher(u64);

impl DiscriminantHasher {
    #[inline]
    fn mix(&mut self, value: u64) {
        // Odd multiplier: bijective on a single write and safe across multiple writes.
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(0x517cc1b727220a95);
    }
}

impl std::hash::Hasher for DiscriminantHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.mix(u64::from(b));
        }
    }

    fn write_u8(&mut self, i: u8) { self.mix(u64::from(i)); }
    fn write_u16(&mut self, i: u16) { self.mix(u64::from(i)); }
    fn write_u32(&mut self, i: u32) { self.mix(u64::from(i)); }
    fn write_u64(&mut self, i: u64) { self.mix(i); }
    fn write_usize(&mut self, i: usize) { self.mix(i as u64); }
    fn write_i8(&mut self, i: i8) { self.mix(i as u64); }
    fn write_i16(&mut self, i: i16) { self.mix(i as u64); }
    fn write_i32(&mut self, i: i32) { self.mix(i as u64); }
    fn write_i64(&mut self, i: i64) { self.mix(i as u64); }
    fn write_isize(&mut self, i: isize) { self.mix(i as u64); }
}

fn discriminant_tag<A>(v: &A) -> u64 {
    use std::hash::Hash;
    let mut hasher = DiscriminantHasher::default();
    std::mem::discriminant(v).hash(&mut hasher);
    std::hash::Hasher::finish(&hasher)
}
```

Update `Model` in `src/runner.rs`:

```rust
pub trait Model
where
    Self: Sized + 'static,
{
    type Action: ModelAction;
    const START: Option<Self::Action> = None;
    const STOP: Option<Self::Action> = None;

    fn process(
        &mut self,
        state: &mut State,
        action: Self::Action,
        dispatcher: &mut Dispatcher,
    ) -> Result<()>;
}
```

Update `AnyAction` in `src/runner.rs`:

```rust
pub struct AnyAction {
    id: ActionId,
    ptr: Box<dyn Any>,
    phase: Phase,
    coalesce_tag: Option<u64>,
    /// For printing/debug purpose only
    type_name: &'static str,
}
```

Constructors on `AnyAction`:
- `AnyAction::empty()` sets `phase: Phase::EventHandling, coalesce_tag: None`.
- `AnyAction::from<T: 'static>(v: T)` keeps its existing signature and sets `phase: Phase::EventHandling, coalesce_tag: None` (required for non-`ModelAction` test events in `src/x11/`).
- `pub fn from_action<A: ModelAction>(v: A) -> Self`: asserts `TypeId::of::<A>() != TypeId::of::<AnyAction>()`, reads `phase = v.phase()` and `coalesce_tag = v.coalesce().then(|| discriminant_tag(&v))`, and boxes `v`.
- `pub fn from_id<I>(id: I, v: <I::Model as Model>::Action) -> Self where I: ModelInstanceId`: reads `phase = v.phase()` and `coalesce_tag = v.coalesce().then(|| discriminant_tag(&v))`.

Update `Dispatcher` in `src/runner.rs`:
- Replace `queue: VecDeque<AnyAction>` with `queues: [VecDeque<AnyAction>; Phase::COUNT]` and add `coalesced: BTreeSet<(ActionId, u64)>`.
- `Default::default()` initializes `queues: std::array::from_fn(|_| VecDeque::with_capacity(256))` and `coalesced: BTreeSet::new()`.
- Add private helpers:
  ```rust
  fn push_action(&mut self, action: AnyAction) {
      if let Some(tag) = action.coalesce_tag {
          if !self.coalesced.insert((action.id, tag)) {
              return;
          }
      }
      self.queues[action.phase as usize].push_back(action);
  }

  fn pop_next(&mut self) -> Option<AnyAction> {
      for queue in &mut self.queues {
          if let Some(action) = queue.pop_front() {
              if let Some(tag) = action.coalesce_tag {
                  self.coalesced.remove(&(action.id, tag));
              }
              return Some(action);
          }
      }
      None
  }
  ```
- `pub fn dispatch<A: ModelAction>(&mut self, action: A)` calls `self.push_action(AnyAction::from_action(action))`.
- `pub fn dispatch_to<I: ModelInstanceId>(&mut self, id: I, action: <I::Model as Model>::Action)` calls `self.push_action(AnyAction::from_id(id, action))`.
- `pub fn redispatch_to<R: 'static>(&mut self, redispatcher: Redispatcher<R>, action: R)` calls `self.push_action(action)`.
- `Redispatcher::to<T: Model>` uses `AnyAction::from_action(callback(result))`.
- `Redispatcher::to_instance<I>` uses `AnyAction::from_id(id, callback(result))`.
- `Runner::run` changes `while let Some(action) = dispatcher.queue.pop_front()` to `while let Some(action) = dispatcher.pop_next()`.

Update `#[cfg(test)] impl Dispatcher` helpers in `src/runner.rs`:
- `test_has_queued_action`, `test_for_each_queued_action`, `test_matching_actions_for`, `test_has_queued_action_for`, `test_count_queued_action`, and `test_queued_positions` iterate `self.queues.iter().flat_map(|q| q.iter())` (so `test_queued_positions` returns indexes in exact runner execution order across phases).
- `test_take_actions_for` and `test_take_queued_actions` iterate each queue in `&mut self.queues` in phase order, rebuilding each queue in place while preserving `phase` and `coalesce_tag` on kept `AnyAction` entries, and removing `(action.id, tag)` from `self.coalesced` for every taken action.
- Add `#[cfg(test)] pub(crate) fn test_queued_phase<T: 'static>(&self, predicate: impl Fn(&T) -> bool) -> Option<Phase>` returning the `Phase` of the first matching queued action.

**Steps:**
1. Add `Phase` and `ModelAction` in `src/runner.rs`, update `Model`, `AnyAction`, `Dispatcher`, `Redispatcher`, `Runner::run`, and the `#[cfg(test)]` helpers on `Dispatcher` per the contracts above.
2. Add default `impl ModelAction for <Action> {}` for every existing `Model::Action` type in the 20 files listed in **Edit**:
   - `src/runner.rs`: `BackendAction`, `FrontendAction`, `shutdown_tests::ProbeAction` (and in `test_take_queued_actions_leaves_the_other_actions_queued`, either use two local test action types implementing `ModelAction` or `#[cfg(test)] impl ModelAction for u32 {}` / `String {}` — prefer local `struct NumAction(u32)` / `struct TextAction(&'static str)` so primitives don't pollute `ModelAction`).
   - `src/capture_dmabuf.rs`: `CaptureFenceWaiterAction`
   - `src/clients.rs`: `ClientManagerAction`, `ClientAction`, `ClientReaderAction`, `BoomAction` (under `#[cfg(test)]`)
   - `src/commit_gate.rs`: `CommitGateAction`
   - `src/config.rs`: `ConfigWatcherAction`
   - `src/content_type_timer.rs`: `ContentTypeTimerAction`
   - `src/dbus.rs`: `DbusAction`, `DbusReaderAction`
   - `src/drm.rs`: `DrmReaderAction`, `VisualAnimationPumpAction`, `DrmAction`
   - `src/io_uring/model.rs`: `IoUringAction`
   - `src/ipc/connection.rs`: `IpcConnectionAction`
   - `src/ipc/server.rs`: `IpcServerAction`
   - `src/libinput.rs`: `LibinputAction`
   - `src/process/manager.rs`: `ProcessManagerAction`, `ProbeAction` (under `#[cfg(test)]`)
   - `src/scheduler/idle_scheduler.rs`: `IdleSchedulerAction`
   - `src/scheduler/output_scheduler.rs`: `OutputSchedulerAction`
   - `src/session_store/model.rs`: `SessionStoreAction`
   - `src/signals.rs`: `SignalAction`
   - `src/sync.rs`: `AcquireReadyWaiterAction`
   - `src/udev.rs`: `UdevAction`
   - `src/xwayland/mod.rs`: `XwaylandAction`
3. Add a `#[cfg(test)] mod phase_tests` in `src/runner.rs` covering all Phase 1 tests below.

**Tests (in `src/runner.rs`):**
- `phases_drain_in_strict_priority_order`: enqueue `Present`, `Flush`, `Layout`, `EventHandling` (in reverse order) and verify `Runner::run` executes `EventHandling → Layout → Flush → Present`, preserving FIFO order within each phase.
- `reentrant_higher_priority_phase_preempts_lower_phases`: a `Layout` action dispatches an `EventHandling` action while `Flush` and `Present` are already queued; verify the newly enqueued `EventHandling` action runs before `Flush` and `Present`.
- `present_enqueued_flush_runs_before_shutdown_or_wait`: a `Present` action dispatches a `Flush` action and requests shutdown; verify the `Flush` action executes before `Runner::run` exits.
- `coalesce_key_deduplicates_per_action_id_and_key`: dispatching the same coalesced action twice queues only one; dispatching with a different key or different `ModelInstanceId` queues both; dispatching again after `pop_next` queues a fresh copy.
- `redispatcher_routes_to_action_phase`: `Redispatcher::to` and `Redispatcher::to_instance` enqueue into the action's declared `Phase`.
- `test_queued_positions_follows_phase_priority_order`: verify `test_queued_positions` reports indexes matching `EventHandling → Layout → Flush → Present` order.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema runner::`
- `cargo test --bin tema`

**Commit:** `Add 4-phase priority scheduler and ModelAction trait to Runner`

---

## Phase 2: Route `Layout` and `Flush` actions and enable layout coalescing

**Goal:** Route workspace/layout reconciliation actions to `Phase::Layout` (with coalescing for idempotent broadcast actions) and `ClientAction::Flush` to `Phase::Flush`.

**Edit:**
- `src/clients.rs`
- `src/xwayland/mod.rs`

**Contracts:**

In `src/clients.rs`:

```rust
impl ModelAction for ClientManagerAction {
    fn phase(&self) -> Phase {
        match self {
            Self::PublishWorkspaceStateChanged { .. }
            | Self::WorkspaceStateChanged
            | Self::TiledResizeStep { .. }
            | Self::LayerShellLayoutChanged => Phase::Layout,
            _ => Phase::EventHandling,
        }
    }

    fn coalesce(&self) -> bool {
        matches!(self, Self::WorkspaceStateChanged | Self::LayerShellLayoutChanged)
    }
}

impl ModelAction for ClientAction {
    fn phase(&self) -> Phase {
        match self {
            Self::WorkspaceStateChanged
            | Self::RefreshLayerSurfaces
            | Self::ReconfigureToplevelsForRoots { .. }
            | Self::FlushCommitQueues
            | Self::FlushDeferredResizeConfigure { .. } => Phase::Layout,
            Self::Flush => Phase::Flush,
            _ => Phase::EventHandling,
        }
    }

    fn coalesce(&self) -> bool {
        matches!(
            self,
            Self::WorkspaceStateChanged | Self::RefreshLayerSurfaces | Self::FlushCommitQueues
        )
    }
}
```

In `src/xwayland/mod.rs` (note: `src/xwayland/mod.rs:63` already defines a private `enum Phase`, so qualify `crate::runner::Phase` to avoid a name collision):

```rust
impl ModelAction for XwaylandAction {
    fn phase(&self) -> crate::runner::Phase {
        match self {
            Self::Reconfigure => crate::runner::Phase::Layout,
            _ => crate::runner::Phase::EventHandling,
        }
    }

    fn coalesce(&self) -> bool {
        matches!(self, Self::Reconfigure)
    }
}
```

**Steps:**
1. Update `impl ModelAction for ClientManagerAction` and `impl ModelAction for ClientAction` in `src/clients.rs` per the contracts above.
2. Update `impl ModelAction for XwaylandAction` in `src/xwayland/mod.rs` per the contract above.
3. Add unit tests verifying phase assignment and coalescing for `ClientManagerAction`, `ClientAction`, and `XwaylandAction`.

**Tests:**
- `src/clients.rs`:
  - `workspace_state_changed_coalesces_in_layout_phase`: dispatching `ClientManagerAction::WorkspaceStateChanged` three times leaves 1 queued action in `Phase::Layout`; `LayerShellLayoutChanged` coalesces independently (`Some(1)` vs `Some(0)`).
  - `client_layout_and_flush_actions_route_to_expected_phases`: verify `ClientAction::WorkspaceStateChanged`, `RefreshLayerSurfaces`, `FlushCommitQueues`, `ReconfigureToplevelsForRoots`, `FlushDeferredResizeConfigure` route to `Phase::Layout` (and coalesce per client id for the keyed variants, without coalescing across different `ClientId`s), `ClientAction::Flush` routes to `Phase::Flush`, and `ClientAction::Close` / `SeatEvent` stay in `Phase::EventHandling`.
- `src/xwayland/mod.rs`:
  - `xwayland_reconfigure_coalesces_in_layout_phase`: dispatching `XwaylandAction::Reconfigure` twice leaves 1 queued action in `Phase::Layout`, while `XwaylandAction::SetEnabled` stays in `Phase::EventHandling`.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema clients::`
- `cargo test --bin tema xwayland::`
- `cargo test --bin tema`

**Commit:** `Route layout and client flush actions to Runner Layout and Flush phases`

---

## Phase 3: Route `Present` actions and add 4-phase integration tests

**Goal:** Route frame-scheduling, animation-pump, and DRM render actions to `Phase::Present` so rendering always runs after `EventHandling`, `Layout`, and `Flush`, and verify end-to-end 4-phase scheduling with integration tests.

**Edit:**
- `src/drm.rs`
- `src/scheduler/output_scheduler.rs`
- `src/runner.rs`

**Contracts:**

In `src/drm.rs`:

```rust
impl ModelAction for DrmAction {
    fn phase(&self) -> Phase {
        match self {
            Self::RenderFrame { .. } => Phase::Present,
            Self::Start
            | Self::FlipComplete { .. }
            | Self::FlipWatchdog
            | Self::SessionChanged { .. }
            | Self::SyncPower
            | Self::Stop => Phase::EventHandling,
        }
    }
}

impl ModelAction for VisualAnimationPumpAction {
    fn phase(&self) -> Phase {
        match self {
            Self::Kick | Self::KickOutput { .. } => Phase::Present,
            Self::Start | Self::Stop => Phase::EventHandling,
        }
    }

    fn coalesce(&self) -> bool {
        matches!(self, Self::Kick)
    }
}
```

In `src/scheduler/output_scheduler.rs`:

```rust
impl ModelAction for OutputSchedulerAction {
    fn phase(&self) -> Phase {
        match self {
            Self::RequestFrame { .. } | Self::Fired => Phase::Present,
            Self::Start
            | Self::Arm
            | Self::RenderAttempted { .. }
            | Self::ScheduleAnimation { .. }
            | Self::PipelineBlocked { .. }
            | Self::FrameCompleted(_)
            | Self::ModeUpdated
            | Self::SessionChanged { .. }
            | Self::Disarm
            | Self::Restored
            | Self::Failed { .. }
            | Self::Stop => Phase::EventHandling,
        }
    }
}
```

**Steps:**
1. Update `impl ModelAction for DrmAction` and `impl ModelAction for VisualAnimationPumpAction` in `src/drm.rs` per the contracts above.
2. Update `impl ModelAction for OutputSchedulerAction` in `src/scheduler/output_scheduler.rs` per the contract above.
3. Add unit tests in `src/drm.rs` and `src/scheduler/output_scheduler.rs` verifying phase routing and `VisualAnimationPumpAction::Kick` coalescing.
4. Add an integration test `real_compositor_actions_order_event_layout_flush_present` in `src/runner.rs` (`phase_tests`) verifying that even if `DrmAction::RenderFrame` and `OutputSchedulerAction::RequestFrame` are dispatched before `ClientAction::Flush`, `ClientManagerAction::WorkspaceStateChanged`, and `ClientAction::Close`, both `test_queued_positions` and `dispatcher.pop_next()` drain order place `EventHandling` first, then `Layout`, then `Flush`, then `Present`.

**Tests:**
- `src/drm.rs`:
  - `drm_and_animation_pump_action_phases_and_kick_coalescing`: verify `DrmAction::RenderFrame` is `Phase::Present`, `FlipComplete` / `FlipWatchdog` / `SessionChanged` / `SyncPower` are `Phase::EventHandling`, `VisualAnimationPumpAction::Kick` coalesces in `Phase::Present`, and `KickOutput` is `Phase::Present` without coalescing.
- `src/scheduler/output_scheduler.rs`:
  - `output_scheduler_action_phases`: verify `RequestFrame` and `Fired` are `Phase::Present`, while `FrameCompleted`, `ScheduleAnimation`, `RenderAttempted`, `SessionChanged`, `Disarm`, `Restored`, `ModeUpdated`, `Arm`, `Failed`, `Stop` are `Phase::EventHandling`.
- `src/runner.rs`:
  - `real_compositor_actions_order_event_layout_flush_present`: enqueue `DrmAction::RenderFrame`, `OutputSchedulerAction::RequestFrame`, `ClientAction::Flush`, `ClientManagerAction::WorkspaceStateChanged`, and `ClientAction::Close` (in reverse phase order) into a `Dispatcher` and verify both `test_queued_positions` and `dispatcher.pop_next()` order them `Close (EventHandling) < WorkspaceStateChanged (Layout) < Flush (Flush) < RenderFrame (Present) < RequestFrame (Present)`.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema drm::`
- `cargo test --bin tema scheduler::`
- `cargo test --bin tema runner::`
- `cargo test --bin tema`

**Commit:** `Route DRM render, output scheduler, and animation pump actions to Runner Present phase`
