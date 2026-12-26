# M4b: Headless & Virtual Outputs Plan

Add virtual/headless outputs (`OutputBackend::Virtual { id }`) paced by a `TimerFd`-driven synthetic vblank, rendered offscreen via `Drm::renderer` when a GPU is available (supporting `ext-image-copy-capture-v1` / `wlr-screencopy-v1` SHM capture and zero-physical-monitor operation), configurable declaratively in KDL (`virtual-output "<name>" { ... }`), dynamically via `tema-ipc` / `temactl` (`create-output` / `remove-output`), and manageable via `zwlr-output-manager-v1`.

## Prerequisites

- Design doc: `docs/designs/COMPOSITOR_PARITY_DESIGN.md` (M4b, D4).
- M4a (`OutputBackend`, `dispatch_output_*`, `OutputScheduler::new(output_id)`) merged on `parity-m1-m8`.
- No new Cargo dependencies.

## Read first

- `src/state.rs` (lines 160–195, 335–380, 495–520, 5825–5870)
- `src/drm.rs` (lines 9085–9215, 9940–10095, 10515–10530, 10695–10775, 11820–11840)
- `src/scheduler/output_scheduler.rs` (lines 65–180, 425–440, 590–710) & `src/scheduler/completion.rs` (lines 1–35)
- `src/anr_timer.rs` (lines 1–120 — `TimerFd` + `IoUringAction::Read` template)
- `src/udev.rs` (lines 180–195, 590–685, 1160–1255, 1345–1370)
- `src/output_management.rs` (lines 470–595)
- `src/config.rs` (lines 165–195, 870–895, 1030–1050, 1195–1245) & `src/kdl_config.rs` (lines 375–415, 670–685, 1430–1535)
- `crates/tema-ipc/src/lib.rs` (lines 25–145), `src/ipc/connection.rs` (lines 195–295, 375–435), `src/ipc/server.rs` (lines 70–120, 260–310), `src/bin/temactl.rs` (lines 55–80, 135–210)

## What it is, and what it is not

**What works when done:**
- `OutputBackend::Virtual { id: u64 }` coexists with `OutputBackend::Drm { drm_id, crtc_id }` (all physical DRM accessors return `None` cleanly).
- `VirtualOutputModel` (registered under `VirtualOutputModelId`) paces frames with a `CLOCK_MONOTONIC` `TimerFd` at `current_mode.refresh_millihz`, reports `OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::Presented(...))`, services SHM output captures (`ext-image-copy-capture-v1`, `wlr-screencopy-v1`) via offscreen `Drm::renderer` rendering + readback when a GPU is present (or clean empty/fail fallback when 0 GPUs exist), and dispatches surface frame callbacks & buffer releases.
- `virtual-output "<name>" { mode "1920x1080@60"; scale 1.0; position 0 0; }` in KDL creates virtual outputs on startup (allowing headless startup even with 0 physical monitors or 0 DRM devices).
- `temactl create-output [--name <name>] <width>x<height>[@<hz>] [--scale <scale>]` and `temactl remove-output <name>` create/remove virtual outputs at runtime via `tema-ipc`.
- `zwlr-output-manager-v1` (`output_management.rs`) cleanly enables, disables, resizes/re-modes, scales, and repositions virtual outputs.

**Out of scope:**
- Output mirroring / cloning (M5).
- DMA-BUF output capture on virtual outputs (SHM capture works automatically since `dmabuf_constraints` returns `None` for non-DRM outputs).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D4 | Virtual outputs are created/removed via KDL + `tema-ipc`/`temactl`, and configured via `zwlr-output-manager-v1`. |
| ModelInstanceId | `OutputId` is bound to `DrmOutputModel`; `VirtualOutputModel` uses its own `VirtualOutputModelId(u64)` newtype (mirroring `OutputSchedulerId`). |

## Versions

No new dependencies.

## Phase dependency graph

```
Phase 1 (OutputBackend::Virtual + VirtualOutputModel + output_management) ──┐
                                                                             ├──► Phase 3 (IPC + KDL startup + zero-DRM bringup + tests)
Phase 2 (KDL virtual-output config + tema-ipc types + temactl CLI)       ──┘
```

- **Phase 1** and **Phase 2** touch completely disjoint files and **can run in parallel**.
- **Phase 3** depends on both Phase 1 and Phase 2.

| Phase | Files touched |
|---|---|
| Phase 1 | `src/state.rs`, `src/virtual_output.rs` (create), `src/main.rs`, `src/drm.rs`, `src/output_management.rs`, `src/udev.rs` |
| Phase 2 | `src/config.rs`, `src/kdl_config.rs`, `crates/tema-ipc/src/lib.rs`, `src/bin/temactl.rs`, `src/ipc/connection.rs` |
| Phase 3 | `src/ipc/connection.rs`, `src/udev.rs`, `src/virtual_output.rs` |

---

## Phase 1: `OutputBackend::Virtual`, `VirtualOutputModel` & `output_management` support

**Goal:** Add `OutputBackend::Virtual { id }`, implement `VirtualOutputModel` with synthetic `TimerFd` vblank and offscreen capture rendering, add virtual create/remove helpers, and teach `output_management.rs` to configure virtual outputs without touching `Drm`.

**Edit:**
- `src/state.rs`
- `src/virtual_output.rs` (create)
- `src/main.rs`
- `src/drm.rs`
- `src/output_management.rs`
- `src/udev.rs`

### Contracts

In `src/state.rs`:
```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputBackend {
    Drm { drm_id: DrmId, crtc_id: u32 },
    Virtual { id: u64 },
}
```
(`drm_id`, `drm_crtc_id`, `drm_ref`, `backend_ref` return `None` for `Virtual`; add `pub fn is_virtual(self) -> bool`.)

On `Output` (`src/state.rs`):
```rust
pub fn new_virtual(
    id: u64,
    name: String,
    mode: OutputMode,
    scale: Option<f64>,
    position: Option<(i32, i32)>,
    color_manager: &ColorManager,
) -> Self
```
(When `scale` is `Some(s)`, snap/convert to `FractionalScale` and set `management.scale_override = Some(snapped)` so `State::insert_output`'s `output.effective_scale(&self.config)` preserves the requested scale instead of overwriting it.)

In `src/virtual_output.rs`:
```rust
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, derive_more::From)]
pub struct VirtualOutputModelId(u64);

impl ModelInstanceId for VirtualOutputModelId {
    type Model = VirtualOutputModel;
    fn into_raw(self) -> u64 { self.0 }
}

pub fn virtual_output_model_id(output_id: OutputId) -> VirtualOutputModelId {
    VirtualOutputModelId::from(output_id.as_u64())
}

pub enum VirtualOutputAction {
    RenderFrame { decision: ClockDecision },
    SessionChanged { active: bool },
    FlipWatchdog,
    SyncPower,
    VblankFired,
    Stop,
}

pub(crate) fn create_virtual_output(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    name: Option<String>,
    width: i32,
    height: i32,
    refresh_millihz: i32,
    scale: Option<f64>,
    position: Option<(i32, i32)>,
) -> Result<(OutputId, String), String>

pub(crate) fn remove_virtual_output(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    name: &str,
) -> Result<(), String>
```

### Steps

1. In `src/state.rs`: add `OutputBackend::Virtual { id: u64 }` (returning `None` from DRM accessors, plus `is_virtual()`), `next_virtual_output_id: u64` on `State`, and `Output::new_virtual(...)`.
2. Create `src/virtual_output.rs` and declare `mod virtual_output;` in `src/main.rs`:
   - `VirtualOutputModel`: holds `output_id: OutputId`, `timer_fd: TimerFd`, `read_ring_id: Option<RingId>`, `vblank_armed: bool`, `frame_seq: u64`. Set `const STOP: Option<Self::Action> = Some(VirtualOutputAction::Stop);` on `impl Model for VirtualOutputModel` (so `stop_model` cancels any armed timer read), and in `impl ModelAction for VirtualOutputAction` return `Phase::Present` for `RenderFrame` (matching `DrmAction` at `src/drm.rs:9118–9130`).
   - On `RenderFrame { decision }`:
     - If output missing or `!output.enabled || !output.powered`: dispatch `OutputSchedulerAction::RenderAttempted { outcome: RenderAttemptOutcome::OutputUnavailable }` and return.
     - If `self.vblank_armed` is already true: dispatch `OutputSchedulerAction::RenderAttempted { outcome: RenderAttemptOutcome::PipelineBusy }` and return.
     - Compute `frame_time_msec = crate::utils::monotonic_time_msec()`.
     - If `capture::output_sample_pending(&state.capture, self.output_id)` is true: call `crate::drm::render_virtual_output_capture(state, self.output_id, frame_time_msec, dispatcher)` (if a GPU `Drm` exists in `state.drm`, renders the virtual output's scene into `drm.renderer.create_offscreen_target(...)` + `readback` + `capture::apply_rendered_output`; if `state.drm` is empty, fails queued SHM capture jobs cleanly via `apply_rendered_output` with `read_ok: false` / fails pending jobs) and publishes screencopy/ext frames.
     - Call `crate::drm::dispatch_virtual_output_frame_callbacks(state, self.output_id, frame_time_msec, dispatcher)`, drain buffer releases (`state.drain_pending_buffer_releases(dispatcher)`), arm the one-shot `TimerFd` for `Duration::from_nanos(1_000_000_000_000 / refresh_millihz.max(1000) as u64)` via `IoUringAction::Read`, set `self.vblank_armed = true`, and dispatch `OutputSchedulerAction::RenderAttempted { outcome: RenderAttemptOutcome::Started }`.
   - On `VblankFired`: mark `self.vblank_armed = false`, clear `self.read_ring_id = None`, increment `frame_seq`, dispatch `OutputSchedulerAction::FrameCompleted(FrameCompletionOutcome::Presented(PresentSample { ... }))`.
   - On `FlipWatchdog`: if `vblank_armed`, cancel any armed `read_ring_id` via `IoUringAction::Cancel`, disarm (`vblank_armed = false`, `read_ring_id = None`), and dispatch `FrameCompleted(PresentSample)` so scheduler never wedges.
   - On `SyncPower` / `SessionChanged`: no hardware KMS state to toggle; when powering on, request a frame if enabled.
   - On `Stop`: cancel any armed `read_ring_id` via `IoUringAction::Cancel`.
   - Implement `create_virtual_output` (validating `width > 0 && height > 0 && width <= 16384 && height <= 16384`, rejecting duplicate output names, auto-generating `HEADLESS-<n>` when `name` is `None`, inserting `Output`, placing via `position` or `udev::place_output_automatically`, calling `udev::publish_output_global`, starting `OutputScheduler::new(output_id)` and `VirtualOutputModel::new(output_id)`, centering unpositioned pointers, broadcasting `OutputHeadsChanged` + `output_management::publish_output_changes`, and requesting initial frame) and `remove_virtual_output` (verifying `output.backend.is_virtual()`, then calling `udev::remove_output_node(output_id, state, dispatcher)` followed by `udev::publish_outputs_unplugged(state, dispatcher)` so `zwlr-output-manager-v1`, workspaces, pointers, color control globals, and remaining outputs update — do not double-stop models before `remove_output_node`).
3. In `src/drm.rs`:
   - In `dispatch_output_{render_frame, session_changed, flip_watchdog, sync_power}`: add `Some(OutputBackend::Virtual { .. }) => dispatcher.dispatch_to(crate::virtual_output::virtual_output_model_id(output_id), VirtualOutputAction::...)`.
   - Add `pub(crate) fn dispatch_virtual_output_frame_callbacks(state: &mut State, output_id: OutputId, frame_time_msec: u32, dispatcher: &mut Dispatcher)` which collects `SurfaceKey`s whose `active_output_id()` matches `output_id` (via `surface_frame_callbacks_owned_by_output` over `state.clients` surfaces), takes their pending frame callbacks with `take_plan_frame_callbacks`, and dispatches them via `dispatch_submission_frame_callbacks`.
   - Add `pub(crate) fn render_virtual_output_capture(state: &mut State, output_id: OutputId, frame_time_msec: u32, dispatcher: &mut Dispatcher)` reusing `Drm::renderer`'s `create_offscreen_target` + `render` + `readback` + `capture::apply_rendered_output` when `state.drm` has a GPU.
   - In `relight_output` (`L11816–11837`): if `state.outputs.try_get(output_id).is_some_and(|o| o.backend.is_virtual())`, dispatch `OutputSchedulerAction::Restored` (when powered) or `dispatch_output_sync_power` (when not powered) and return immediately without calling `test_output_reactivation`; also replace the physical `DrmAction::SyncPower` calls at L11828/L11835 with `dispatch_output_sync_power`.
4. In `src/udev.rs`:
   - Extract `place_output_automatically(output_id: OutputId, state: &mut State)`, `remove_output_node(output_id: OutputId, state: &mut State, dispatcher: &mut Dispatcher)`, and `publish_outputs_unplugged(state: &mut State, dispatcher: &mut Dispatcher)` (`L594–607`, `L1201–1253`) from `impl Udev` into `pub(crate)` free functions (with `impl Udev` delegating to them).
   - Inside `remove_output_node`, inspect `state.outputs.try_get(output_id).map(|o| o.backend)` before removing: stop `virtual_output_model_id(output_id)` for `Some(OutputBackend::Virtual { .. })` instead of `output_id` (`DrmOutputModel`).
5. In `src/output_management.rs`:
   - In `resolve_mode` (`L92–127`): for virtual outputs (`output.backend.is_virtual()`), accept any valid `ModeRequest::Custom { width, height, refresh_millihz }` with `width in 1..=16384`, `height in 1..=16384`, and `refresh_millihz >= 0` (using `output.current_mode.refresh_millihz.max(60_000)` when `refresh_millihz == 0`), returning `OutputMode { width, height, refresh_millihz: resolved_refresh }` directly without requiring it to be pre-listed in `output.management.modes`.
   - In `apply_configuration` (`L470–590`):
     - Keep `ApplyKind::Test` (`L512`) returning `Ok(())` before mutating any virtual output state (virtual outputs require no DRM `TEST_ONLY`).
     - In step (3) disabling: for virtual outputs, dispatch `OutputSchedulerAction::Disarm`, call `state.drain_pending_buffer_releases(dispatcher)`, and push to `turned_off` (rollback calls `drm::relight_output`, which now cleanly restores virtual outputs).
     - In step (4) enabling: for virtual outputs in `enabling` (both with and without a mode change), dispatch `OutputSchedulerAction::Restored` (when powered) without calling `drm::reactivate_output`, and on rollback call `OutputSchedulerAction::Disarm` instead of `drm::deactivate_output`.
     - In step (5) mode changes: for virtual outputs, directly update `output.current_mode = mode.clone()`, ensure `mode` is present in `output.management.modes`, and call `capture::output_removed(state, dispatcher, *output_id)` (exact signature at `src/capture.rs:2595`).
     - Replace L565 `DrmAction::SyncPower` with `crate::drm::dispatch_output_sync_power`.

### Tests

Unit tests in `src/virtual_output.rs`:
1. `create_and_remove_virtual_output_registers_and_cleans_up_state_and_globals`
2. `virtual_output_rejects_invalid_size_duplicate_name_and_removing_physical_output`
3. `virtual_output_model_render_arms_timer_and_vblank_completes_frame`
4. `output_management_mode_disable_enable_works_on_virtual_output`

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema virtual_output -- --test-threads=8 && cargo test --bin tema output_management -- --test-threads=8
```

**Commit:** `output: add OutputBackend::Virtual, VirtualOutputModel, and output-management support`

---

## Phase 2: KDL `virtual-output` config, `tema-ipc` requests & `temactl` CLI *(Parallel with Phase 1)*

**Goal:** Add `virtual-output` KDL config parsing, `CreateVirtualOutput`/`RemoveVirtualOutput` IPC protocol types, and `temactl create-output` / `remove-output` subcommands.

**Edit:**
- `src/config.rs`
- `src/kdl_config.rs`
- `crates/tema-ipc/src/lib.rs`
- `src/bin/temactl.rs`
- `src/ipc/connection.rs`

### Contracts

In `src/config.rs`:
```rust
#[derive(Clone, Debug)]
pub struct VirtualOutputConfig {
    pub name: String,
    pub width: i32,
    pub height: i32,
    pub refresh_millihz: i32, // default 60_000
    pub scale: Option<f64>,
    pub position: Option<(i32, i32)>,
}
```
Implement `PartialEq` and `Eq` manually on `VirtualOutputConfig` using `optional_bits(self.scale) == optional_bits(other.scale)` (matching `OutputColorConfig` at `src/config.rs:146–164`) so `RuntimeConfig`'s `#[derive(PartialEq, Eq)]` compiles cleanly.
Added to `RuntimeConfig` as `pub virtual_outputs: Vec<VirtualOutputConfig>` (with matching `VirtualOutputConfigFile` on `ConfigFile`).

In `crates/tema-ipc/src/lib.rs`:
```rust
// In Request:
CreateVirtualOutput {
    #[serde(default)]
    name: Option<String>,
    width: i32,
    height: i32,
    #[serde(default)]
    refresh_mhz: Option<i32>,
    #[serde(default)]
    scale: Option<f64>,
},
RemoveVirtualOutput {
    name: String,
},

// In Response:
VirtualOutputCreated { name: String },
```

In `src/bin/temactl.rs`:
- `temactl create-output [--name <name>] <WxH[@Hz]> [--scale <scale>]` → `Request::CreateVirtualOutput`
- `temactl remove-output <name>` → `Request::RemoveVirtualOutput`

### Steps

1. In `src/config.rs` & `src/kdl_config.rs`:
   - Add `VirtualOutputConfigFile` / `VirtualOutputConfig`, wire `virtual_outputs` in `RuntimeConfig::compile` (`L1407`), `RuntimeConfig::compile_permissive` (`L1624`), and `RuntimeConfig::default` (`L2125`), and parse `virtual-output "<name>" { mode "..."; scale ...; position ...; }` in both top-level KDL passes (L376–408 and L671–677), reusing `parse_output_mode_str` and `parse_output_position` (defaulting `mode` to `1920x1080@60` if omitted so `virtual-output "HEADLESS-1" {}` works ergonomically).
2. In `crates/tema-ipc/src/lib.rs`: add `Request::{CreateVirtualOutput, RemoveVirtualOutput}` and `Response::VirtualOutputCreated { name }`.
3. In `src/bin/temactl.rs`: add `CreateOutput` and `RemoveOutput` CLI subcommands, parser, usage text, and `Response::VirtualOutputCreated` formatting.
4. In `src/ipc/connection.rs`: add exhaustive match arms for `Request::CreateVirtualOutput { .. }` and `Request::RemoveVirtualOutput { .. }` in `handle_line` (`Reply::Error("create_virtual_output needs a connection".to_string())` / `"remove_virtual_output needs a connection"`) and `answer` (returning `Reply::Error("virtual outputs not wired yet".to_string())` until Phase 3 wires them) so `cargo test --bin tema` compiles cleanly in Phase 2 while remaining disjoint from Phase 1.

### Tests

1. `src/kdl_config.rs`: parse `virtual-output "HEADLESS-1" { mode "1920x1080@60"; scale 1.5; position 1920 0; }` and default-mode `virtual-output "V1" {}`; reject invalid mode/name.
2. `crates/tema-ipc/src/lib.rs`: JSON round-trip tests for `CreateVirtualOutput`, `RemoveVirtualOutput`, and `VirtualOutputCreated`.
3. `src/bin/temactl.rs`: CLI parse tests for `create-output` and `remove-output`.

### Done when

```bash
cargo fmt -- --check && cargo test -p tema-ipc -- --test-threads=8 && cargo test --bin temactl -- --test-threads=8 && cargo test --bin tema kdl_config -- --test-threads=8
```

**Commit:** `config,ipc: add virtual-output KDL config, IPC requests, and temactl commands`

---

## Phase 3: Wire IPC handlers, KDL startup virtual outputs & zero-DRM headless bringup

**Goal:** Connect `CreateVirtualOutput`/`RemoveVirtualOutput` in `src/ipc/`, create configured `virtual-output`s on startup in `src/udev.rs`, and allow zero-DRM headless startup when virtual outputs exist.

**Edit:**
- `src/ipc/connection.rs`
- `src/udev.rs`
- `src/virtual_output.rs`

### Steps

1. In `src/ipc/connection.rs`:
   - Widen `IpcConnection::ingest` and `IpcConnection::answer` from `state: &State` to `state: &mut State` (its caller `Model::process` at `src/ipc/connection.rs:476` already holds `state: &mut State`; update unit-test callsites in `src/ipc/connection.rs` from `&state` to `&mut state`).
   - In `IpcConnection::answer`:
     - Handle `Request::CreateVirtualOutput { name, width, height, refresh_mhz, scale }`: call `crate::virtual_output::create_virtual_output(state, dispatcher, name, width, height, refresh_mhz.unwrap_or(60_000), scale, None)`. On `Ok((_, created_name))`, dispatch `IpcServerAction::Refresh` and reply `Reply::Ok(Response::VirtualOutputCreated { name: created_name })`; on `Err(msg)`, reply `Reply::Error(msg)`.
     - Handle `Request::RemoveVirtualOutput { name }`: call `crate::virtual_output::remove_virtual_output(state, dispatcher, &name)`. On `Ok(())`, dispatch `IpcServerAction::Refresh` and reply `Reply::Ok(Response::Done)`; on `Err(msg)`, reply `Reply::Error(msg)`.
   - Keep `handle_line` returning `"create_virtual_output needs a connection"` / `"remove_virtual_output needs a connection"` (from Phase 2).
2. In `src/udev.rs`:
   - In `UdevAction::Start` (L181–190): before `self.shutdown_if_no_output(state)?`, create any configured `state.config.virtual_outputs` via `crate::virtual_output::create_virtual_output`.
   - Update `shutdown_if_no_output(&self, state: &State)` (L1163–1165) to pass `usable_output_count(state)` instead of hardcoded `0` to `Self::bringup_decision`, so headless startup with 0 physical DRM devices succeeds whenever at least one virtual output is configured!

### Tests

1. `src/ipc/connection.rs` / `src/virtual_output.rs`: IPC `CreateVirtualOutput` returns `VirtualOutputCreated { name: "HEADLESS-1" }` and `RemoveVirtualOutput` removes it (and rejects removing a nonexistent or physical output).
2. `src/udev.rs`: `UdevAction::Start` with 0 DRM devices and 1 configured `virtual-output` succeeds without shutting down.

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema virtual_output -- --test-threads=8 && cargo test --bin tema ipc -- --test-threads=8 && cargo test --bin tema udev::tests:: -- --test-threads=8 && cargo build --bin tema
```

**Commit:** `output: wire virtual-output IPC, KDL startup, and zero-DRM headless bringup`
