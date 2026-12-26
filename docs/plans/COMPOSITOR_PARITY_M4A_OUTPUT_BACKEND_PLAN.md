# M4a: Output Backend Abstraction Plan *(Behavior-Preserving Refactor)*

Decouple logical `Output`, `OutputScheduler`, and output-action dispatch from hardcoded physical DRM CRTC assumptions so M4b can plug in virtual/headless outputs cleanly without touching 24k LOC in one milestone. All existing physical DRM behavior and tests remain unchanged.

## Prerequisites

- Design doc: `docs/designs/COMPOSITOR_PARITY_DESIGN.md` (M4a, hard refactor boundary).
- Branch `parity-m1-m8` (Wave 1 M1/M2/M3/M8 merged).
- No new Cargo dependencies.

## Read first

- `src/state.rs` (lines 150–165, 305–345, 410–530, 800–860, 6000–6045, 6120–6190, 6265–6295, 6355–6620)
- `src/test_support.rs` (lines 165–205)
- `src/capture.rs` (lines 855–885) & `src/capture_dmabuf.rs` (lines 215–265)
- `src/dmabuf_feedback.rs` (lines 125–150) & `src/wayland_objects/zwp_linux_dmabuf_feedback_v1.rs` (lines 365–390)
- `src/drm/render_planner.rs` (lines 10–100, 480–520)
- `src/scheduler/output_scheduler.rs` (lines 75–180, 380–440, 640–710)
- `src/dbus.rs` (lines 2445–2465)
- `src/output_power.rs` (lines 15–50)
- `src/udev.rs` (lines 500–690, 710–760, 1005–1030)
- `src/drm.rs` (lines 9155–9210, 9540–9565, 11555–11625, 13720–13755)

## What it is, and what it is not

**What works when done:**
- `Output` stores `pub backend: OutputBackend` (initially `OutputBackend::Drm { drm_id: DrmId, crtc_id: u32 }`), replacing separate `backend: BackendOutputRef` + `drm_crtc_id: u32` fields.
- All non-DRM subsystems (`capture.rs`, `capture_dmabuf.rs`, `dmabuf_feedback.rs`, `udev.rs`, `drm.rs`, `drm/render_planner.rs`) read `output.drm_id()` / `output.drm_ref()` / `output.backend_ref()` / `state.output_drm_ref(output_id)` instead of direct `.backend.drm_id` / `.drm_crtc_id` field accesses, handling `None` cleanly.
- `OutputScheduler` no longer holds `drm_id: DrmId` and routes render/session/watchdog/power actions through backend-aware dispatch helpers.
- 100% behavior-preserving: all existing tests pass without modification to runtime semantics, and zero dead helpers are introduced.

**Out of scope:**
- Virtual/headless output backend implementation, offscreen `OutputPipelineCore` render planning, synthetic vblank timer, KDL/IPC virtual output commands (M4b).
- Output mirroring (M5).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| Refactor Boundary | End M4a right after the behavior-preserving abstraction so the compiler and existing tests verify the real API before drafting M4b. |
| Minimal Test Churn | Keep `BackendOutputRef`, `Output::new(backend: BackendOutputRef, drm_crtc_id: u32, ...)`, and `test_support::test_output(backend: BackendOutputRef, drm_crtc_id: u32, ...)` signatures intact so 39 existing test files do not churn unnecessarily. |

## Versions

No new dependencies.

## Phase dependency graph

```
Phase 1 (OutputBackend enum + migrate direct .backend.drm_id / .drm_crtc_id reads)
   └──► Phase 2 (Decouple OutputScheduler & output-action dispatch from DrmId/DrmAction)
```

| Phase | Files touched |
|---|---|
| Phase 1 | `src/state.rs`, `src/test_support.rs`, `src/capture.rs`, `src/capture_dmabuf.rs`, `src/dmabuf_feedback.rs`, `src/udev.rs`, `src/drm.rs`, `src/drm/render_planner.rs` |
| Phase 2 | `src/state.rs`, `src/scheduler/output_scheduler.rs`, `src/drm.rs`, `src/output_power.rs`, `src/udev.rs`, `src/dbus.rs` |

---

## Phase 1: Introduce `OutputBackend` on `Output` & migrate direct DRM field reads

**Goal:** Replace `Output::{backend: BackendOutputRef, drm_crtc_id: u32}` with `OutputBackend::Drm { drm_id, crtc_id }` and migrate all direct `.backend.drm_id` / `.drm_crtc_id` / `OutputLayoutEntry.backend` reads to option-returning accessors.

**Edit:**
- `src/state.rs`
- `src/test_support.rs`
- `src/capture.rs`
- `src/capture_dmabuf.rs`
- `src/dmabuf_feedback.rs`
- `src/udev.rs`
- `src/drm.rs`
- `src/drm/render_planner.rs`

### Contracts

In `src/state.rs`:
```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputBackend {
    Drm { drm_id: DrmId, crtc_id: u32 },
}

impl OutputBackend {
    pub fn drm_id(self) -> Option<DrmId> {
        match self {
            Self::Drm { drm_id, .. } => Some(drm_id),
        }
    }

    pub fn drm_crtc_id(self) -> Option<u32> {
        match self {
            Self::Drm { crtc_id, .. } => Some(crtc_id),
        }
    }

    pub fn drm_ref(self) -> Option<(DrmId, u32)> {
        match self {
            Self::Drm { drm_id, crtc_id } => Some((drm_id, crtc_id)),
        }
    }

    pub fn backend_ref(self) -> Option<BackendOutputRef> {
        self.drm_id().map(BackendOutputRef::new)
    }
}
```

On `Output` (`src/state.rs`):
- Replace `pub backend: BackendOutputRef` + `pub drm_crtc_id: u32` with `pub backend: OutputBackend`.
- Keep `Output::new(backend: BackendOutputRef, drm_crtc_id: u32, drm: &Drm, color_manager: &ColorManager)` signature unchanged (constructing `OutputBackend::Drm { drm_id: backend.drm_id, crtc_id: drm_crtc_id }`).
- Provide methods:
  - `pub fn backend_ref(&self) -> Option<BackendOutputRef>`
  - `pub fn drm_id(&self) -> Option<DrmId>`
  - `pub fn drm_crtc_id(&self) -> Option<u32>`
  - `pub fn drm_ref(&self) -> Option<(DrmId, u32)>`
- On `OutputLayoutEntry`: change `pub backend: Option<BackendOutputRef>` (populated in `OutputLayout::from_outputs` at L850 via `output.backend_ref()`).
- On `State`:
  - Add `pub fn output_drm_ref(&self, output_id: OutputId) -> Option<(DrmId, u32)>`.
  - Add `pub fn output_is_active(&self, output_id: OutputId) -> bool` (having `output_wants_crtc` delegate to `output_is_active`).
  - Update `State::output_crtc_id` (L6010) from `.map(Output::drm_crtc_id)` to `.and_then(Output::drm_crtc_id)`.
  - Update `State::backend_for_output` (L6003) to call `output.backend_ref()`.

### Steps

1. In `src/state.rs`:
   - Define `OutputBackend`, update `Output` and `OutputLayoutEntry`, and update `Output::new` / `Output::refresh_from_backend` / `OutputLayout::from_outputs` (L850) and `src/state.rs` unit test literals (around L7993–8247).
   - Update all `State` methods (`backend_for_output`, `output_crtc_id`, `set_output_gamma_lut`, `set_output_ctm`, `apply_effective_output_ctm`, `output_ids_for_drm`, `output_id_for_drm_crtc`, `active_output_id_for_drm`, `refresh_output_from_backend`, `refresh_outputs_for_backend`, `refresh_output_color`, `force_output_redraw`, `output_ids_for_backend`) to match on `output.drm_ref()` / `output.drm_id()` / `output.backend_ref()`, returning cleanly on `None`.
2. In `src/test_support.rs`: keep `test_output(backend: BackendOutputRef, drm_crtc_id: u32, ...)` signature unchanged, constructing `backend: OutputBackend::Drm { drm_id: backend.drm_id, crtc_id: drm_crtc_id }`.
3. Migrate all remaining direct `.backend.drm_id` / `.drm_crtc_id` / `entry.backend == backend` reads across:
   - `src/capture.rs` (`toplevel_dmabuf_render_output`, L868, L876) → `output.drm_id() == Some(device)`
   - `src/capture_dmabuf.rs` (`toplevel_dmabuf_device` L221, `dmabuf_constraints` L237–246) → `.and_then(Output::drm_id)` and `let Some((drm_id, crtc_id)) = output.drm_ref() else { return None; };`
   - `src/dmabuf_feedback.rs` (`collect_scanout`, L133–143) → `let Some((drm_id, crtc_id)) = output.drm_ref() else { continue; };`
   - `src/udev.rs` (`unplug_output_node`, `confirm_ready_outputs` L1016) → `output.backend_ref()` / `output.drm_id()`
   - `src/drm.rs` (`flush_deferred_content_types` L9189, `queue_animation_damage` L9549, `output_drm` L11616, closing snapshot capture L13728–13745)
   - `src/drm/render_planner.rs` (`select_presentation_output_for_scene` L491) → `entry.backend == Some(backend)`

### Tests

1. Unit test in `src/state.rs`: verify `OutputBackend::Drm` accessors (`drm_id`, `drm_crtc_id`, `drm_ref`, `backend_ref`) and `State::output_drm_ref` / `output_id_for_drm_crtc`.

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema output -- --test-threads=8 && cargo test --bin tema capture -- --test-threads=8
```

**Commit:** `state: introduce OutputBackend enum and migrate direct DRM field reads`

---

## Phase 2: Decouple `OutputScheduler` and output-action dispatch from `DrmId` / `DrmAction`

**Goal:** Remove `drm_id: DrmId` from `OutputScheduler` and route render/session/watchdog/power actions through backend-aware dispatch helpers.

**Edit:**
- `src/state.rs`
- `src/scheduler/output_scheduler.rs`
- `src/drm.rs`
- `src/output_power.rs`
- `src/udev.rs`
- `src/dbus.rs`

### Contracts

In `src/state.rs`:
```rust
pub fn output_is_waiting_for_flip(&self, output_id: OutputId) -> bool
```

In `src/drm.rs` (backend-aware dispatch helpers matching on `state.outputs.try_get(output_id).map(|o| o.backend)`):
```rust
pub(crate) fn dispatch_output_render_frame(
    state: &State,
    output_id: OutputId,
    decision: crate::scheduler::frame_clock::ClockDecision,
    dispatcher: &mut Dispatcher,
)
pub(crate) fn dispatch_output_session_changed(
    state: &State,
    output_id: OutputId,
    active: bool,
    dispatcher: &mut Dispatcher,
)
pub(crate) fn dispatch_output_flip_watchdog(
    state: &State,
    output_id: OutputId,
    dispatcher: &mut Dispatcher,
)
pub(crate) fn dispatch_output_sync_power(
    state: &State,
    output_id: OutputId,
    dispatcher: &mut Dispatcher,
)
```

### Steps

1. In `src/state.rs`: implement `output_is_waiting_for_flip(&self, output_id: OutputId) -> bool` using `self.output_drm_ref(output_id)` → `self.drm.try_get(drm_id).is_some_and(|drm| drm.output_is_waiting_for_flip(crtc_id))`.
2. In `src/drm.rs`:
   - Implement the 4 `dispatch_output_*` helpers above (matching `OutputBackend::Drm { .. }` → `dispatcher.dispatch_to(output_id, DrmAction::...)`).
   - Update `Drm::make_output_scheduler(&self, output_id: OutputId) -> OutputScheduler` (removing `drm_id` param if any, keeping `&self` matching `src/drm.rs:4468`).
   - Update `request_output_frame` (`L9165`) to check `state.outputs.try_get(output_id).is_none()` instead of `state.backend_for_output(output_id).is_none()`.
3. In `src/scheduler/output_scheduler.rs`:
   - Remove `drm_id: DrmId` field and update `OutputScheduler::new(output_id: OutputId)` (updating all ~19 `OutputScheduler::new(...)` calls in `output_scheduler.rs` unit tests, and removing now-unused top-level `drm::DrmAction` / `DrmId` imports).
   - Thread `state: &State` into `OutputScheduler::try_dispatch_render` (L402; all 6 callers already hold `state`).
   - Replace `OutputSchedulerAction::Restored`'s `self.drm_id` check (L663–669) with `state.output_is_waiting_for_flip(self.output_id)`.
   - Replace `state.output_wants_crtc(self.output_id)` with `state.output_is_active(self.output_id)`.
   - Replace direct `DrmAction::{RenderFrame, SessionChanged, FlipWatchdog}` dispatches with `crate::drm::dispatch_output_{render_frame, session_changed, flip_watchdog}`.
4. In `src/output_power.rs` (`L31`): replace direct `DrmAction::SyncPower` dispatch with `crate::drm::dispatch_output_sync_power(state, output_id, dispatcher)` (moving `DrmAction` import into `#[cfg(test)] mod tests`).
5. In `src/udev.rs`: update `make_output_scheduler` call site(s) to pass only `output_id`.
6. In `src/dbus.rs` (`L2453`): update `OutputScheduler::new(DrmId::from(0usize), output_id)` to `OutputScheduler::new(output_id)`.

### Tests

1. Existing `output_scheduler`, `output_power`, and `dbus` unit tests pass with `OutputScheduler::new(output_id)`.

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema output_scheduler -- --test-threads=8 && cargo test --bin tema output_power -- --test-threads=8 && cargo build --bin tema
```

**Commit:** `scheduler: decouple OutputScheduler and output action dispatch from DrmId`
