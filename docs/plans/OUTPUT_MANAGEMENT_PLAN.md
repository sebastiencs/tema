# wlr-output-management-unstable-v1 — implementation plan

## Goal

Implement `zwlr_output_manager_v1` (version 4) and its children
`zwlr_output_head_v1` (4), `zwlr_output_mode_v1` (3),
`zwlr_output_configuration_v1` (4), `zwlr_output_configuration_head_v1` (4), so that
wlr-randr, kanshi, nwg-displays and way-displays can read tema's outputs and change
their position, scale, enabled state, mode and adaptive sync at runtime.

Spec: `/usr/share/wlr-protocols/unstable/wlr-output-management-unstable-v1.xml`
(in the toolbox: `/run/host/usr/share/wlr-protocols/unstable/…`).

Eleven phases, in order — 1a, 1b, 2a, 2b, 3, 4a, 4b, 4c, 5a, 5b, 6 — one commit each, tree
green after each (`cargo build` with no new warnings, `cargo test`). Every design choice
is made below. In new files, delete any import the compiler reports unused (the
listings were checked by hand, not compiled). Where a snippet touches pipeline or DRM
internals, `cargo build` is the oracle for borrow details; keep the logic, adjust only
borrows/derefs. If the code does not match
what this plan describes, **stop and report** instead of improvising. Line numbers are
hints taken at `69d73c8` before the earlier plans of this round ran; search for the named
symbol.

Reference behavior (not code): jay `~/github/jay/src/ifs/wlr_output_manager/*.rs`
(per-manager serial, `cancelled` on an old serial, unconfigured head = protocol error,
`test` = prepare a transaction without committing), Hyprland
`~/github/Hyprland/src/protocols/OutputManagement.cpp` (custom mode `w<=0||h<=0||refresh<0`
is `invalid_custom_mode`, transform outside 0..=7 is `invalid_transform`, adaptive sync
state > 1 is `invalid_adaptive_sync_state`; its `test` is a stub returning success —
tema does better), sway `sway/desktop/output.c:634-704` (`output_manager_apply`: build
configs for every head, apply all or nothing, `succeeded`/`failed`) and
`sway/config/output.c:1000-1150` (after a commit: rearrange layers, rebase cursors).

---

## Prerequisites (check before Phase 1a; stop and report if one fails)

1. `PROTOCOLS_ROUND2_PLAN.md` Phase 0 is done: `src/protocol_generated.rs` contains
   `pub mod zwlr_output_manager_v1 {` and `src/wayland_objects/mod.rs`'s `fake_obj!`
   block contains the five lines
   `{ zwlr_output_manager_v1, ZwlrOutputManagerV1 },`,
   `{ zwlr_output_head_v1, ZwlrOutputHeadV1 },`,
   `{ zwlr_output_mode_v1, ZwlrOutputModeV1 },`,
   `{ zwlr_output_configuration_v1, ZwlrOutputConfigurationV1 },`,
   `{ zwlr_output_configuration_head_v1, ZwlrOutputConfigurationHeadV1 },`.
2. `CONTENT_TYPE_PLAN.md` is done: `crate::config::VrrMode { Off, On, Auto }`,
   `RuntimeConfig::output_vrr(&self, &str) -> VrrMode`, the private map field
   `RuntimeConfig.output_vrr: BTreeMap<String, VrrMode>` and
   `State::output_vrr_allowed(&self, OutputId) -> bool` exist.
3. `OUTPUT_POWER_PLAN.md` (Phases 1a, 1b, 2, …) is done. These must exist with these
   names: `Output.powered: bool`, `State::output_powered`,
   `crate::output_power::{set_output_power, power_on_failed, PowerStep, power_step}`
   (`power_step(session_active, want_on, crtc_powered, waiting)`; `set_output_power`
   refuses `enabled == false` outputs), `DrmOutput.crtc_powered: bool`,
   `Drm::power_off_output`, `Drm::arm_crtc_restore(&mut self, u32) -> Result<(Vec<DeferredRelease>,
   Vec<SubmissionPresentationFeedback>, Option<u64>), OutputRestoreError>` (the old body of
   `restore_output` after `refresh_retained_output`, plus `crtc_powered = true`),
   `DrmAction::SyncPower`, `DrmOutputModel::sync_power` (a `match` on the
   `power_step(…)` result), the free functions `output_lit` and `resync_power_after_flip`
   in `src/drm.rs` (the latter called from `handle_flip_complete` and
   `handle_flip_watchdog`), `OutputPipeline::is_waiting_for_flip`,
   `pub(crate) fn Client::fail_output_power_for_output` (called first in
   `handle_output_removed`), `ClientManagerAction::OutputPowerChanged { output_id, powered }`,
   and ARCHITECTURE.md `## 5.5 Output power`. This plan never calls `set_output_power`
   and only reads `Output.powered`, except the one documented write in
   `disable_in_layout` (Phase 4c).

---

## Generated names (from Phase 0, verify in `src/protocol_generated.rs`)

Ids: `ZwlrOutputManagerV1Id`, `ZwlrOutputHeadV1Id`, `ZwlrOutputModeV1Id`,
`ZwlrOutputConfigurationV1Id`, `ZwlrOutputConfigurationHeadV1Id`.

`zwlr_output_manager_v1` (`INTERFACE_VERSION` 4):
- `Request::CreateConfiguration { id: ZwlrOutputConfigurationV1Id, serial: u32 }` (opcode 0),
  `Request::Stop` (1).
- `Event::Head { head: ZwlrOutputHeadV1Id }` (0), `Event::Done { serial: u32 }` (1),
  `Event::Finished` (2).

`zwlr_output_head_v1` (`INTERFACE_VERSION` 4):
- `Request::Release` (0). `RELEASE_SINCE = 3`.
- Events (opcode): `Name { name: String }` 0, `Description { description: String }` 1,
  `PhysicalSize { width: i32, height: i32 }` 2, `Mode { mode: ZwlrOutputModeV1Id }` 3,
  `Enabled { enabled: i32 }` 4, `CurrentMode { mode: ZwlrOutputModeV1Id }` 5,
  `Position { x: i32, y: i32 }` 6, `Transform { transform: i32 }` 7,
  `Scale { scale: f32 }` 8, `Finished` 9, `Make { make: String }` 10,
  `Model { model: String }` 11, `SerialNumber { serial_number: String }` 12,
  `AdaptiveSync { state: u32 }` 13.
- `MAKE_SINCE = 2`, `MODEL_SINCE = 2`, `SERIAL_NUMBER_SINCE = 2`, `ADAPTIVE_SYNC_SINCE = 4`.
- `enum AdaptiveSyncState { Disabled = 0, Enabled = 1 }`.

`zwlr_output_mode_v1` (`INTERFACE_VERSION` 3):
- `Request::Release` (0). Events: `Size { width: i32, height: i32 }` 0,
  `Refresh { refresh: i32 }` 1, `Preferred` 2, `Finished` 3.

`zwlr_output_configuration_v1` (`INTERFACE_VERSION` 4):
- Requests: `EnableHead { id: ZwlrOutputConfigurationHeadV1Id, head: ZwlrOutputHeadV1Id }` 0,
  `DisableHead { head: ZwlrOutputHeadV1Id }` 1, `Apply` 2, `Test` 3, `Destroy` 4.
- Events: `Succeeded` 0, `Failed` 1, `Cancelled` 2.
- `enum Error { AlreadyConfiguredHead = 1, UnconfiguredHead = 2, AlreadyUsed = 3 }`.

`zwlr_output_configuration_head_v1` (`INTERFACE_VERSION` 4):
- Requests: `SetMode { mode: ZwlrOutputModeV1Id }` 0,
  `SetCustomMode { width: i32, height: i32, refresh: i32 }` 1,
  `SetPosition { x: i32, y: i32 }` 2, `SetTransform { transform: i32 }` 3,
  `SetScale { scale: f32 }` 4, `SetAdaptiveSync { state: u32 }` 5.
- `enum Error { AlreadySet = 1, InvalidMode = 2, InvalidCustomMode = 3,
  InvalidTransform = 4, InvalidScale = 5, InvalidAdaptiveSyncState = 6 }`.

`fixed` arguments are `f32` (`RawRequest::fixed`, `RawEvent::fixed`, `src/clients.rs`).
If any name, field type or opcode differs, stop and report.

---

## Decisions (settled, do not revisit)

**Objects and lifetime**
- No global registry in `State`. Each client's managers are found with
  `client.iter_resolved_of::<ZwlrOutputManagerV1Id>(state)`, like
  `Client::refresh_workspace_protocols` (`src/clients.rs:2777`) finds
  `ext_workspace_manager_v1`.
- A manager owns `heads: BTreeMap<OutputId, Option<Resolved<ZwlrOutputHeadV1Id>>>`:
  one head per `Output` in `state.outputs` (enabled or not). `None` = the client
  released that head (v3 `release`); it is never re-announced while the output exists
  and the entry is dropped when the output leaves `state.outputs`.
- Heads and modes are **server-allocated** (`client.allocate_server_object_id`), like
  `ExtWorkspaceManagerV1` (`src/wayland_objects/ext_workspace_manager_v1.rs:139`). They
  are never deleted by the server: `finished` makes them inert; the client deletes them
  with `release` (v3+) or by disconnecting. `client.delete_id` already skips
  `wl_display.delete_id` for server ids.
- A head owns its modes: `modes: Vec<HeadMode { mode: OutputMode, object:
  Option<Resolved<ZwlrOutputModeV1Id>> }>`, `None` = released by the client.
- `stop` sends `finished` and deletes the manager. Its heads and modes stay as inert
  client objects. Configurations created from it answer `cancelled`.
- Accepted: a v1/v2 client has no `release` request, so its finished (inert) head and
  mode objects stay in its object map until it disconnects (wlroots behaves the same).
- A head appears when the `Output` appears in `state.outputs` (DRM bring-up,
  `Udev::on_drm_taken`), and finishes when it leaves (`State::remove_output`). A
  client-**disabled** output stays in `state.outputs`, so its head stays and reports
  `enabled 0`. That is the whole point of a head (spec: "heads are advertised even if
  they are turned off").
- Bind order (the order `announce_head` + `ZwlrOutputHeadV1::sync` produce; the spec
  allows any order before `done`): for each output, sorted by `OutputId`: manager `head`;
  head `name`, `description`, `physical_size` (only when both mm values are `> 0`),
  `make`, `model`, `serial_number` (v2+, only non-empty strings); one head `mode` per
  distinct mode, each immediately followed by that mode's `size`, `refresh` (when `> 0`)
  and `preferred` (when it equals `Output.preferred_mode`); head `enabled`; when enabled
  `current_mode`, `position`, `transform`, `scale`; then `adaptive_sync` (v4+). After
  every output, the manager sends `done`.
- After a change, only changed properties are re-sent, then `done`. When a head goes from
  disabled to enabled, `current_mode`, `position`, `transform` and `scale` are all re-sent.
  A removed output: every live mode gets `finished`, then the head gets `finished`.

**Serial and `cancelled`**
- Each manager has its own `serial: u32`, starting at 0. Every `done` first does
  `serial = serial.wrapping_add(1)` and sends the new value (jay does the same).
- `apply`/`test`: the configuration first grabs its manager and runs `sync` on it (this
  sends any change the client has not seen yet, bumping the serial). If the manager is
  gone, or `configuration.serial != manager.serial` after that sync → `cancelled`.
  This catches a hotplug whose `ClientAction` is still queued behind the client's request.
- `cancelled` is checked **before** `unconfigured_head` (jay order).

**Configuration validation (protocol errors, at request time)**
- `enable_head`/`disable_head` twice for the same head object →
  `already_configured_head` on the configuration.
- Any request other than `destroy` after `apply`/`test` → `already_used`.
- At `apply`/`test`: every head of the manager that has a live object and whose output
  exists must be named → else `unconfigured_head`. A head the client released cannot be
  named; its output keeps its current state. DEFAULT: released heads are not required
  (reason: the client has no object to name them with).
- An inert (finished) head named in a configuration is ignored (jay iterates current
  outputs only).
- A head created by **another** manager (same client) passed to `enable_head` /
  `disable_head` is ignored: no protocol error exists for it in the spec, and it does not
  count as naming its output, so the configuration's own head for that output is still
  required (`unconfigured_head` if missing). DEFAULT; the duplicate check still applies
  per head object.
- Configuration-head errors: second `set_mode`/`set_custom_mode` (they share one slot),
  second `set_position`/`set_transform`/`set_scale`/`set_adaptive_sync` →
  `already_set`. `set_mode` with a mode of another head → `invalid_mode`.
  `set_custom_mode` with `width <= 0 || height <= 0 || refresh < 0` →
  `invalid_custom_mode`. `set_transform` outside `0..=7` → `invalid_transform`.
  `set_scale` with `!(scale > 0.0)` (also NaN) → `invalid_scale`. `set_adaptive_sync`
  not 0/1 → `invalid_adaptive_sync_state`.
- `set_*` on a configuration head after its configuration was used: accepted and
  ignored (the result is already decided). DEFAULT (jay and Hyprland do the same).

**What tema supports (anything else → `failed`)**

| Property | Supported | How |
|---|---|---|
| transform | **only `normal` (0)** | tema has no output rotation: `Output.transform` is never set and the renderer only knows `OutputPresentationTransform::{Normal, FlipY}` (`src/transform.rs:168`). Any other valid value → `failed`. |
| position | yes (Phase 3) | `Output.x/y`; floating windows of the output's workspaces move by the same delta; full relayout. Overlaps and gaps are allowed (wlroots allows them). `x + logical_width` or `y + logical_height` overflowing `i32` → `failed`. |
| scale | yes (Phase 3) | `0.25 ..= 10.0` (DEFAULT, Hyprland uses 0.1–10); converted with `FractionalScale::try_from_f64`, then `snap_scale` against the target mode (rounding allowed by the spec). No clean scale → `failed`. Stored as a runtime override. |
| enable/disable | yes (Phase 4a–4c) | Disable = leave the layout like a hot-unplug (workspaces to another output, `wl_output` global withdrawn, layer surfaces on it closed, capture sessions stopped) **plus** CRTC off. The `Output` stays in `state.outputs`. Disabling every output → `failed`. |
| mode | yes (Phase 5a–5b) | Only modes the connector advertises. `set_custom_mode` is matched to an advertised mode of the same size: refresh 0 → the current mode if it has that size, else the highest refresh; otherwise the closest refresh within ±500 mHz. No CVT timing generation. DEFAULT: generating timings risks a blank or out-of-range panel. |
| adaptive_sync | yes (Phase 6) | Runtime override of the VRR mode for that output. `enabled` on an output that is not VRR-capable or has no EDID range → `failed`. |

**Test vs apply**
- `test` runs every check `apply` runs, including a DRM `TEST_ONLY` atomic commit for each
  head that is enabled or changes mode, then discards what it prepared. Nothing in
  `State` changes. `succeeded` means "apply would be tried", not "apply cannot fail".
- `test` of a mode change allocates two full-size scanout buffers. To keep a UI that
  tests on every slider move (nwg-displays) from re-allocating each time, each
  `DrmOutput` caches the **last tested** mode (`tested_mode: Option<PreparedOutputMode>`,
  Phase 5b). A later `test` or `apply` of the same DRM mode on that output reuses its
  buffers and blob (re-running only the `TEST_ONLY` commit); preparing another mode
  discards the cache first. The cache is also dropped when the output is disabled and
  when any mode is staged on it. DEFAULT: at most two spare buffers per output, no timer.
- `apply` while the session is inactive (VT switched away) → `failed`.

**Atomicity (all heads or none)**
- Order inside `apply_configuration` (complete listing in Phase 5b and Phase 6):
  (1) plan and validate every head (pure); (2) DRM `TEST_ONLY` for every mode change and
  every re-enable, holding the prepared buffers/blobs; any failure discards everything →
  `failed`; `test` stops here; (3) real DRM disables; (4) stage mode changes and **arm**
  the re-enables (`arm_tested_crtc_restore`). A failure in (3) or (4) undoes what this
  apply already did to KMS (relight the disabled CRTCs, turn off the armed ones),
  discards the rest → `failed`. A relight whose `TEST_ONLY` fails in the rollback is
  logged and handed to the power path (`DrmAction::SyncPower`, which retries on input);
  (5) infallible state updates: enables, disables, positions, scales, adaptive sync;
  (6) publish.
- Each head's `TEST_ONLY` is per CRTC; a combination that fits per CRTC but exceeds the
  GPU's bandwidth together is not caught by `test`. DEFAULT (see Open questions).
- Mode changes and re-enables are committed by the next rendered frame (the existing
  deferred `PendingModeset` path used by startup and VT resume). `succeeded` is sent once
  the `TEST_ONLY` passed and the state is staged. If that later real commit fails, the
  existing render-failure path runs; nothing is rolled back. DEFAULT: same contract as
  startup and VT restore today.

**Runtime only; config reload**
- Client changes last until tema restarts (user decision).
- New `Output.management: OutputManagementState` holds the runtime part:
  `modes`, `serial_number` (reporting), `disabled` (Phase 4b, plain state),
  `scale_override` (Phase 3), `adaptive_sync` (Phase 6).
- On config reload, the config is re-applied per property, per output: an output whose
  `[output.scales]` entry changed loses `scale_override`; one whose `[output.vrr]` entry
  changed loses `adaptive_sync` (Phase 6). These are the only client changes a config
  value exists for. Enabled state, mode and position are not config values and are kept.
  Everything else keeps the client's change. A change in `[general]` (e.g.
  `general.vrr`) does not clear any override.
- `set_scale` whose snapped value equals what the config gives
  (`output.configured_scale(&state.config)` for the target mode) stores **no** override
  and clears an existing one: the output follows the config again. DEFAULT (otherwise a
  client re-applying today's scale would pin it forever).
- Every reload whose config changed dispatches `ClientManagerAction::OutputHeadsChanged`,
  so heads resend anything the reload changed (scale, adaptive sync).

**Enabled vs powered (OUTPUT_POWER_PLAN.md)**
- `enabled` = part of the layout (workspace group, `wl_output` global, CRTC routed and
  lit). `powered` = DPMS wish for an enabled output (panel off, layout kept). A head
  reports `enabled`; power is not part of this protocol.
- Disabling a head (powered or not): full KMS disable (`ACTIVE=0`, `MODE_ID=0`,
  connector and planes detached), `DrmOutput.crtc_powered = false`, and
  `Output.powered = true` written directly. This is the one exception to "only
  `set_output_power` writes `powered`" (that function refuses disabled outputs); it
  makes "enabling leaves `powered = true`" hold, as the power plan requires. Its power
  controls get `failed` through the existing `OutputRemoved` path
  (`handle_output_removed` → `fail_output_power_for_output`).
- Enabling a head arms the CRTC with the power plan's restore path (split, Phase 4a) and
  sets `crtc_powered = true`; `powered` is already `true`. New power controls need the new
  `wl_output` global.
- A disabled output must never be relit by the power path. The power plan feeds
  `state.output_powered(self.output_id)` as `want_on` into
  `output_power::power_step(session_active, want_on, crtc_powered, waiting)` in
  `DrmOutputModel::sync_power`, and compares it with `crtc_powered` in
  `resync_power_after_flip`. Phase 4a replaces both uses with the new
  `State::output_wants_crtc(output_id)` = `output_powered(output_id) && enabled`. For a
  disabled output `want_on == false == crtc_powered`, so `power_step` returns `Nothing` and
  a late flip (`handle_flip_complete`/`handle_flip_watchdog` →
  `resync_power_after_flip`) dispatches nothing. `power_step` itself is unchanged.
- VT resume (`restore_outputs_in_place`) and `Udev::confirm_ready_outputs` skip disabled
  outputs. `resume_drm_backend`'s `set_output_power(…, true)` already refuses them.
- A mode change on a powered-off output is staged and installed by the first frame after
  power-on (the power-on restore installs it first, Phase 5b).

**Adaptive sync**
- Reported value (`adaptive_sync` event): `Enabled` when `output.vrr_capable &&
  output.vrr_range.is_some()` and the effective VRR mode for the output is not `Off`
  (`Auto` reports `Enabled`: VRR may be used). Else `Disabled`.
- `set_adaptive_sync(enabled)` → override `Some(true)` = behave as `VrrMode::On` for
  this output; `disabled` → `Some(false)` = `VrrMode::Off`. The override wins over
  `general.vrr` and `[output.vrr]` until restart or until that output's config section
  changes (DEFAULT given in the brief). Implemented in `State::output_vrr_allowed`.
- A head config without `set_adaptive_sync` leaves the override unchanged.

**Notifications to the rest of tema** (reuse existing paths)
- Position/scale/mode/enable changes all end in `publish_output_changes`
  (Phase 3): force full redraw of the changed outputs, mark all workspaces dirty,
  clamp the pointer into the layout (`crate::seat::clamp_pointer_to_outputs`),
  `publish_workspace_state_changed` for every output (relayout, idle-inhibit refresh,
  pointer focus, keyboard focus, `WorkspaceStateChanged`, frame requests), then per
  changed **enabled** output `OutputSchedulerAction::ModeUpdated` and
  `ClientManagerAction::OutputStateChanged`. The last one already drives:
  `wl_output`/`xdg_output` resend, `wl_surface.enter/leave`, fractional-scale
  `preferred_scale`, toplevel reconfigure, layer-surface relayout, session-lock
  outputs, Xwayland wire scale, IPC dirty — the same path a config-reload scale change
  uses (`apply_output_settings`, `src/config.rs:1679`).
- Disable additionally uses the hot-unplug paths: `capture::output_removed`, session
  lock detach, workspace evacuation, `ClientManagerAction::OutputRemoved` (marks
  `wl_output`/`xdg_output` objects removed, invalidates gamma/CTM, closes layer
  surfaces bound to that output via `relayout_client_layer_surfaces`).
- A mode change stops every capture session/frame on that output
  (`capture::output_removed`): tema has no buffer-constraint renegotiation. DEFAULT.

**Security context**
- `zwlr_output_manager_v1` is **hidden** from sandboxed clients: it is not added to
  `SANDBOX_ALLOWED_INTERFACES` (`src/security_context.rs`). Same as Hyprland
  (`ProtocolManager.cpp:351-391`, not in its whitelist) and wlroots' convention for
  privileged wlr protocols: a sandboxed app must not move or turn off monitors.

---

## What already exists (reuse, do not rebuild)

- Template global/object/test fixture: `src/wayland_objects/zwp_idle_inhibit_manager_v1.rs`
  (`Fixture`, `request`, `dispatch`, `closed`, tests from `:105`).
- Manager with server-created children, `sync`, `stop`: `ExtWorkspaceManagerV1`
  (`src/wayland_objects/ext_workspace_manager_v1.rs`), refreshed per client by
  `Client::refresh_workspace_protocols` (`src/clients.rs:2777`).
- `Client::allocate_server_object_id` (`src/clients.rs:1473`), `Client::insert_object`,
  `Client::resolve`, `Client::resolve_or_disconnect`, `Client::object_id`,
  `Client::delete_id`, `Client::protocol_violation_disconnect` (`:1235`).
- Output model: `crate::state::Output` (`src/state.rs:298`), `OutputMode` (`:163`,
  `from_drm_mode`, `has_area`), `FractionalScale` (`:194`, `try_from_f64`,
  `logical_length`, `as_f64`), `snap_scale` (`:249`), `Output::configured_scale`
  (`:457`), `Output::refresh_from_backend` (`:399`), `Output::logical_size`,
  `State::insert_output` (`:4716`), `State::remove_output` (`:4725`),
  `State::refresh_output_from_backend` (`:5063`), `State::apply_output_scales_from_config`
  (`:5085`), `State::refresh_outputs_for_backend` (`:5126`),
  `State::force_output_redraw` (`:5278`, private today), `OutputLayout::from_outputs`
  (`:733`, already skips `!output.enabled`).
- Workspaces: `State::create_workspace_group_for_output` (`:1672`),
  `State::workspace_group_for_output` (`:1394`), `State::move_workspace_to_group_output`
  (`:4309`, translates floating windows by the output delta),
  `State::mark_all_workspaces_dirty`, `State::translate_root_surface` (`:2650`),
  `publish_workspace_state_changed` (`src/wayland_objects/ext_workspace_manager_v1.rs:29`).
- Output notifications: `ClientManagerAction::{OutputStateChanged, OutputRemoved}`
  (`src/clients.rs:251`, handled at `:699`), `ClientAction::{OutputStateChanged,
  OutputRemoved}` (`:960`, handled in `Client::process` at `:3767`),
  `Client::handle_output_removed` (`:3212`).
- Hotplug publication: `Udev::on_drm_taken` (`src/udev.rs:745`),
  `Udev::publish_output_node` (`:890`), `Udev::remove_output_node` (`:909`),
  `Udev::place_output_automatically` (`:931`), `sync_color_control_globals` (`:1006`,
  private), `Udev::confirm_ready_outputs` (`:695`).
- DRM: `Drm.outputs: BTreeMap<u32 /*crtc*/, DrmOutput>`, `DrmOutput`
  (`src/drm.rs:540`; `configured_mode`, `pending_modeset`), `Connector`
  (`:2105`, only `preferred_mode` today), `Drm::make_connector` (`:5101`),
  `Drm::disable_output` (`:2777`, blocking `ACTIVE=0` commit), `Drm::restore_output`
  (`:2807`, `TEST_ONLY` modeset then deferred commit), `Drm::restore_modeset_request`
  (`:3003`), `Drm::refresh_retained_output` (`:2877`), `Drm::restore_outputs_in_place`
  (`:2791`), `Drm::init_drm_output` (`:4531`), `Drm::program_scanout_buffers` (`:4669`),
  `Drm::make_render_buffer` (`:4749`), `quiesce_output` (`:7321`),
  `settle_pipeline_reset` (`:7339`), `DrmOutputModel::render_frame` (`:6453`),
  the pending-modeset commit in `Drm::submit_render_buffer` (`:3689-3810`),
  `OutputPipeline` (`src/drm/output_pipeline.rs`).
- Scheduler: `OutputSchedulerAction::{ModeUpdated, Disarm, Restored, RequestFrame}`
  (`src/scheduler/output_scheduler.rs:75`), `crate::scheduler::output_scheduler_id`.
- Config: `RuntimeConfig` private maps `output_scales`, `output_tearing`, `output_color`,
  `output_vrr` (`src/config.rs:157`), `reload_from_disk` (`:1590`),
  `apply_output_settings` (`:1679`), `RuntimeConfig::parse_for_test`,
  `RuntimeConfig::load_from_path`, `state_for_tests_with_config`.
- Tests: `state_for_tests`, `test_output(backend, crtc, x, y, w, h, name)`,
  `test_client_and_dispatcher`, `Client::test_dispatcher`,
  `ClientDispatcher::set_requester_object_id_for_tests`,
  `Dispatcher::test_for_each_queued_action::<IoUringAction>`,
  `Dispatcher::test_has_queued_action`. Wire decoding as in
  `src/wayland_objects/wl_output.rs` tests (`event_args`).

---

## Shared test helpers (used from Phase 1b on)

Every test module of this plan that decodes events copies these two helpers (they are
small; no shared module):

```rust
/// Every queued event as (object, opcode, argument words).
fn events(dispatcher: &crate::runner::Dispatcher) -> Vec<(u32, u32, Vec<u32>)> {
    let mut out = Vec::new();
    dispatcher.test_for_each_queued_action::<crate::io_uring::model::IoUringAction>(|action| {
        if let crate::io_uring::model::IoUringAction::Sendmsg { buffer, .. } = action {
            let words: Vec<u32> = buffer
                .chunks_exact(4)
                .map(|chunk| u32::from_ne_bytes(chunk.try_into().unwrap()))
                .collect();
            let mut at = 0;
            while at + 2 <= words.len() {
                let object = words[at];
                let opcode = words[at + 1] & 0xffff;
                let len_words = ((words[at + 1] >> 16) as usize) / 4;
                if len_words < 2 || at + len_words > words.len() {
                    break;
                }
                out.push((object, opcode, words[at + 2..at + len_words].to_vec()));
                at += len_words;
            }
        }
    });
    out
}

fn sent(dispatcher: &crate::runner::Dispatcher, object: u32, opcode: u32) -> bool {
    events(dispatcher)
        .iter()
        .any(|(o, op, _)| *o == object && *op == opcode)
}
```
(If one `Sendmsg` buffer holds several messages the loop splits them; if it holds one,
the loop yields one.)

---
## Phase 1a — Output data and notification plumbing for output management

**Goal:** every `Output` carries its distinct modes and EDID serial, `adaptive_sync_reported`
exists, and the `OutputHeadsChanged` notification reaches every client. No protocol
object yet; behavior unchanged.

### 1a-1. `src/drm.rs` — keep every connector mode
- `pub struct Connector`: add after `pub preferred_mode: Option<control::Mode>,`
  ```rust
  /// Every mode the connector advertised when it was probed, in kernel order.
  pub modes: Vec<control::Mode>,
  ```
- `Drm::make_connector`: in the `Connector { … }` literal add
  `modes: connector.modes().to_vec(),` after `preferred_mode,`.

### 1a-2. `src/state.rs` — per-output management data
After `struct PublishedOutputState` (before `impl Output`) add:
```rust
/// Output-management (`zwlr_output_manager_v1`) data. Reporting fields are refreshed
/// from the connector; runtime fields are client changes that last until restart.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OutputManagementState {
    /// Distinct advertised modes, connector order, plus the current mode if missing.
    pub modes: Vec<OutputMode>,
    /// EDID serial: the descriptor string, else the product serial as `0x%08X`, else empty.
    pub serial_number: String,
}

/// EDID serial number as wlroots reports it.
pub(crate) fn serial_number_from(descriptor: Option<&str>, product_serial: u32) -> String {
    if let Some(text) = descriptor.map(str::trim).filter(|text| !text.is_empty()) {
        return text.to_string();
    }
    if product_serial != 0 {
        format!("0x{product_serial:08X}")
    } else {
        String::new()
    }
}

fn edid_serial_number(edid: Option<&edid_rs::EDID>) -> String {
    let Some(edid) = edid else {
        return String::new();
    };
    let descriptor = edid.descriptors.0.iter().find_map(|descriptor| match descriptor {
        edid_rs::MonitorDescriptor::SerialNumber(text) => Some(text.as_str()),
        _ => None,
    });
    serial_number_from(descriptor, edid.product.serial_number)
}
```
- `pub struct Output`: add last field `pub management: OutputManagementState,`.
- `Output::new`: add `management: OutputManagementState::default(),` after
  `color_description: color_manager.srgb_gamma22(),`.
- Every other `Output { … }` literal (`src/test_support.rs` `test_output`, and the
  test literals in `src/state.rs` that set `color_description: stock_output_color(),`)
  gets `management: Default::default(),` as its last field. `grep -n
  "color_description:" src/state.rs src/test_support.rs` lists them; the compiler
  lists any you miss.
- `Output::refresh_from_backend`: just before `self.current_mode = current_mode;` add
  ```rust
  let mut modes: Vec<OutputMode> = Vec::new();
  for mode in connector.modes.iter().filter_map(OutputMode::from_drm_mode) {
      if !modes.contains(&mode) {
          modes.push(mode);
      }
  }
  if current_mode.has_area() && !modes.contains(&current_mode) {
      modes.push(current_mode.clone());
  }
  self.management.modes = modes;
  self.management.serial_number = edid_serial_number(connector.edid.as_ref());
  ```

### 1a-3. New file `src/output_management.rs` (+ `mod output_management;` in `src/main.rs`
right after `mod object;` — before `mod output_power;` added by OUTPUT_POWER_PLAN — the order
rustfmt keeps)
```rust
//! wlr-output-management: what a head reports and, from Phase 2, how a client
//! configuration is checked and applied. Objects live in
//! `wayland_objects::zwlr_output_*`.

use crate::state::{OutputId, State};

/// Value of `zwlr_output_head_v1.adaptive_sync`: VRR may be used on this output.
pub(crate) fn adaptive_sync_reported(state: &State, output_id: OutputId) -> bool {
    let Some(output) = state.outputs.try_get(output_id) else {
        return false;
    };
    output.vrr_capable
        && output.vrr_range.is_some()
        && state.config.output_vrr(&output.name) != crate::config::VrrMode::Off
}
```

### 1a-4. Notifications (`src/clients.rs`, `src/udev.rs`)
1. `Client`: after `refresh_workspace_protocols` add
   ```rust
   pub(crate) fn refresh_output_managers(
       &mut self,
       state: &mut State,
       dispatcher: &mut ClientDispatcher,
   ) {
       // Phase 1b replaces this body; the manager object does not exist yet.
       let _ = (state, dispatcher);
   }
   ```
2. `Client::process`: at the end of the `OutputStateChanged { output_id } => { … }` arm and
   of the `OutputRemoved { output_id } => { … }` arm add
   `self.refresh_output_managers(state, &mut dispatcher);`.
3. `ClientManagerAction`: add after `OutputRemoved { output_id: OutputId },`
   ```rust
   /// An output appeared; output-management heads must be announced.
   OutputHeadsChanged,
   ```
   and `ClientAction`: same variant `OutputHeadsChanged,` after its `OutputRemoved`.
   `ClientManager::process`: new arm (copy of `BackgroundEffectCapabilitiesChanged`):
   ```rust
   OutputHeadsChanged => {
       for client_id in self.set.iter().copied() {
           dispatcher.dispatch_to(client_id, ClientAction::OutputHeadsChanged);
       }
   }
   ```
   `Client::process`: `OutputHeadsChanged => self.refresh_output_managers(state, &mut dispatcher),`.
4. `Udev::on_drm_taken` (`src/udev.rs`): right after the
   `sync_output_nodes_for_backend(state, drm_id);` that follows the output loop add
   `dispatcher.dispatch(ClientManagerAction::OutputHeadsChanged);`.

### Tests (Phase 1a)

In `src/state.rs` tests:
1. `serial_number_prefers_the_descriptor_then_the_product_serial` —
   `serial_number_from(Some("  ABC123 \n"), 7) == "ABC123"`,
   `serial_number_from(Some("   "), 0x1234) == "0x00001234"`,
   `serial_number_from(None, 0) == ""`.

**Done when:** `cargo build` (no new warnings) and `cargo test` pass.

**Commit** (stage only this phase's files by name; message exactly):
```
Keep connector modes and EDID serials for output management

Store every advertised mode and the EDID serial on each output, add the
adaptive-sync value a head will report, and broadcast OutputHeadsChanged
when DRM bring-up adds outputs. Nothing consumes them yet.
```

---

## Phase 1b — Head, mode and manager objects (global not advertised yet)

**Goal:** the manager, head and mode objects report every output's state, with
`done`/serial, change diffs, removal and `release`. The global is registered in Phase 2b,
so real clients see no change.

### 1b-1. `src/wayland_objects/mod.rs`
- Add, in alphabetical order after `pub mod zwlr_layer_surface_v1;` (before any
  `pub mod zwlr_output_power…` and `pub mod zwlr_screencopy_frame_v1;`):
  `pub mod zwlr_output_head_v1;`, `pub mod zwlr_output_manager_v1;`,
  `pub mod zwlr_output_mode_v1;`.
- Delete the three `fake_obj!` lines `{ zwlr_output_manager_v1, ZwlrOutputManagerV1 },`,
  `{ zwlr_output_head_v1, ZwlrOutputHeadV1 },`, `{ zwlr_output_mode_v1, ZwlrOutputModeV1 },`.

### 1b-2. New file `src/wayland_objects/zwlr_output_mode_v1.rs`
```rust
//! `zwlr_output_mode_v1`: one advertised mode of one head. Server-created.

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Object, Parser, RequestResult},
    protocol_generated::{zwlr_output_mode_v1, WaylandId, ZwlrOutputHeadV1Id, ZwlrOutputModeV1Id},
    state::{GrabbedObject, OutputId, OutputMode, State},
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Debug)]
pub struct ZwlrOutputModeV1 {
    id: ZwlrOutputModeV1Id,
    head: Resolved<ZwlrOutputHeadV1Id>,
    output_id: OutputId,
    mode: OutputMode,
    finished: bool,
}

impl ZwlrOutputModeV1 {
    pub(crate) fn new(
        id: ZwlrOutputModeV1Id,
        head: Resolved<ZwlrOutputHeadV1Id>,
        output_id: OutputId,
        mode: OutputMode,
    ) -> Self {
        Self { id, head, output_id, mode, finished: false }
    }

    pub(crate) fn output_id(&self) -> OutputId {
        self.output_id
    }

    pub(crate) fn mode(&self) -> &OutputMode {
        &self.mode
    }

    pub(crate) fn send_properties(&self, preferred: bool, dispatcher: &mut ClientDispatcher) {
        self.send_event(
            zwlr_output_mode_v1::Event::Size { width: self.mode.width, height: self.mode.height },
            dispatcher,
        );
        if self.mode.refresh_millihz > 0 {
            self.send_event(
                zwlr_output_mode_v1::Event::Refresh { refresh: self.mode.refresh_millihz },
                dispatcher,
            );
        }
        if preferred {
            self.send_event(zwlr_output_mode_v1::Event::Preferred, dispatcher);
        }
    }

    /// The mode disappeared. The object stays until the client releases it.
    pub(crate) fn finish(&mut self, dispatcher: &mut ClientDispatcher) {
        if !self.finished {
            self.finished = true;
            self.send_event(zwlr_output_mode_v1::Event::Finished, dispatcher);
        }
    }
}

impl Object for ZwlrOutputModeV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        mut self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use zwlr_output_mode_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            Release => {
                if let Some(mut head) = self.head.try_grab(state) {
                    head.forget_mode(self.id);
                }
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }
}
```

### 1b-3. New file `src/wayland_objects/zwlr_output_head_v1.rs`
```rust
//! `zwlr_output_head_v1`: one tema `Output`, enabled or not. Server-created by
//! `ZwlrOutputManagerV1`. Inert (`output_id == None`) after `finished`.

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        zwlr_output_head_v1, WaylandId, ZwlrOutputHeadV1Id, ZwlrOutputManagerV1Id,
        ZwlrOutputModeV1Id,
    },
    state::{FractionalScale, GrabbedObject, OutputId, OutputMode, State},
    wayland_objects::{
        wl_display::WlDisplay, zwlr_output_mode_v1::ZwlrOutputModeV1,
    },
};

#[derive(Debug)]
struct HeadMode {
    mode: OutputMode,
    /// `None` once the client released the mode object.
    object: Option<Resolved<ZwlrOutputModeV1Id>>,
}

/// Mutable properties last sent to the client.
#[derive(Clone, Debug, PartialEq)]
struct HeadSnapshot {
    enabled: bool,
    current_mode: OutputMode,
    x: i32,
    y: i32,
    transform: i32,
    scale: FractionalScale,
    adaptive_sync: bool,
}

impl HeadSnapshot {
    fn of(state: &State, output_id: OutputId) -> Option<Self> {
        let output = state.outputs.try_get(output_id)?;
        Some(Self {
            enabled: output.enabled,
            current_mode: output.current_mode.clone(),
            x: output.x,
            y: output.y,
            transform: output.transform,
            scale: output.scale,
            adaptive_sync: crate::output_management::adaptive_sync_reported(state, output_id),
        })
    }
}

#[derive(Debug)]
pub struct ZwlrOutputHeadV1 {
    id: ZwlrOutputHeadV1Id,
    version: u32,
    manager: Resolved<ZwlrOutputManagerV1Id>,
    output_id: Option<OutputId>,
    modes: Vec<HeadMode>,
    sent: Option<HeadSnapshot>,
}

impl ZwlrOutputHeadV1 {
    pub(crate) fn new(
        id: ZwlrOutputHeadV1Id,
        version: u32,
        manager: Resolved<ZwlrOutputManagerV1Id>,
        output_id: OutputId,
    ) -> Self {
        Self { id, version, manager, output_id: Some(output_id), modes: Vec::new(), sent: None }
    }

    pub(crate) fn output_id(&self) -> Option<OutputId> {
        self.output_id
    }

    pub(crate) fn forget_mode(&mut self, mode: ZwlrOutputModeV1Id) {
        for slot in &mut self.modes {
            if slot.object.is_some_and(|object| object.wayland_id() == mode) {
                slot.object = None;
            }
        }
    }

    /// Name, description, physical size, make, model and serial: sent once.
    pub(crate) fn send_static(&self, state: &State, dispatcher: &mut ClientDispatcher) {
        let Some(output) = self.output_id.and_then(|id| state.outputs.try_get(id)) else {
            return;
        };
        self.send_event(zwlr_output_head_v1::Event::Name { name: output.name.clone() }, dispatcher);
        self.send_event(
            zwlr_output_head_v1::Event::Description { description: output.description.clone() },
            dispatcher,
        );
        if output.physical_width > 0 && output.physical_height > 0 {
            self.send_event(
                zwlr_output_head_v1::Event::PhysicalSize {
                    width: output.physical_width,
                    height: output.physical_height,
                },
                dispatcher,
            );
        }
        if self.version >= zwlr_output_head_v1::MAKE_SINCE && !output.make.is_empty() {
            self.send_event(zwlr_output_head_v1::Event::Make { make: output.make.clone() }, dispatcher);
        }
        if self.version >= zwlr_output_head_v1::MODEL_SINCE && !output.model.is_empty() {
            self.send_event(
                zwlr_output_head_v1::Event::Model { model: output.model.clone() },
                dispatcher,
            );
        }
        if self.version >= zwlr_output_head_v1::SERIAL_NUMBER_SINCE
            && !output.management.serial_number.is_empty()
        {
            self.send_event(
                zwlr_output_head_v1::Event::SerialNumber {
                    serial_number: output.management.serial_number.clone(),
                },
                dispatcher,
            );
        }
    }

    /// Send what changed since the last call. Returns `true` when anything was sent.
    pub(crate) fn sync(
        &mut self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) -> bool {
        let Some(output_id) = self.output_id else {
            return false;
        };
        let Some(snapshot) = HeadSnapshot::of(state, output_id) else {
            return false;
        };
        let (wanted, preferred) = {
            let output = &state.outputs[output_id];
            (output.management.modes.clone(), output.preferred_mode.clone())
        };
        let mut changed = false;

        let mut kept = Vec::new();
        for slot in std::mem::take(&mut self.modes) {
            if wanted.contains(&slot.mode) {
                kept.push(slot);
                continue;
            }
            if let Some(mut mode) = slot.object.and_then(|object| object.try_grab(state)) {
                mode.finish(dispatcher);
            }
            changed = true;
        }
        self.modes = kept;

        for mode in &wanted {
            if self.modes.iter().any(|slot| slot.mode == *mode) {
                continue;
            }
            let mode_id = client.allocate_server_object_id::<ZwlrOutputModeV1Id>();
            let head = Resolved::new(client.client_id(), self.id, client.object_id(self.id));
            let (resolved, mode_object) = client.insert_object(
                state,
                ZwlrOutputModeV1::new(mode_id, head, output_id, mode.clone()),
            );
            self.send_event(zwlr_output_head_v1::Event::Mode { mode: mode_id }, dispatcher);
            mode_object.send_properties(preferred.as_ref() == Some(mode), dispatcher);
            self.modes.push(HeadMode { mode: mode.clone(), object: Some(resolved) });
            changed = true;
        }

        let previous = self.sent.replace(snapshot.clone());
        let enabled_changed = previous.as_ref().map(|sent| sent.enabled) != Some(snapshot.enabled);
        if enabled_changed {
            self.send_event(
                zwlr_output_head_v1::Event::Enabled { enabled: i32::from(snapshot.enabled) },
                dispatcher,
            );
            changed = true;
        }
        if snapshot.enabled {
            // Re-enabled: every enabled-only property is sent again.
            let all = enabled_changed;
            if all || previous.as_ref().map(|sent| &sent.current_mode) != Some(&snapshot.current_mode) {
                if let Some(object) = self
                    .modes
                    .iter()
                    .find(|slot| slot.mode == snapshot.current_mode)
                    .and_then(|slot| slot.object)
                {
                    self.send_event(
                        zwlr_output_head_v1::Event::CurrentMode { mode: object.wayland_id() },
                        dispatcher,
                    );
                    changed = true;
                }
            }
            if all || previous.as_ref().map(|sent| (sent.x, sent.y)) != Some((snapshot.x, snapshot.y)) {
                self.send_event(
                    zwlr_output_head_v1::Event::Position { x: snapshot.x, y: snapshot.y },
                    dispatcher,
                );
                changed = true;
            }
            if all || previous.as_ref().map(|sent| sent.transform) != Some(snapshot.transform) {
                self.send_event(
                    zwlr_output_head_v1::Event::Transform { transform: snapshot.transform },
                    dispatcher,
                );
                changed = true;
            }
            if all || previous.as_ref().map(|sent| sent.scale) != Some(snapshot.scale) {
                self.send_event(
                    zwlr_output_head_v1::Event::Scale { scale: snapshot.scale.as_f64() as f32 },
                    dispatcher,
                );
                changed = true;
            }
        }
        if self.version >= zwlr_output_head_v1::ADAPTIVE_SYNC_SINCE
            && previous.as_ref().map(|sent| sent.adaptive_sync) != Some(snapshot.adaptive_sync)
        {
            let state_value = if snapshot.adaptive_sync {
                zwlr_output_head_v1::AdaptiveSyncState::Enabled
            } else {
                zwlr_output_head_v1::AdaptiveSyncState::Disabled
            };
            self.send_event(
                zwlr_output_head_v1::Event::AdaptiveSync { state: state_value as u32 },
                dispatcher,
            );
            changed = true;
        }
        changed
    }

    /// The output is gone: finish every live mode, then the head. The head becomes inert.
    pub(crate) fn finish(&mut self, state: &mut State, dispatcher: &mut ClientDispatcher) {
        for slot in std::mem::take(&mut self.modes) {
            if let Some(mut mode) = slot.object.and_then(|object| object.try_grab(state)) {
                mode.finish(dispatcher);
            }
        }
        if self.output_id.take().is_some() {
            self.send_event(zwlr_output_head_v1::Event::Finished, dispatcher);
        }
    }
}

impl Object for ZwlrOutputHeadV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        mut self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use zwlr_output_head_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            Release => {
                if let (Some(output_id), Some(mut manager)) =
                    (self.output_id, self.manager.try_grab(state))
                {
                    manager.forget_head(output_id);
                }
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }
}
```
Notes for the implementer:
- `Resolved::wayland_id()` (`src/clients.rs:96`) returns the typed id; `Resolved` is `Copy`.
- `state.outputs[output_id]` uses `IndexMap`'s `Index` impl (used in
  `State::apply_output_scales_from_config`).

### 1b-4. New file `src/wayland_objects/zwlr_output_manager_v1.rs`
```rust
//! `zwlr_output_manager_v1`, advertised at version 4 (Phase 2b registers it).
//!
//! One head per `Output` in `state.outputs`, sorted by `OutputId`. Each `done` bumps this
//! manager's serial. `stop` sends `finished` and deletes the manager; heads and modes
//! stay as inert client objects.

use std::collections::BTreeMap;

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    globals::Global,
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        zwlr_output_manager_v1, Constants, NewId, WaylandId, ZwlrOutputHeadV1Id,
        ZwlrOutputManagerV1Id,
    },
    state::{GrabbedObject, OutputId, State},
    wayland_objects::{wl_display::WlDisplay, zwlr_output_head_v1::ZwlrOutputHeadV1},
};

#[derive(Debug)]
pub struct ZwlrOutputManagerV1Global;

impl ZwlrOutputManagerV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for ZwlrOutputManagerV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (ZwlrOutputManagerV1::INTERFACE_NAME, ZwlrOutputManagerV1::INTERFACE_VERSION)
    }

    fn bind(
        &mut self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        version: u32,
        dispatcher: &mut ClientDispatcher,
    ) {
        let id = ZwlrOutputManagerV1Id::from(id);
        let (manager, _) = client.insert_object(state, ZwlrOutputManagerV1::new(id, version));
        let mut manager = manager.grab(state);
        manager.sync(client, state, dispatcher, true);
    }
}

#[derive(Debug)]
pub struct ZwlrOutputManagerV1 {
    id: ZwlrOutputManagerV1Id,
    version: u32,
    serial: u32,
    /// `None`: the client released that head; never re-announced for this output.
    heads: BTreeMap<OutputId, Option<Resolved<ZwlrOutputHeadV1Id>>>,
}

impl ZwlrOutputManagerV1 {
    pub fn new(id: ZwlrOutputManagerV1Id, version: u32) -> Self {
        Self { id, version, serial: 0, heads: BTreeMap::new() }
    }

    pub(crate) fn serial(&self) -> u32 {
        self.serial
    }

    pub(crate) fn version(&self) -> u32 {
        self.version
    }

    /// Outputs whose head the client still holds; a configuration must name them all.
    pub(crate) fn live_head_outputs(&self, state: &State) -> Vec<OutputId> {
        self.heads
            .iter()
            .filter(|(output_id, head)| head.is_some() && state.outputs.try_get(**output_id).is_some())
            .map(|(output_id, _)| *output_id)
            .collect()
    }

    pub(crate) fn forget_head(&mut self, output_id: OutputId) {
        if let Some(slot) = self.heads.get_mut(&output_id) {
            *slot = None;
        }
    }

    fn announce_head(
        &mut self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        output_id: OutputId,
    ) {
        let head_id = client.allocate_server_object_id::<ZwlrOutputHeadV1Id>();
        let manager = Resolved::new(client.client_id(), self.id, client.object_id(self.id));
        let (head, _) =
            client.insert_object(state, ZwlrOutputHeadV1::new(head_id, self.version, manager, output_id));
        self.heads.insert(output_id, Some(head));
        self.send_event(zwlr_output_manager_v1::Event::Head { head: head_id }, dispatcher);
        let mut head = head.grab(state);
        head.send_static(state, dispatcher);
        head.sync(client, state, dispatcher);
    }

    /// Bring this client's heads up to date. Sends `done` with a new serial when
    /// anything was sent, or always when `force_done`.
    pub(crate) fn sync(
        &mut self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        force_done: bool,
    ) {
        let mut changed = false;
        let gone: Vec<OutputId> = self
            .heads
            .keys()
            .copied()
            .filter(|output_id| state.outputs.try_get(*output_id).is_none())
            .collect();
        for output_id in gone {
            if let Some(Some(head)) = self.heads.remove(&output_id) {
                if let Some(mut head) = head.try_grab(state) {
                    head.finish(state, dispatcher);
                }
            }
            changed = true;
        }
        let mut output_ids: Vec<OutputId> = state.outputs.iter().map(|(id, _)| id).collect();
        output_ids.sort_unstable();
        for output_id in output_ids {
            match self.heads.get(&output_id).copied() {
                None => {
                    self.announce_head(client, state, dispatcher, output_id);
                    changed = true;
                }
                Some(Some(head)) => {
                    if let Some(mut head) = head.try_grab(state) {
                        changed |= head.sync(client, state, dispatcher);
                    }
                }
                Some(None) => {}
            }
        }
        if changed || force_done {
            self.serial = self.serial.wrapping_add(1);
            self.send_event(zwlr_output_manager_v1::Event::Done { serial: self.serial }, dispatcher);
        }
    }
}

impl Object for ZwlrOutputManagerV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        mut self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use zwlr_output_manager_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            CreateConfiguration { id, serial } => {
                // Phase 2b replaces this arm. The global is not advertised before that.
                let _ = (id, serial);
                log::warn!("zwlr_output_manager_v1.create_configuration before Phase 2b");
            }
            Stop => {
                self.send_event(zwlr_output_manager_v1::Event::Finished, dispatcher);
                self.heads.clear();
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }
}
```

### 1b-5. `Client::refresh_output_managers` (`src/clients.rs`)
Replace the placeholder body from Phase 1a with
```rust
let managers = self
    .iter_resolved_of::<ZwlrOutputManagerV1Id>(state)
    .collect::<Vec<_>>();
for manager in managers {
    let Some(mut manager) = manager.try_grab(state) else {
        continue;
    };
    manager.sync(self, state, dispatcher, false);
}
```
and add `ZwlrOutputManagerV1Id` to the `protocol_generated` use list of `src/clients.rs`.

### Tests (Phase 1b)

In `src/wayland_objects/zwlr_output_manager_v1.rs` `#[cfg(test)] mod tests` (copy
`events`/`sent` from "Shared test helpers"). Fixture: `state_for_tests()`, two outputs
`test_output(BackendOutputRef::new(DrmId::from(1usize)), 1, 0, 0, 1920, 1080, "DP-1")` and
`(…, 2, 1920, 0, 2560, 1440, "HDMI-A-1")`; for each set
`management.modes = vec![current_mode.clone(), OutputMode { width: 1280, height: 720, refresh_millihz: 60_000 }]`
and `preferred_mode = Some(current_mode.clone())`. `let (mut client, mut dispatcher) = test_client_and_dispatcher(1);` then, in its own
statement, `let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);` and
`ZwlrOutputManagerV1Global.bind(&mut client, &mut state, NewId::from(5), 4, &mut client_dispatcher);`
(two statements, as `zwp_idle_inhibit_manager_v1.rs` tests do; one expression is E0502).
Requests are dispatched with the `request`/`dispatch`/`closed` helpers copied from
`src/wayland_objects/zwp_idle_inhibit_manager_v1.rs:124-162` (adapt the `Fixture` fields). Head ids are read back from
`client.resolve(ZwlrOutputManagerV1Id::from(5), &state).unwrap().rref(&state).heads`.
1. `binding_announces_every_output_then_done` — manager object 5 sent opcode 0 twice and
   opcode 1 (`done`) once with arg `1`; first head sent opcode 0 (`name`) and opcode 4
   (`enabled`, arg 1), 6 (`position`, args `[0, 0]`), 8 (`scale`, arg `256`).
2. `each_distinct_mode_gets_one_object_and_the_current_one_is_preferred` — for each
   head separately: it sent opcode 3 twice (mode ids from those events' first arg); of
   those two mode objects exactly one sent opcode 2 (`preferred`); that head's opcode 5
   arg is that mode's id.
3. `a_moved_output_sends_only_its_position_and_a_new_serial` — clear the dispatcher
   (`dispatcher = Dispatcher::default()`), set output 1 `x = 100`, call
   `client.refresh_output_managers`; first head sent opcode 6 with `[100, 0]`, did not
   send opcode 0; second head sent nothing; manager sent `done` with `2`.
4. `nothing_changed_sends_no_done` — refresh again with no change: no event at all.
5. `a_removed_output_finishes_its_modes_then_its_head` — `state.outputs.remove(first)`
   then refresh: both mode objects of that head sent opcode 3, head sent opcode 9,
   manager sent `done`; the manager map no longer has that output.
6. `a_disabled_output_reports_enabled_zero_without_position` — before binding set the
   second output `enabled = false`; its head sent opcode 4 with arg 0 and no opcode 6/5/7/8.
7. `released_head_is_not_announced_again` — dispatch head `release` (opcode 0, no args)
   on the first head; then refresh: manager did not send opcode 0; map entry is `None`.
8. `stop_sends_finished_and_deletes_the_manager` — dispatch opcode 1 on the manager:
   opcode 2 sent; `client.contains_object(ZwlrOutputManagerV1Id::from(5), &state)` false.
9. `version_one_omits_make_model_serial_and_adaptive_sync` — set `make = "DEL"`,
   `management.serial_number = "X"`, bind with version 1: no head opcode 10, 12 or 13.

**Done when:** `cargo build` (no new warnings) and `cargo test` pass; no global added.

**Commit** (stage only this phase's files by name; message exactly):
```
Report outputs as wlr output-management heads and modes

Add zwlr_output_manager_v1, zwlr_output_head_v1 and zwlr_output_mode_v1
objects that announce every output and its modes, send only changes with a
new serial, and finish heads of removed outputs. Not advertised yet.
```

---

## Phase 2a — Configuration planner

**Goal:** the pure checks a configuration goes through (`plan_configuration`) and the
`apply_configuration` entry point exist and are tested. No protocol object uses them yet.

### 2a-1. `src/output_management.rs` — requests, plan, gates, apply
Append:
```rust
use crate::{
    runner::Dispatcher,
    state::{snap_scale, FractionalScale, Output, OutputMode},
};

/// Accepted distance between a custom refresh and an advertised one.
const CUSTOM_REFRESH_TOLERANCE_MHZ: i32 = 500;
const MIN_SCALE: f64 = 0.25;
const MAX_SCALE: f64 = 10.0;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ModeRequest {
    /// `set_mode` with one of the head's mode objects.
    Advertised(OutputMode),
    /// `set_custom_mode`; `refresh_millihz == 0` means unspecified.
    Custom { width: i32, height: i32, refresh_millihz: i32 },
}

/// One `zwlr_output_configuration_head_v1`'s properties. `None` = not set.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct HeadSettings {
    pub mode: Option<ModeRequest>,
    pub position: Option<(i32, i32)>,
    pub transform: Option<i32>,
    pub scale: Option<f64>,
    pub adaptive_sync: Option<bool>,
}

/// One head of a configuration, as `apply`/`test` sees it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HeadRequest {
    pub output_id: OutputId,
    pub enabled: bool,
    pub settings: HeadSettings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ApplyKind {
    Test,
    Apply,
}

/// Why a configuration got `failed`. Logged at info level.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ConfigFailure {
    SessionInactive,
    OutputGone,
    NoEnabledOutput,
    UnsupportedTransform(i32),
    UnknownMode,
    ScaleOutOfRange,
    ScaleDoesNotFit,
    PositionOverflow,
    AdaptiveSyncUnsupported,
    /// A change a later phase implements.
    NotSupportedYet(&'static str),
    Drm(String),
}

/// What one output becomes.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HeadTarget {
    pub output_id: OutputId,
    pub enabled: bool,
    pub mode: OutputMode,
    pub x: i32,
    pub y: i32,
    /// Scale the output will have (requested and snapped, or kept).
    pub scale: FractionalScale,
    /// `Some` when the client set the scale; stored as the runtime override.
    pub scale_override: Option<FractionalScale>,
    pub adaptive_sync: Option<bool>,
}

fn resolve_mode(output: &Output, request: &ModeRequest) -> Result<OutputMode, ConfigFailure> {
    let modes = &output.management.modes;
    match request {
        ModeRequest::Advertised(mode) => {
            modes.contains(mode).then(|| mode.clone()).ok_or(ConfigFailure::UnknownMode)
        }
        ModeRequest::Custom { width, height, refresh_millihz } => {
            let same_size = modes
                .iter()
                .filter(|mode| mode.width == *width && mode.height == *height);
            if *refresh_millihz == 0 {
                if output.current_mode.width == *width && output.current_mode.height == *height {
                    return Ok(output.current_mode.clone());
                }
                return same_size
                    .max_by_key(|mode| mode.refresh_millihz)
                    .cloned()
                    .ok_or(ConfigFailure::UnknownMode);
            }
            same_size
                .min_by_key(|mode| (mode.refresh_millihz - refresh_millihz).abs())
                .filter(|mode| {
                    (mode.refresh_millihz - refresh_millihz).abs() <= CUSTOM_REFRESH_TOLERANCE_MHZ
                })
                .cloned()
                .ok_or(ConfigFailure::UnknownMode)
        }
    }
}

fn checked_scale(requested: f64, mode: &OutputMode) -> Result<FractionalScale, ConfigFailure> {
    if !(MIN_SCALE..=MAX_SCALE).contains(&requested) {
        return Err(ConfigFailure::ScaleOutOfRange);
    }
    let wanted = FractionalScale::try_from_f64(requested).ok_or(ConfigFailure::ScaleOutOfRange)?;
    snap_scale(mode.width, mode.height, wanted).ok_or(ConfigFailure::ScaleDoesNotFit)
}

/// Check every head and compute what it becomes. Pure: `State` is not changed.
pub(crate) fn plan_configuration(
    state: &State,
    requests: &[HeadRequest],
) -> Result<Vec<HeadTarget>, ConfigFailure> {
    if !state.session_active {
        return Err(ConfigFailure::SessionInactive);
    }
    let mut targets = Vec::with_capacity(requests.len());
    for request in requests {
        let output = state
            .outputs
            .try_get(request.output_id)
            .ok_or(ConfigFailure::OutputGone)?;
        let settings = &request.settings;
        if !request.enabled {
            targets.push(HeadTarget {
                output_id: request.output_id,
                enabled: false,
                mode: output.current_mode.clone(),
                x: output.x,
                y: output.y,
                scale: output.scale,
                scale_override: None,
                adaptive_sync: None,
            });
            continue;
        }
        if let Some(transform) = settings.transform.filter(|transform| *transform != 0) {
            return Err(ConfigFailure::UnsupportedTransform(transform));
        }
        let mode = match &settings.mode {
            Some(request) => resolve_mode(output, request)?,
            None => output.current_mode.clone(),
        };
        let scale_override = settings
            .scale
            .map(|scale| checked_scale(scale, &mode))
            .transpose()?;
        let scale = match scale_override {
            Some(scale) => scale,
            None if mode == output.current_mode => output.scale,
            None => snap_scale(mode.width, mode.height, output.scale).unwrap_or(FractionalScale::ONE),
        };
        let (x, y) = settings.position.unwrap_or((output.x, output.y));
        let width = scale.logical_length(mode.width);
        let height = scale.logical_length(mode.height);
        if width <= 0 || height <= 0 || x.checked_add(width).is_none() || y.checked_add(height).is_none() {
            return Err(ConfigFailure::PositionOverflow);
        }
        if settings.adaptive_sync == Some(true) && !(output.vrr_capable && output.vrr_range.is_some()) {
            return Err(ConfigFailure::AdaptiveSyncUnsupported);
        }
        targets.push(HeadTarget {
            output_id: request.output_id,
            enabled: true,
            mode,
            x,
            y,
            scale,
            scale_override,
            adaptive_sync: settings.adaptive_sync,
        });
    }
    let enabled_after = state
        .outputs
        .iter()
        .filter(|(output_id, output)| {
            match targets.iter().find(|target| target.output_id == *output_id) {
                Some(target) => target.enabled,
                None => output.enabled,
            }
        })
        .count();
    if enabled_after == 0 {
        return Err(ConfigFailure::NoEnabledOutput);
    }
    Ok(targets)
}

/// Changes not implemented yet. Later phases delete one line each; Phase 6 deletes
/// the function and its call.
fn unsupported_change(state: &State, target: &HeadTarget) -> Option<&'static str> {
    let output = state.outputs.try_get(target.output_id)?;
    if target.enabled != output.enabled {
        return Some("enable/disable");
    }
    if !target.enabled {
        return None;
    }
    if target.mode != output.current_mode {
        return Some("mode");
    }
    if (target.x, target.y) != (output.x, output.y) {
        return Some("position");
    }
    if target.scale != output.scale {
        return Some("scale");
    }
    if target
        .adaptive_sync
        .is_some_and(|enabled| enabled != adaptive_sync_reported(state, target.output_id))
    {
        return Some("adaptive sync");
    }
    None
}

/// `apply` or `test` one configuration: all heads or none. Phase 3, 4c, 5b and 6
/// replace this function with the complete listing given there.
pub(crate) fn apply_configuration(
    state: &mut State,
    _dispatcher: &mut Dispatcher,
    requests: &[HeadRequest],
    _kind: ApplyKind,
) -> Result<(), ConfigFailure> {
    let targets = plan_configuration(state, requests)?;
    if let Some(what) = targets.iter().find_map(|target| unsupported_change(state, target)) {
        return Err(ConfigFailure::NotSupportedYet(what));
    }
    Ok(())
}
```
`snap_scale` is `pub fn` in `src/state.rs` — check; if it is private, make it `pub(crate)`.

### Tests (Phase 2a)

`src/output_management.rs` `#[cfg(test)] mod tests` — two outputs as in Phase 1
(`DP-1` 1920x1080 at 0,0 and `HDMI-A-1` 2560x1440 at 1920,0, modes = current + 1280x720@60000
+ for DP-1 also `1920x1080@143_855`):
1. `an_unchanged_configuration_plans_the_current_state` — both enabled, empty settings →
   targets equal current x/y/mode/scale, `scale_override == None`; `apply_configuration`
   with `Test` and `Apply` return `Ok`.
2. `a_non_normal_transform_fails` → `Err(UnsupportedTransform(1))`.
3. `custom_mode_matches_the_closest_advertised_refresh` — DP-1 `Custom { 1920, 1080,
   144_000 }` → `143_855`; `Custom { 1920, 1080, 120_000 }` → `Err(UnknownMode)`;
   `Custom { 1920, 1080, 0 }` → the current mode; `Custom { 800, 600, 0 }` → `UnknownMode`.
4. `scale_is_bounded_and_snapped` — `0.1` → `ScaleOutOfRange`; `1.25` on 1920x1080 →
   `FractionalScale::from_v120(150)`; `1.33` → the value `snap_scale(1920, 1080,
   try_from_f64(1.33))` returns.
5. `disabling_every_output_fails` → `Err(NoEnabledOutput)`.
6. `adaptive_sync_on_a_fixed_output_fails` → `Err(AdaptiveSyncUnsupported)`.
7. `an_inactive_session_fails` — `state.session_active = false` → `SessionInactive`.
8. `a_real_change_is_not_supported_yet` — position change → `Err(NotSupportedYet("position"))`.

**Done when:** `cargo build` (no new warnings) and `cargo test` pass.

**Commit** (stage only this phase's files by name; message exactly):
```
Plan output configurations without applying them

Add the pure planner for wlr output-management configurations: advertised
and custom modes, bounded snapped scales, positions, normal transform only,
adaptive-sync capability and at least one enabled output. Unused so far.
```

---

## Phase 2b — Configuration objects, the global, and the sandbox rule

**Goal:** `create_configuration`, `enable_head`, `disable_head`, all `set_*`, `apply`,
`test`, `destroy` work with every protocol error; stale serials get `cancelled`; a
configuration equal to the current state gets `succeeded`; any real change gets `failed`.
The global is advertised and hidden from sandboxed clients.

### 2b-1. `src/wayland_objects/mod.rs` and the head accessor
- Add `pub mod zwlr_output_configuration_head_v1;` and
  `pub mod zwlr_output_configuration_v1;` right after `pub mod zwlr_layer_surface_v1;`
  (alphabetical: both sort before `zwlr_output_head_v1`).
- Delete the `fake_obj!` lines `{ zwlr_output_configuration_v1, ZwlrOutputConfigurationV1 },`
  and `{ zwlr_output_configuration_head_v1, ZwlrOutputConfigurationHeadV1 },`.
- `ZwlrOutputHeadV1` (`src/wayland_objects/zwlr_output_head_v1.rs`): add
  ```rust
  pub(crate) fn manager(&self) -> Resolved<ZwlrOutputManagerV1Id> {
      self.manager
  }
  ```

### 2b-2. New file `src/wayland_objects/zwlr_output_configuration_head_v1.rs`
```rust
//! `zwlr_output_configuration_head_v1`: settings for one enabled head of one configuration.
//! Destroyed with its configuration.

use crate::{
    clients::{Client, ClientDispatcher, RawRequest},
    object::{Object, Parser, RequestResult},
    output_management::{HeadSettings, ModeRequest},
    protocol_generated::{zwlr_output_configuration_head_v1, WaylandId, ZwlrOutputConfigurationHeadV1Id},
    state::{GrabbedObject, OutputId, State},
};

use zwlr_output_configuration_head_v1::Error;

#[derive(Debug)]
pub struct ZwlrOutputConfigurationHeadV1 {
    id: ZwlrOutputConfigurationHeadV1Id,
    /// `None` when the head was already inert.
    output_id: Option<OutputId>,
    settings: HeadSettings,
}

impl ZwlrOutputConfigurationHeadV1 {
    pub(crate) fn new(id: ZwlrOutputConfigurationHeadV1Id, output_id: Option<OutputId>) -> Self {
        Self { id, output_id, settings: HeadSettings::default() }
    }

    pub(crate) fn settings(&self) -> &HeadSettings {
        &self.settings
    }

    fn fail(&self, client: &mut Client, dispatcher: &mut ClientDispatcher, code: Error, message: &str) {
        client.protocol_violation_disconnect(dispatcher, self.id.into(), code as u32, message);
    }
}

impl Object for ZwlrOutputConfigurationHeadV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        mut self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use zwlr_output_configuration_head_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            SetMode { mode } => {
                if self.settings.mode.is_some() {
                    self.fail(client, dispatcher, Error::AlreadySet, "mode already set");
                    return Ok(());
                }
                let mode = client.resolve_or_disconnect(mode, state, dispatcher)?;
                let mode = mode.rref(state);
                if self.output_id.is_some_and(|output_id| output_id != mode.output_id()) {
                    self.fail(client, dispatcher, Error::InvalidMode, "mode belongs to another head");
                    return Ok(());
                }
                self.settings.mode = Some(ModeRequest::Advertised(mode.mode().clone()));
            }
            SetCustomMode { width, height, refresh } => {
                if self.settings.mode.is_some() {
                    self.fail(client, dispatcher, Error::AlreadySet, "mode already set");
                    return Ok(());
                }
                if width <= 0 || height <= 0 || refresh < 0 {
                    self.fail(client, dispatcher, Error::InvalidCustomMode, "invalid custom mode");
                    return Ok(());
                }
                self.settings.mode =
                    Some(ModeRequest::Custom { width, height, refresh_millihz: refresh });
            }
            SetPosition { x, y } => {
                if self.settings.position.is_some() {
                    self.fail(client, dispatcher, Error::AlreadySet, "position already set");
                    return Ok(());
                }
                self.settings.position = Some((x, y));
            }
            SetTransform { transform } => {
                if self.settings.transform.is_some() {
                    self.fail(client, dispatcher, Error::AlreadySet, "transform already set");
                    return Ok(());
                }
                if !(0..=7).contains(&transform) {
                    self.fail(client, dispatcher, Error::InvalidTransform, "transform outside wl_output.transform");
                    return Ok(());
                }
                self.settings.transform = Some(transform);
            }
            SetScale { scale } => {
                if self.settings.scale.is_some() {
                    self.fail(client, dispatcher, Error::AlreadySet, "scale already set");
                    return Ok(());
                }
                if !(scale > 0.0) {
                    self.fail(client, dispatcher, Error::InvalidScale, "scale must be positive");
                    return Ok(());
                }
                self.settings.scale = Some(f64::from(scale));
            }
            SetAdaptiveSync { state: value } => {
                if self.settings.adaptive_sync.is_some() {
                    self.fail(client, dispatcher, Error::AlreadySet, "adaptive sync already set");
                    return Ok(());
                }
                let enabled = match value {
                    0 => false,
                    1 => true,
                    _ => {
                        self.fail(
                            client,
                            dispatcher,
                            Error::InvalidAdaptiveSyncState,
                            "adaptive sync state outside the enum",
                        );
                        return Ok(());
                    }
                };
                self.settings.adaptive_sync = Some(enabled);
            }
        }
        Ok(())
    }
}
```
(The arm binds the request field `state` as `value` because `state` is the `State`
parameter.)

### 2b-3. New file `src/wayland_objects/zwlr_output_configuration_v1.rs`
```rust
//! `zwlr_output_configuration_v1`: a full output configuration, applied or tested once.

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Object, Parser, RequestResult},
    output_management::{apply_configuration, ApplyKind, HeadRequest, HeadSettings},
    protocol_generated::{
        zwlr_output_configuration_v1, WaylandId, ZwlrOutputConfigurationHeadV1Id,
        ZwlrOutputConfigurationV1Id, ZwlrOutputHeadV1Id, ZwlrOutputManagerV1Id,
    },
    state::{GrabbedObject, OutputId, State},
    wayland_objects::{
        wl_display::WlDisplay, zwlr_output_configuration_head_v1::ZwlrOutputConfigurationHeadV1,
    },
};

use zwlr_output_configuration_v1::{Error, Event};

#[derive(Debug)]
struct ConfiguredHead {
    head: Resolved<ZwlrOutputHeadV1Id>,
    output_id: Option<OutputId>,
    /// `None`: `disable_head`.
    settings: Option<Resolved<ZwlrOutputConfigurationHeadV1Id>>,
}

#[derive(Debug)]
pub struct ZwlrOutputConfigurationV1 {
    id: ZwlrOutputConfigurationV1Id,
    manager: Resolved<ZwlrOutputManagerV1Id>,
    serial: u32,
    used: bool,
    heads: Vec<ConfiguredHead>,
}

impl ZwlrOutputConfigurationV1 {
    pub(crate) fn new(
        id: ZwlrOutputConfigurationV1Id,
        manager: Resolved<ZwlrOutputManagerV1Id>,
        serial: u32,
    ) -> Self {
        Self { id, manager, serial, used: false, heads: Vec::new() }
    }

    fn violation(&self, client: &mut Client, dispatcher: &mut ClientDispatcher, code: Error, message: &str) {
        client.protocol_violation_disconnect(dispatcher, self.id.into(), code as u32, message);
    }

    /// `false` (and the client disconnected) when the request is not allowed.
    fn check_unused(&self, client: &mut Client, dispatcher: &mut ClientDispatcher) -> bool {
        if self.used {
            self.violation(client, dispatcher, Error::AlreadyUsed, "configuration already applied or tested");
            return false;
        }
        true
    }

    fn add_head(
        &mut self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        head: ZwlrOutputHeadV1Id,
        settings_id: Option<ZwlrOutputConfigurationHeadV1Id>,
    ) -> RequestResult {
        if !self.check_unused(client, dispatcher) {
            return Ok(());
        }
        let head = client.resolve_or_disconnect(head, state, dispatcher)?;
        if self.heads.iter().any(|configured| configured.head == head) {
            self.violation(client, dispatcher, Error::AlreadyConfiguredHead, "head configured twice");
            return Ok(());
        }
        // A head of another manager names no output here (DEFAULT, no spec error fits).
        let output_id = {
            let head = head.rref(state);
            (head.manager() == self.manager).then(|| head.output_id()).flatten()
        };
        let settings = settings_id.map(|id| {
            client
                .insert_object(state, ZwlrOutputConfigurationHeadV1::new(id, output_id))
                .0
        });
        self.heads.push(ConfiguredHead { head, output_id, settings });
        Ok(())
    }

    fn evaluate(
        &mut self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        kind: ApplyKind,
    ) {
        if !self.check_unused(client, dispatcher) {
            return;
        }
        self.used = true;
        let Some(mut manager) = self.manager.try_grab(state) else {
            self.send_event(Event::Cancelled, dispatcher);
            return;
        };
        manager.sync(client, state, dispatcher, false);
        let serial = manager.serial();
        let live = manager.live_head_outputs(state);
        drop(manager);
        if serial != self.serial {
            self.send_event(Event::Cancelled, dispatcher);
            return;
        }
        if let Some(missing) = live
            .iter()
            .find(|output_id| !self.heads.iter().any(|head| head.output_id == Some(**output_id)))
        {
            let name = state.outputs.try_get(*missing).map(|output| output.name.clone()).unwrap_or_default();
            self.violation(
                client,
                dispatcher,
                Error::UnconfiguredHead,
                &format!("head {name} is not configured"),
            );
            return;
        }
        let requests: Vec<HeadRequest> = self
            .heads
            .iter()
            .filter_map(|head| {
                let output_id = head.output_id?;
                state.outputs.try_get(output_id)?;
                let settings = match head.settings {
                    Some(settings) => settings.try_ref(state)?.settings().clone(),
                    None => HeadSettings::default(),
                };
                Some(HeadRequest { output_id, enabled: head.settings.is_some(), settings })
            })
            .collect();
        match apply_configuration(state, dispatcher, &requests, kind) {
            Ok(()) => self.send_event(Event::Succeeded, dispatcher),
            Err(failure) => {
                log::info!("output configuration {kind:?} failed: {failure:?}");
                self.send_event(Event::Failed, dispatcher);
            }
        }
    }
}

impl Object for ZwlrOutputConfigurationV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        mut self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use zwlr_output_configuration_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            EnableHead { id, head } => self.add_head(client, state, dispatcher, head, Some(id))?,
            DisableHead { head } => self.add_head(client, state, dispatcher, head, None)?,
            Apply => self.evaluate(client, state, dispatcher, ApplyKind::Apply),
            Test => self.evaluate(client, state, dispatcher, ApplyKind::Test),
            Destroy => {
                for head in std::mem::take(&mut self.heads) {
                    if let Some(settings) = head.settings {
                        if client.contains_object(settings.wayland_id(), state) {
                            client.delete_id(&WlDisplay::default(), state, dispatcher, settings.wayland_id().into());
                        }
                    }
                }
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }
}
```
Notes: `apply_configuration` takes `&mut Dispatcher`; pass `dispatcher` (a
`ClientDispatcher` derefs to `Dispatcher`, as in `ExtWorkspaceManagerV1::on`'s call to
`publish_workspace_state_changed`). If deref does not happen automatically, write
`&mut *dispatcher`. `client.insert_object(...).0` is `Resolved<ZwlrOutputConfigurationHeadV1Id>`.

### 2b-4. Manager: create the configuration
In `ZwlrOutputManagerV1::on`, replace the Phase 1b `CreateConfiguration` arm with
```rust
CreateConfiguration { id, serial } => {
    let manager = Resolved::new(client.client_id(), self.id, client.object_id(self.id));
    client.insert_object(state, ZwlrOutputConfigurationV1::new(id, manager, serial));
}
```
and import `zwlr_output_configuration_v1::ZwlrOutputConfigurationV1`.

### 2b-5. Register and classify the global
- `src/globals.rs`: import `zwlr_output_manager_v1::ZwlrOutputManagerV1Global` and add
  `ZwlrOutputManagerV1Global::new,` after `ZxdgOutputManagerV1Global::new,` in
  `Globals::initialize`.
- `src/security_context.rs`: do **not** add it to `SANDBOX_ALLOWED_INTERFACES`
  (hidden: a sandboxed app must not reconfigure monitors; Hyprland hides it too). Tests:
  in `hidden_globals_from_the_decision_table_are_hidden` add `"zwlr_output_manager_v1",`
  after `"zwlr_gamma_control_manager_v1",`; in `an_unknown_interface_is_hidden` delete the
  line `assert!(!sandbox_may_see("zwlr_output_manager_v1"));` (it is no longer unknown).
  (If `OUTPUT_POWER_PLAN.md` already edited these lists, keep its lines.)

### Tests (Phase 2b)

`src/wayland_objects/zwlr_output_configuration_v1.rs` tests (fixture from Phase 1b + a bound
manager id 5; configuration id 10, config-head ids 11, 12; requests built with
the `request`/`dispatch`/`closed` helpers copied from
`src/wayland_objects/zwp_idle_inhibit_manager_v1.rs:124-162`; head ids from the manager's
`heads` map; mode ids from the first argument of each head's opcode-3 events, decoded with
`events`):
1. `an_identical_configuration_succeeds` — enable both heads (opcode 0, words `[11, head1]`,
   `[12, head2]`), apply (opcode 2): configuration sent opcode 0.
2. `a_stale_serial_is_cancelled` — create with serial 0 (manager serial is 1): apply → opcode 2.
3. `a_hotplug_not_yet_seen_cancels` — create with serial 1, then
   `state.outputs.try_get_mut(first).unwrap().x = 5` (no refresh), apply → manager sent
   `done` 2 and the configuration sent opcode 2.
4. `omitting_a_head_is_a_protocol_error` — enable only head1, apply: client closed and
   `wl_display.error` code 2.
5. `the_same_head_twice_is_a_protocol_error` — enable head1, disable head1: code 1.
6. `a_request_after_apply_is_a_protocol_error` — apply then test: code 3.
7. `config_head_errors` — one test per error: second `set_position` → 1; `set_mode` with a
   mode object of the other head → 2; `set_custom_mode(0, 1080, 0)` → 3;
   `set_transform(8)` → 4; `set_scale(0)` → 5; `set_adaptive_sync(2)` → 6.
8. `a_position_change_fails_for_now` — `set_position(100, 0)` on head1 → opcode 1.
9. `destroy_deletes_the_configuration_heads` — after destroy, ids 10 and 11 are gone.
10. `test_never_changes_state` — test an identical config, state unchanged, opcode 0 sent.
11. `a_head_of_another_manager_is_ignored` — bind a second manager (id 6); configuration
    from manager 5 enables manager 6's head for DP-1 (config-head id 11) and manager 5's
    head for HDMI-A-1 (id 12), then applies: client closed with `wl_display.error`
    code 2 (`unconfigured_head`, DP-1 is not named).

`src/security_context.rs`: the two edited tests pass. `src/globals.rs` (or the manager
file): `the_output_manager_global_is_advertised_at_version_four` — after
`Globals::initialize`, `contains_interface("zwlr_output_manager_v1")` and the global's
`interface() == ("zwlr_output_manager_v1", 4)`; and
`sandboxed_clients_do_not_see_the_output_manager` —
`ClientClass { xwayland: false, sandboxed: true }.may_see(&*ZwlrOutputManagerV1Global::new())`
is `false`.

**Done when:** `cargo build` (no new warnings) and `cargo test` pass; on a session,
`wlr-randr` lists outputs, `wlr-randr --output DP-1 --on` (no change) succeeds and
`--pos 100,0` reports failure.

**Commit** (stage only this phase's files by name; message exactly):
```
Advertise wlr output management with validated configurations

Register zwlr_output_manager_v1, hidden from sandboxed clients, and add
configuration objects with every protocol error and cancelled on a stale
serial. Unchanged configurations succeed; real changes still fail.
```

---

## Phase 3 — Position and scale

**Goal:** `set_position` and `set_scale` apply, with windows, layer surfaces, cursor,
fractional scale, `wl_output`/`xdg_output` and heads following; a config reload drops the
client's scale only for outputs whose `[output.scales]` entry changed.

### 3a. `src/state.rs`
1. `OutputManagementState`: add
   ```rust
   /// Client `set_scale`, until restart or a change of this output's config section.
   pub scale_override: Option<FractionalScale>,
   ```
2. `impl Output`, after `configured_scale`:
   ```rust
   /// The client's scale when set (snapped to the current mode), else the config's.
   pub fn effective_scale(&self, config: &RuntimeConfig) -> FractionalScale {
       match self.management.scale_override {
           Some(scale) => snap_scale(self.current_mode.width, self.current_mode.height, scale)
               .unwrap_or(scale),
           None => self.configured_scale(config),
       }
   }
   ```
3. Replace `configured_scale(&self.config)` by `effective_scale(&self.config)` in
   `State::insert_output`, `State::refresh_output_from_backend`,
   `State::apply_output_scales_from_config` and `State::refresh_outputs_for_backend`
   (one call each; no other call site changes).
4. `fn force_output_redraw` → `pub(crate) fn force_output_redraw`.
5. Floating-window translation, extracted from `move_workspace_to_group_output`. Add:
   ```rust
   /// Move the floating roots of `workspace_id` (and their remembered floating
   /// frames) by `(dx, dy)`. Tiled roots are placed by the next relayout.
   pub(crate) fn translate_workspace_floating_windows(
       &mut self,
       workspace_id: WorkspaceId,
       dx: i32,
       dy: i32,
   ) {
       // body = the code of move_workspace_to_group_output from
       // `for managed in self.managed_windows.values_mut() {` through the end of the
       // `for surface_object_id in surface_ids { … }` loop, unchanged.
   }
   ```
   and in `move_workspace_to_group_output` replace that moved code with
   `self.translate_workspace_floating_windows(workspace_id, dx, dy);`, keeping the final
   `tiling::mark_workspace_dirty(self, workspace_id);` and
   `tiling::relayout_dirty_workspaces_with_motion(self, WindowGeometryMotion::Relocation);`.
   (The moved code's `let Some(surface_ids) = … else { return; };` now returns from the
   helper only, so the caller still marks the workspace dirty — harmless.)

### 3b. `src/output_management.rs`
1. In `unsupported_change` delete the `"position"` and `"scale"` checks.
2. Add:
   ```rust
   /// Move/scale enabled targets. Returns the outputs whose layout changed.
   pub(crate) fn commit_layout(state: &mut State, targets: &[HeadTarget]) -> Vec<OutputId> {
       let mut changed = Vec::new();
       for target in targets.iter().filter(|target| target.enabled) {
           let Some((old_x, old_y, old_scale, configured)) = state
               .outputs
               .try_get(target.output_id)
               .map(|output| (output.x, output.y, output.scale, output.configured_scale(&state.config)))
           else {
               continue;
           };
           let (dx, dy) = (target.x - old_x, target.y - old_y);
           if dx != 0 || dy != 0 {
               let workspaces = state
                   .workspace_group_for_output(target.output_id)
                   .and_then(|group_id| state.workspace_groups.try_get(group_id))
                   .map(|group| group.workspaces.clone())
                   .unwrap_or_default();
               for workspace_id in workspaces {
                   state.translate_workspace_floating_windows(workspace_id, dx, dy);
               }
           }
           let Some(output) = state.outputs.try_get_mut(target.output_id) else {
               continue;
           };
           output.x = target.x;
           output.y = target.y;
           if let Some(scale) = target.scale_override {
               // The config's own value is not pinned: the output follows the config again.
               output.management.scale_override = (scale != configured).then_some(scale);
               output.scale = scale;
           }
           if dx != 0 || dy != 0 || output.scale != old_scale {
               changed.push(target.output_id);
           }
       }
       changed
   }

   /// Tell the rest of tema that these outputs changed (the config-reload scale path,
   /// plus a relayout and a pointer clamp).
   pub(crate) fn publish_output_changes(
       state: &mut State,
       dispatcher: &mut Dispatcher,
       changed: &[OutputId],
   ) {
       if changed.is_empty() {
           return;
       }
       for output_id in changed {
           state.force_output_redraw(*output_id);
       }
       state.mark_all_workspaces_dirty();
       crate::seat::clamp_pointer_to_outputs(state);
       let all: Vec<OutputId> = state.outputs.iter().map(|(output_id, _)| output_id).collect();
       crate::wayland_objects::ext_workspace_manager_v1::publish_workspace_state_changed(
           state, dispatcher, all,
       );
       for output_id in changed {
           if state.outputs.try_get(*output_id).is_some_and(|output| output.enabled) {
               dispatcher.dispatch_to(
                   crate::scheduler::output_scheduler_id(*output_id),
                   crate::scheduler::OutputSchedulerAction::ModeUpdated,
               );
               dispatcher.dispatch(crate::clients::ClientManagerAction::OutputStateChanged {
                   output_id: *output_id,
               });
           }
       }
   }

   /// Config reload (`state.config` is already the new config): drop the client's
   /// scale for every output whose `[output.scales]` entry changed, so the config
   /// applies again. Returns the outputs whose adaptive-sync override was cleared
   /// (always empty until Phase 6).
   pub(crate) fn forget_config_overrides(
       state: &mut State,
       _dispatcher: &mut Dispatcher,
       previous: &crate::config::RuntimeConfig,
   ) -> Vec<OutputId> {
       let output_ids: Vec<OutputId> = state.outputs.iter().map(|(output_id, _)| output_id).collect();
       for output_id in output_ids {
           let Some(name) = state.outputs.try_get(output_id).map(|output| output.name.clone()) else {
               continue;
           };
           let scale_changed = previous.output_scale(&name) != state.config.output_scale(&name);
           if let Some(output) = state.outputs.try_get_mut(output_id) {
               if scale_changed {
                   output.management.scale_override = None;
               }
           }
       }
       Vec::new()
   }
   ```
3. Replace `apply_configuration` with:
   ```rust
   /// `apply` or `test` one configuration: all heads or none.
   pub(crate) fn apply_configuration(
       state: &mut State,
       dispatcher: &mut Dispatcher,
       requests: &[HeadRequest],
       kind: ApplyKind,
   ) -> Result<(), ConfigFailure> {
       let targets = plan_configuration(state, requests)?;
       if let Some(what) = targets.iter().find_map(|target| unsupported_change(state, target)) {
           return Err(ConfigFailure::NotSupportedYet(what));
       }
       if kind == ApplyKind::Test {
           return Ok(());
       }
       let changed = commit_layout(state, &targets);
       publish_output_changes(state, dispatcher, &changed);
       Ok(())
   }
   ```

### 3c. `src/config.rs` — reload
In `reload_from_disk`:
1. Right before `state.config = next;` add `let previous_config = state.config.clone();`
   (`RuntimeConfig` derives `Clone`).
2. Right after `state.config = next;` add
   ```rust
   let _ = crate::output_management::forget_config_overrides(state, dispatcher, &previous_config);
   ```
   (`apply_output_settings`, called later in the same function, recomputes every scale
   through `effective_scale` and dispatches `OutputStateChanged` for outputs whose scale
   changed.)
3. Inside the existing `if changed { … }` block, first line:
   `dispatcher.dispatch(ClientManagerAction::OutputHeadsChanged);`.

### Tests (Phase 3)

`src/output_management.rs`:
1. `a_position_change_moves_the_output_and_its_floating_windows` — map a floating window
   on DP-1's active workspace (`insert_root_surface` + `insert_window` from
   `test_support`, then set its `floating_frame_origin` the way the
   `move_workspace_to_group_output` tests in `src/state.rs` (`:7209`) do), apply
   `set_position(0, 1080)` for DP-1 (HDMI-A-1 unchanged) via `commit_layout`: output y is
   1080, the window's frame origin moved by `(0, 1080)`, returned list is `[DP-1]`.
2. `a_scale_change_sets_the_override` — `set_scale(2.0)` on HDMI-A-1: `scale ==
   FractionalScale::TWO`, `management.scale_override == Some(TWO)`, logical size 1280x720.
3. `apply_publishes_output_state_changed` — full `apply_configuration(Apply)` with a
   position change: a queued `ClientManagerAction::OutputStateChanged { output_id }` for
   DP-1 and none for HDMI-A-1.
4. `test_does_not_move_anything` — same with `Test`: state unchanged, no action queued.
5. `effective_scale_prefers_the_override` (in `src/state.rs`) — config says 1.0 for
   `DP-1`, override `Some(TWO)` → `TWO`; override cleared → 1.0.

`src/config.rs`:
6. `setting_the_config_scale_clears_the_override` — DP-1 has `scale_override =
   Some(TWO)`, config gives 1.0; `commit_layout` with `scale_override: Some(ONE)`:
   `management.scale_override == None`, `scale == ONE`.
7. `reload_drops_the_scale_override_only_for_a_changed_section` — file with
   `[output.scales]\n"DP-1" = 1.0\n"HDMI-A-1" = 1.0\n`, state with both outputs, both
   `scale_override = Some(TWO)`; rewrite the file with `"DP-1" = 1.5` and the same
   HDMI line; `reload_from_disk`: DP-1 override `None` and scale 1.5, HDMI-A-1 override
   still `Some(TWO)` and scale 2; a queued `ClientManagerAction::OutputHeadsChanged`.
   (Set up like `reload_keeps_last_good_config_when_new_file_is_invalid`,
   `src/config.rs:3508`.)

Earlier tests this phase invalidates (update them in the same commit):
- Phase 2a test 8 `a_real_change_is_not_supported_yet`: position is supported now.
  Change it to disable DP-1 (HDMI-A-1 stays enabled) and expect
  `Err(ConfigFailure::NotSupportedYet("enable/disable"))`.
- Phase 2b test 8 `a_position_change_fails_for_now`: rename to
  `a_position_change_succeeds`; expect opcode 0 (`succeeded`) and DP-1 `x == 100`.

**Done when:** build/tests green; `wlr-randr --output X --pos A,B` and `--scale 1.5`
move/scale the output live; windows, waybar (layer shell) and the cursor follow;
`kanshi` profiles with positions/scales apply.

**Commit** (stage only this phase's files by name; message exactly):
```
Apply output position and scale from output-management clients

Move floating windows with their output, relayout, clamp the pointer and
reuse the output-state broadcast so wl_output, xdg_output, fractional scale
and layer surfaces follow. A client scale lasts until restart; a reload
drops it only for outputs whose [output.scales] entry changed.
```

---
## Phase 4a — DRM side of disabling and re-enabling an output

**Goal:** `src/drm.rs` can fully turn off a CRTC for a disabled output, test and arm its
re-enable, and relight it after a failed configuration; the power path never relights a
disabled output. Nothing calls the new functions yet; behavior unchanged.

### 4a-1. `src/state.rs`
After `State::output_powered` (added by OUTPUT_POWER_PLAN) add:
```rust
/// The CRTC should be lit: the output is in the layout and powered.
/// A client-disabled output is never relit by the power path.
pub fn output_wants_crtc(&self, output_id: OutputId) -> bool {
    self.outputs
        .try_get(output_id)
        .is_some_and(|output| output.enabled && output.powered)
}
```

### 4a-2. `src/drm.rs`
1. `pub struct DrmOutput`: after `crtc_powered: bool,` add
   ```rust
   /// A client disabled this output (wlr-output-management): the CRTC is fully off and
   /// VT resume leaves it alone.
   layout_disabled: bool,
   ```
   and `layout_disabled: false,` after `crtc_powered: true,` in the `Ok(DrmOutput { … })`
   initializer of `init_drm_output`.
2. Power path guards (exact edits):
   - `DrmOutputModel::sync_power`: in the `crate::output_power::power_step(…)` call, the
     second argument `state.output_powered(self.output_id),` becomes
     `state.output_wants_crtc(self.output_id),`. `power_step` is not changed: for a
     disabled output `want_on == false` and `crtc_powered == false` → `PowerStep::Nothing`.
   - `resync_power_after_flip`: `if crtc_powered != state.output_powered(output_id) {`
     becomes `if crtc_powered != state.output_wants_crtc(output_id) {`.
   - `output_lit` is unchanged (a disabled output has `crtc_powered == false`).
3. Split `Drm::arm_crtc_restore` (added by OUTPUT_POWER_PLAN; its body is the old
   `restore_output` after `refresh_retained_output`, plus `crtc_powered = true`):
   - New `fn test_crtc_restore(&mut self, drm_crtc_id: u32) -> Result<u64, OutputRestoreError>`,
     doc `/// TEST_ONLY the full restore modeset. Returns the mode blob for
     /// arm_tested_crtc_restore; on any later failure the caller destroys it with
     /// destroy_mode_blob.` Body: the lines of `arm_crtc_restore` from its first statement
     (`let mode = self … preferred_mode …`) through the `TEST_ONLY` `atomic_commit` and its
     error branch, unchanged, then `Ok(mode_blob_id)`.
   - New `fn arm_tested_crtc_restore(&mut self, drm_crtc_id: u32, mode_blob_id: u64) ->
     Result<(Vec<DeferredRelease>, Vec<SubmissionPresentationFeedback>, Option<u64>),
     OutputRestoreError>`. Body: first
     ```rust
     let configured_mode = self
         .output(drm_crtc_id)
         .and_then(|output| output.in_use.connector.preferred_mode)
         .as_ref()
         .and_then(OutputMode::from_drm_mode);
     let Some(configured_mode) = configured_mode else {
         let _ = self.fd.destroy_property_blob(mode_blob_id);
         return Err(OutputRestoreError::Refresh("retained mode is not usable".into()));
     };
     ```
     then every line of `arm_crtc_restore` from `let (replaced_blob, reset) = {` to the end,
     unchanged (it sets `crtc_powered = true`).
   - `arm_crtc_restore`'s body becomes
     ```rust
     let mode_blob_id = self.test_crtc_restore(drm_crtc_id)?;
     self.arm_tested_crtc_restore(drm_crtc_id, mode_blob_id)
     ```
   - Add `pub(crate) fn destroy_mode_blob(&self, mode_blob_id: u64) { let _ = self.fd.destroy_property_blob(mode_blob_id); }`.
4. After `fn power_off_output` add:
   ```rust
   /// A client disabled the output: full KMS disable (CRTC, connector, planes).
   /// Blocking; the kernel waits for a flip still in flight.
   fn deactivate_output_crtc(&mut self, drm_crtc_id: u32) -> Result<(), String> {
       self.disable_output(drm_crtc_id)?;
       let blobs = {
           let output = self
               .output_mut(drm_crtc_id)
               .ok_or_else(|| "missing DRM output".to_string())?;
           output.layout_disabled = true;
           output.crtc_powered = false;
           output.in_use.crtc.active = false;
           let pending = output
               .pending_modeset
               .take()
               .and_then(|pending| pending.crtc)
               .map(|crtc| crtc.mode_blob_id);
           let owned = output.in_use.crtc.owned_mode_blob_id.take();
           [pending, owned]
       };
       for blob in blobs.into_iter().flatten() {
           let _ = self.fd.destroy_property_blob(blob);
       }
       Ok(())
   }
   ```
5. `Drm::restore_outputs_in_place`: build `crtc_ids` from
   `self.outputs.iter().filter(|(_, output)| !output.layout_disabled).map(|(id, _)| *id).collect()`.
6. Free functions next to `settle_pipeline_reset`:
   ```rust
   fn output_drm(state: &State, output_id: OutputId) -> Result<(DrmId, u32), String> {
       state
           .outputs
           .try_get(output_id)
           .map(|output| (output.backend.drm_id, output.drm_crtc_id))
           .ok_or_else(|| "output disappeared".to_string())
   }

   /// TEST_ONLY a re-enable. The blob goes to `reactivate_output` or `discard_reactivation`.
   pub(crate) fn test_output_reactivation(state: &mut State, output_id: OutputId) -> Result<u64, String> {
       let (drm_id, drm_crtc_id) = output_drm(state, output_id)?;
       state
           .drm
           .try_get_mut(drm_id)
           .ok_or_else(|| "backend disappeared".to_string())?
           .test_crtc_restore(drm_crtc_id)
           .map_err(|error| error.to_string())
   }

   pub(crate) fn discard_reactivation(state: &State, output_id: OutputId, mode_blob_id: u64) {
       if let Ok((drm_id, _)) = output_drm(state, output_id) {
           if let Some(drm) = state.drm.try_get(drm_id) {
               drm.destroy_mode_blob(mode_blob_id);
           }
       }
   }

   /// Arm a tested re-enable for the next frame and let the scheduler paint it.
   pub(crate) fn reactivate_output(
       state: &mut State,
       dispatcher: &mut Dispatcher,
       output_id: OutputId,
       mode_blob_id: u64,
   ) -> Result<(), String> {
       let (drm_id, drm_crtc_id) = output_drm(state, output_id)?;
       let (releases, feedbacks, damage_blob) = {
           let drm = state.drm.get_mut(drm_id);
           let reset = drm
               .arm_tested_crtc_restore(drm_crtc_id, mode_blob_id)
               .map_err(|error| error.to_string())?;
           if let Some(output) = drm.output_mut(drm_crtc_id) {
               output.layout_disabled = false;
           }
           reset
       };
       settle_pipeline_reset(state, dispatcher, drm_id, output_id, releases, feedbacks, damage_blob);
       dispatcher.dispatch_to(output_scheduler_id(output_id), OutputSchedulerAction::Restored);
       Ok(())
   }

   /// Stop rendering and fully turn off an output a client disables.
   pub(crate) fn deactivate_output(
       state: &mut State,
       dispatcher: &mut Dispatcher,
       output_id: OutputId,
   ) -> Result<(), String> {
       let (drm_id, drm_crtc_id) = output_drm(state, output_id)?;
       // quiesce_output uses `state.drm.get_mut`, which panics on a missing backend.
       if state.drm.try_get(drm_id).is_none() {
           return Err("backend disappeared".to_string());
       }
       dispatcher.dispatch_to(output_scheduler_id(output_id), OutputSchedulerAction::Disarm);
       quiesce_output(state, dispatcher, drm_id, output_id);
       state
           .drm
           .try_get_mut(drm_id)
           .ok_or_else(|| "backend disappeared".to_string())?
           .deactivate_output_crtc(drm_crtc_id)
   }

   /// Rollback of a disable (the output is still enabled in `State`): relight it now,
   /// or hand it to the power path, which retries on input when its TEST_ONLY fails.
   pub(crate) fn relight_output(state: &mut State, dispatcher: &mut Dispatcher, output_id: OutputId) {
       if let Ok((drm_id, drm_crtc_id)) = output_drm(state, output_id) {
           if let Some(output) = state.drm.try_get_mut(drm_id).and_then(|drm| drm.output_mut(drm_crtc_id)) {
               output.layout_disabled = false;
           }
       }
       let result = test_output_reactivation(state, output_id)
           .and_then(|blob| reactivate_output(state, dispatcher, output_id, blob));
       if let Err(error) = result {
           log::warn!("output {output_id:?}: relight after a failed configuration: {error}");
           dispatcher.dispatch_to(output_id, DrmAction::SyncPower);
       }
   }
   ```
   `quiesce_output` stops commits; `arm_tested_crtc_restore` (old restore code) calls
   `reset_after_session_resume` and `resume_commits`, the same pair VT pause/resume uses.

### Tests (Phase 4a)
`src/state.rs`: `output_wants_crtc_needs_enabled_and_powered` — `test_output_drm1`;
true; `enabled = false` → false; `enabled = true, powered = false` → false.
`src/output_power.rs` already tests `power_step`; no DRM unit test is possible here.

**Done when:** `cargo build` (no new warnings) and `cargo test` pass; VT switch and
`wlopm --off/--on` still work on hardware (the restore split is behavior-neutral).

**Commit** (stage only this phase's files by name; message exactly):
```
Add a full CRTC disable and a testable re-enable for outputs

Split arm_crtc_restore into a TEST_ONLY step and an arm step, add a full
KMS disable that marks the output layout-disabled, and keep the power path
and VT resume from relighting such outputs. Unused yet; no behavior change.
```

---

## Phase 4b — Layout plumbing for disabled outputs

**Goal:** the state and udev helpers a disable/enable needs exist, and every place that
treats outputs as live skips a disabled one. No caller sets `disabled` yet.

### 4b-1. `src/state.rs`
1. `OutputManagementState`: add
   ```rust
   /// A client disabled this output. Kept until a client enables it or tema restarts.
   pub disabled: bool,
   ```
2. `Output::refresh_from_backend`: replace `self.enabled = true;` with
   `self.enabled = !self.management.disabled;`.
3. Extract from `State::remove_output` everything from
   `crate::capture::output_removed(self, dispatcher, output_id);` (included) through the
   `active_output` update (included) into
   ```rust
   /// What an output leaving the layout takes with it: capture sessions, its lock
   /// surface, its workspace group (workspaces move to another output's group) and the
   /// active-output slot. Hot-unplug calls it after removing the output; a client
   /// disable calls it while the output is still enabled, so floating windows are
   /// translated to their new output.
   pub(crate) fn detach_output_from_layout(
       &mut self,
       output_id: OutputId,
       dispatcher: &mut crate::runner::Dispatcher,
   ) {
       // moved code
   }
   ```
   with the moved `active_output` block changed to
   ```rust
   if self.active_output == Some(output_id) {
       self.active_output = self
           .outputs
           .iter()
           .find(|(other_id, other)| *other_id != output_id && other.enabled)
           .map(|(other_id, _)| other_id);
   }
   ```
   `remove_output` becomes `let removed = self.outputs.remove(output_id)?;`,
   `self.detach_output_from_layout(output_id, dispatcher);`, the two existing
   `zwp_linux_dmabuf_feedback_v1` calls, `Some(removed)`.

### 4b-2. `src/udev.rs`
1. Turn `Udev::publish_output_node` into a free function
   `pub(crate) fn publish_output_global(state: &mut State, dispatcher: &mut Dispatcher, output_id: OutputId)`
   with the same body; its call in `on_drm_taken` becomes
   `publish_output_global(state, dispatcher, output_id);`; delete the method.
2. Add
   ```rust
   /// Withdraw an output's `wl_output` global; the output stays in `state.outputs`.
   pub(crate) fn withdraw_output_global(state: &mut State, dispatcher: &mut Dispatcher, output_id: OutputId) {
       let global_name = state
           .outputs
           .try_get_mut(output_id)
           .and_then(|output| output.global_name.take());
       if let Some(global_name) = global_name {
           let _ = state.remove_global(global_name);
           dispatcher.dispatch(ClientManagerAction::RegistryGlobalRemoved { name: global_name.as_u32() });
       }
   }
   ```
3. `fn sync_color_control_globals` → `pub(crate) fn sync_color_control_globals`.
4. `Udev::confirm_ready_outputs`: first statement of the loop body
   `if !output.enabled { continue; }`.
5. `Udev::place_output_automatically`: add `.filter(|(_, output)| output.enabled)` after
   the existing `.filter(|(other_output_id, _)| *other_output_id != output_id)` (a new
   output is not placed after a disabled one's stale bounds).

### 4b-3. `src/dmabuf_feedback.rs`
`collect_scanout`: first statement of the loop body `if !output.enabled { continue; }`
(a disabled output's primary plane is not a scanout target).

### 4b-4. `src/wayland_objects/wl_output.rs`
In `WlOutputGlobal::bind`, right after `let id = WlOutputId::from(id);` add
```rust
let enabled = state.outputs.try_get(self.output_id).is_some_and(|output| output.enabled);
```
and replace `let _ = client.insert_object(state, WlOutput::new(id, self.output_id, version));` with
```rust
let mut wl_output = WlOutput::new(id, self.output_id, version);
if !enabled {
    // A bind racing the withdrawal of a disabled output's global.
    wl_output.mark_removed();
}
let _ = client.insert_object(state, wl_output);
```
(`send_state` already returns early for a removed object.)

### Tests (Phase 4b)
1. `src/state.rs` `detach_moves_workspaces_while_the_output_is_still_enabled` — two
   outputs side by side; a floating window on DP-1's active workspace (set up as the
   `move_workspace_to_group_output` tests do, `:7209`);
   `detach_output_from_layout(dp1, …)`: DP-1 has no workspace group, its workspaces are
   in HDMI-A-1's group, the window moved by HDMI-A-1.x − DP-1.x.
2. `src/state.rs` `active_output_skips_disabled_outputs` — three outputs, the second
   `enabled = false`, `active_output = Some(first)`; detach the first: `active_output ==
   Some(third)`.
3. `src/wayland_objects/wl_output.rs` `binding_a_disabled_outputs_global_sends_nothing` —
   `enabled = false`, bind: no queued `Sendmsg` for the new object id.
4. Existing `remove_output` tests still pass unchanged.

**Done when:** `cargo build` (no new warnings) and `cargo test` pass.

**Commit** (stage only this phase's files by name; message exactly):
```
Prepare the layout code for client-disabled outputs

Extract detach_output_from_layout from remove_output, make the wl_output
global publish and withdraw reusable, and skip disabled outputs in
placement, scanout feedback, session resume and late wl_output binds.
```

---

## Phase 4c — Enable and disable heads

**Goal:** `disable_head` takes an output out of the layout (like a hot-unplug, but the
head stays and the CRTC is off); `enable_head` on a disabled head brings it back, with its
scale recomputed. All-or-nothing with DRM rollback.

### 4c-1. `src/output_management.rs`
1. In `unsupported_change` delete the `"enable/disable"` check (the `if !target.enabled
   { return None; }` stays).
2. Add:
   ```rust
   /// State side of a disable. Runs while the output is still enabled.
   fn disable_in_layout(state: &mut State, dispatcher: &mut Dispatcher, output_id: OutputId) {
       state.detach_output_from_layout(output_id, dispatcher);
       if let Some(output) = state.outputs.try_get_mut(output_id) {
           output.management.disabled = true;
           output.enabled = false;
           // Exception to "only set_output_power writes powered" (it refuses disabled
           // outputs): a re-enabled output must come back powered on.
           output.powered = true;
       }
       crate::udev::withdraw_output_global(state, dispatcher, output_id);
       // Also fails the output's power controls (handle_output_removed).
       dispatcher.dispatch(crate::clients::ClientManagerAction::OutputRemoved { output_id });
   }

   /// State side of an enable.
   fn enable_in_layout(state: &mut State, dispatcher: &mut Dispatcher, output_id: OutputId) {
       if let Some(output) = state.outputs.try_get_mut(output_id) {
           output.management.disabled = false;
           output.enabled = true;
       }
       // auto_scale returns 1 while disabled; recompute now that it is enabled.
       state.refresh_output_from_backend(output_id);
       if let Some(scale) = state
           .outputs
           .try_get(output_id)
           .map(|output| output.effective_scale(&state.config))
       {
           if let Some(output) = state.outputs.try_get_mut(output_id) {
               output.scale = scale;
           }
       }
       state.create_workspace_group_for_output(output_id);
       state.active_output.get_or_insert(output_id);
       crate::udev::publish_output_global(state, dispatcher, output_id);
   }

   fn discard_all(state: &State, tested: &[(OutputId, u64)]) {
       for (output_id, blob) in tested {
           crate::drm::discard_reactivation(state, *output_id, *blob);
       }
   }

   /// Relayout and pointer clamp after outputs left the layout (they are not in the
   /// `changed` list given to `publish_output_changes`).
   fn publish_layout_after_disable(state: &mut State, dispatcher: &mut Dispatcher) {
       state.mark_all_workspaces_dirty();
       crate::seat::clamp_pointer_to_outputs(state);
       let all: Vec<OutputId> = state.outputs.iter().map(|(output_id, _)| output_id).collect();
       crate::wayland_objects::ext_workspace_manager_v1::publish_workspace_state_changed(
           state, dispatcher, all,
       );
   }

   fn was_enabled(state: &State, output_id: OutputId) -> bool {
       state.outputs.try_get(output_id).is_some_and(|output| output.enabled)
   }
   ```
3. Replace `apply_configuration` with:
   ```rust
   /// `apply` or `test` one configuration: all heads or none.
   pub(crate) fn apply_configuration(
       state: &mut State,
       dispatcher: &mut Dispatcher,
       requests: &[HeadRequest],
       kind: ApplyKind,
   ) -> Result<(), ConfigFailure> {
       // (1) Plan.
       let targets = plan_configuration(state, requests)?;
       if let Some(what) = targets.iter().find_map(|target| unsupported_change(state, target)) {
           return Err(ConfigFailure::NotSupportedYet(what));
       }
       let enabling: Vec<OutputId> = targets
           .iter()
           .filter(|target| target.enabled && !was_enabled(state, target.output_id))
           .map(|target| target.output_id)
           .collect();
       let disabling: Vec<OutputId> = targets
           .iter()
           .filter(|target| !target.enabled && was_enabled(state, target.output_id))
           .map(|target| target.output_id)
           .collect();

       // (2) TEST_ONLY every re-enable; no side effects.
       let mut tested: Vec<(OutputId, u64)> = Vec::new();
       for output_id in &enabling {
           match crate::drm::test_output_reactivation(state, *output_id) {
               Ok(blob) => tested.push((*output_id, blob)),
               Err(error) => {
                   discard_all(state, &tested);
                   return Err(ConfigFailure::Drm(error));
               }
           }
       }
       if kind == ApplyKind::Test {
           discard_all(state, &tested);
           return Ok(());
       }

       // (3) Real disables.
       let mut turned_off: Vec<OutputId> = Vec::new();
       for output_id in &disabling {
           let result = crate::drm::deactivate_output(state, dispatcher, *output_id);
           // Even a failed disable quiesced and disarmed the output.
           turned_off.push(*output_id);
           if let Err(error) = result {
               for back in &turned_off {
                   crate::drm::relight_output(state, dispatcher, *back);
               }
               discard_all(state, &tested);
               return Err(ConfigFailure::Drm(error));
           }
       }

       // (4) Arm the re-enables.
       let mut armed: Vec<OutputId> = Vec::new();
       let mut pending = tested.into_iter();
       while let Some((output_id, blob)) = pending.next() {
           if let Err(error) = crate::drm::reactivate_output(state, dispatcher, output_id, blob) {
               let rest: Vec<(OutputId, u64)> = pending.collect();
               discard_all(state, &rest);
               for back in &armed {
                   if let Err(error) = crate::drm::deactivate_output(state, dispatcher, *back) {
                       log::warn!("output {back:?}: undo re-enable: {error}");
                   }
               }
               for back in &turned_off {
                   crate::drm::relight_output(state, dispatcher, *back);
               }
               return Err(ConfigFailure::Drm(error));
           }
           armed.push(output_id);
       }

       // (5) Infallible state updates. Enables first, so evacuated workspaces find a group.
       for output_id in &enabling {
           enable_in_layout(state, dispatcher, *output_id);
       }
       for output_id in &disabling {
           disable_in_layout(state, dispatcher, *output_id);
       }
       let mut changed = commit_layout(state, &targets);
       changed.extend(enabling.iter().copied());
       changed.sort_unstable();
       changed.dedup();

       // (6) Publish.
       if !enabling.is_empty() || !disabling.is_empty() {
           crate::wayland_objects::zwp_linux_dmabuf_feedback_v1::refresh_dmabuf_feedback(state, dispatcher);
           crate::wayland_objects::zwp_linux_dmabuf_feedback_v1::reorder_surface_feedback(state, dispatcher);
           crate::udev::sync_color_control_globals(state, dispatcher);
       }
       if !disabling.is_empty() {
           publish_layout_after_disable(state, dispatcher);
       }
       publish_output_changes(state, dispatcher, &changed);
       Ok(())
   }
   ```
   `deactivate_output` of an armed-but-not-yet-committed output (rollback in step 4) runs
   one redundant disable commit; harmless.

### Tests (Phase 4c)
DRM is absent in unit tests (`state.drm` empty): the state side is tested directly.
`src/output_management.rs`:
1. `disable_in_layout_moves_workspaces_and_withdraws_the_global` — two outputs; give DP-1
   a `global_name` via `state.insert_global(WlOutputGlobal::new(dp1))`;
   `disable_in_layout(dp1)`: `!enabled`, `management.disabled`, `powered`,
   `global_name == None`, DP-1 has no workspace group, its former workspaces are in
   HDMI-A-1's group, queued `ClientManagerAction::OutputRemoved { output_id: dp1 }` and
   `RegistryGlobalRemoved`.
2. `a_powered_off_output_comes_back_powered` — DP-1 `powered = false`, disable it:
   `powered == true`.
3. `enable_in_layout_creates_a_group_publishes_a_global_and_rescales` — config
   `[output.scales] "DP-1" = 2.0` (`state_for_tests_with_config(RuntimeConfig::parse_for_test(…))`);
   after test 1 set DP-1 `scale = ONE` (as a disabled output would have), enable:
   `enabled`, `scale == TWO`, a new group with `INITIAL_WORKSPACES_PER_OUTPUT` workspaces,
   `global_name.is_some()`, `RegistryGlobalAdded` queued.
4. `a_disabled_output_leaves_the_layout` — after `disable_in_layout(dp1)`,
   `state.output_bounds(dp1) == None`.
5. `a_disable_without_drm_fails_cleanly` — `apply_configuration(Apply)` disabling DP-1 with
   no DRM backend: `Err(ConfigFailure::Drm(_))`, DP-1 still enabled, no `OutputRemoved`
   queued.
6. In the manager tests: `the_head_reports_a_disabled_output` — `disable_in_layout(dp1)`,
   `refresh_output_managers`: head opcode 4 with arg 0 and manager `done`.

Earlier tests this phase invalidates (update them in the same commit):
- Phase 2a test 8 `a_real_change_is_not_supported_yet` (changed in Phase 3 to disable
  DP-1): enable/disable is supported now. Change it to a DP-1 mode change to
  `1280x720@60000` and expect `Err(ConfigFailure::NotSupportedYet("mode"))`.

**Done when:** `cargo build` (no new warnings) and `cargo test` pass; on hardware
`wlr-randr --output HDMI-A-1 --off` turns it off, its windows and workspaces move to the
other output, a waybar bar on it closes, `--on` brings it back with fresh workspaces and
its configured scale; `--off` on the only enabled output fails; `wlopm --off HDMI-A-1`,
then `wlr-randr --output HDMI-A-1 --off`, then `--on` leaves it lit and `wlopm` reports on.

**Commit** (stage only this phase's files by name; message exactly):
```
Enable and disable outputs from output-management clients

A disabled output leaves the layout like a hot-unplug (workspaces move,
wl_output is withdrawn, layer surfaces and power controls fail) and its
CRTC is turned off, but its head stays. DRM failures roll back; disabling
every output fails.
```

---
## Phase 5a — Program the output's own mode instead of the preferred one (refactor)

**Goal:** every place that programs or sizes a CRTC reads a per-output `drm_mode` instead
of `connector.preferred_mode`; scanout buffer allocation takes the mode as a parameter;
the restore modeset request takes the framebuffer and size as parameters. `drm_mode`
starts as the preferred mode and nothing changes it yet, so behavior is unchanged.

### 5a-1. `src/drm.rs`
1. `DrmOutput`: after `configured_mode: OutputMode,` add
   ```rust
   /// DRM mode this output programs (startup: the connector's preferred mode).
   drm_mode: control::Mode,
   ```
   In `init_drm_output`, right after the `let Some(mode) = in_use.connector.preferred_mode.as_ref() else { … };`
   statement add `let drm_mode = *mode;`, and add `drm_mode,` after `configured_mode,` in
   the `Ok(DrmOutput { … })` initializer.
2. `make_render_buffer`: add a parameter `mode: &control::Mode` right after
   `in_use: &ConnectorInUse,` and delete its
   `let Some(mode) = in_use.connector.preferred_mode.as_ref() else { … };` statement.
   `program_scanout_buffers`: add the same parameter right after `in_use: &ConnectorInUse,`
   and pass it to both `make_render_buffer` calls
   (`Self::make_render_buffer(drm, renderer, gbm, in_use, mode, fourcc, false)`).
   `init_drm_output`'s `Self::program_scanout_buffers(…)` call passes `mode` right after
   `&in_use`.
3. Rename `fn restore_modeset_request(output: &DrmOutput, mode_blob_id: u64)` to
   ```rust
   fn modeset_request(
       output: &DrmOutput,
       mode_blob_id: u64,
       fb: control::framebuffer::Handle,
       (width, height): (u16, u16),
   ) -> control::atomic::AtomicModeReq
   ```
   and delete its `let fb = output.render_buffer().drm_fb.id();` and
   `let (width, height) = output … preferred_mode … ;` statements. Its caller (in
   `test_crtc_restore`) passes `output.render_buffer().drm_fb.id(), output.drm_mode.size()`.
   If `drm_fb.id()` returns a different handle type, use that type in the signature.
4. `test_crtc_restore`: its `let mode = self.output(drm_crtc_id).and_then(|output| output.in_use.connector.preferred_mode)`
   becomes `let mode = self.output(drm_crtc_id).map(|output| output.drm_mode)` (the
   following `ok_or_else` stays).
5. `arm_tested_crtc_restore`: the recomputed `configured_mode` reads
   `.map(|output| output.drm_mode)` instead of `.and_then(|output| output.in_use.connector.preferred_mode)`;
   the `(width, height)` it computes for the plane geometry becomes
   `output.drm_mode.size()`.
6. `refresh_retained_output`: `output.in_use.connector.preferred_mode,` in the tuple it
   reads becomes `Some(output.drm_mode),` (the rest is unchanged).

After these edits `grep -n "preferred_mode" src/drm.rs` prints exactly four lines:
- `    pub preferred_mode: Option<control::Mode>,` (struct `Connector`)
- `        let preferred_mode = connector` (`make_connector`)
- `            preferred_mode,` (the `Connector { … }` literal in `make_connector`)
- `        let Some(mode) = in_use.connector.preferred_mode.as_ref() else {` (`init_drm_output`)

### Tests (Phase 5a)
None new (pure refactor, DRM objects are not constructible in unit tests); all existing
tests pass.

**Done when:** `cargo build` (no new warnings), `cargo test`, the grep above, and on
hardware startup, VT switch and `wlopm --off/--on` behave as before.

**Commit** (stage only this phase's files by name; message exactly):
```
Program each output's own DRM mode instead of the preferred one

Store the programmed mode on DrmOutput, pass the mode to scanout buffer
allocation and the size and framebuffer to the restore modeset request.
The stored mode is still the preferred one, so behavior is unchanged.
```

---

## Phase 5b — Mode changes

**Goal:** `set_mode`/`set_custom_mode` to another advertised mode work: new scanout
buffers at the new size, a `TEST_ONLY` modeset, then the existing deferred commit when the
next frame starts. VT resume, power-on and re-enable keep the chosen mode. `test` caches
the last tested mode per output. `cargo build` is the oracle for borrow details in the
pipeline snippets below.

### 5b-1. `src/drm.rs` — types and fields
1. Add near `PendingModeset`:
   ```rust
   /// A tested mode change: buffers at the new size and its MODE_ID blob.
   #[derive(Debug)]
   pub(crate) struct PreparedOutputMode {
       drm_mode: control::Mode,
       configured_mode: OutputMode,
       buffers: [RenderBuffer; 2],
       mode_blob_id: u64,
       geometry: PrimaryPlaneGeometry,
   }

   fn same_drm_mode(a: &control::Mode, b: &control::Mode) -> bool {
       a.size() == b.size()
           && a.clock() == b.clock()
           && a.hsync() == b.hsync()
           && a.vsync() == b.vsync()
           && a.flags() == b.flags()
   }
   ```
2. `DrmOutput`: after `drm_mode: control::Mode,` add
   ```rust
   /// Mode change waiting for the next frame start (or restore) to install it.
   staged_mode: Option<PreparedOutputMode>,
   /// Last mode a `test` prepared; reused by a later test or apply of the same mode.
   tested_mode: Option<PreparedOutputMode>,
   /// Buffers of the previous mode, kept until the modeset commit replaced them on screen.
   retired_buffers: Option<[RenderBuffer; 2]>,
   ```
   and `staged_mode: None, tested_mode: None, retired_buffers: None,` after `drm_mode,` in
   `init_drm_output`'s initializer.

### 5b-2. `src/drm/output_pipeline.rs`
```rust
/// Use buffers of a new mode. Only while idle with no frame in flight.
pub(super) fn replace_buffers(&mut self, buffers: [RenderBuffer; 2]) -> [RenderBuffer; 2] {
    let old = std::mem::replace(&mut self.buffers, buffers);
    self.core.displayed_buffer_index = 0;
    self.core.render_buffer_index = 1;
    self.core.rendered_buffer_present_id = [None, None];
    self.core.damage_history.clear();
    self.core.force_full_redraw = true;
    old
}
```

### 5b-3. `src/drm.rs` — `impl Drm`
```rust
/// The connector mode matching `mode`, preferring the one flagged preferred.
pub(crate) fn drm_mode_for(&self, drm_crtc_id: u32, mode: &OutputMode) -> Option<control::Mode> {
    let modes = &self.output(drm_crtc_id)?.in_use.connector.modes;
    let matching = || {
        modes
            .iter()
            .filter(|candidate| OutputMode::from_drm_mode(candidate).as_ref() == Some(mode))
    };
    matching()
        .find(|candidate| candidate.mode_type().contains(ModeTypeFlags::PREFERRED))
        .or_else(|| matching().next())
        .copied()
}

/// Buffers for `mode` in the current scanout format (reusing the tested-mode cache when
/// it holds the same mode) and a TEST_ONLY full modeset with them. Nothing on screen
/// changes.
pub(crate) fn prepare_output_mode(
    &mut self,
    drm_crtc_id: u32,
    mode: control::Mode,
) -> Result<PreparedOutputMode, String> {
    let configured_mode =
        OutputMode::from_drm_mode(&mode).ok_or_else(|| "mode is not usable".to_string())?;
    let cached = self
        .outputs
        .get_mut(&drm_crtc_id)
        .and_then(|output| output.tested_mode.take());
    let reused = match cached {
        Some(cached) if same_drm_mode(&cached.drm_mode, &mode) => Some(cached),
        Some(other) => {
            self.discard_prepared_mode(other);
            None
        }
        None => None,
    };
    self.renderer.make_current();
    let output = self
        .outputs
        .get(&drm_crtc_id)
        .ok_or_else(|| "missing DRM output".to_string())?;
    let (buffers, mode_blob_id) = match reused {
        Some(cached) => (cached.buffers, cached.mode_blob_id),
        None => {
            let fourcc = output
                .render_buffer()
                .bo
                .dmabuf()
                .map(|dmabuf| dmabuf.format.drm)
                .ok_or_else(|| "render buffer has no dmabuf".to_string())?;
            let buffers = [
                Self::make_render_buffer(&self.fd, self.renderer.as_mut(), &self.gbm, &output.in_use, &mode, fourcc, false)
                    .map_err(|error| format!("render buffer #0: {error}"))?,
                Self::make_render_buffer(&self.fd, self.renderer.as_mut(), &self.gbm, &output.in_use, &mode, fourcc, false)
                    .map_err(|error| format!("render buffer #1: {error}"))?,
            ];
            let raw_mode = Self::modeinfo_from_mode(mode);
            let mode_blob_id = self
                .fd
                .create_property_blob(&raw_mode)
                .map_err(|error| format!("mode blob: {error}"))?
                .as_blob()
                .ok_or_else(|| "mode blob id missing".to_string())?;
            (buffers, mode_blob_id)
        }
    };
    let (width, height) = mode.size();
    let changes = Self::modeset_request(output, mode_blob_id, buffers[0].drm_fb.id(), (width, height));
    if let Err(error) = self.fd.atomic_commit(
        control::AtomicCommitFlags::ALLOW_MODESET | control::AtomicCommitFlags::TEST_ONLY,
        changes,
    ) {
        let _ = self.fd.destroy_property_blob(mode_blob_id);
        drop(buffers);
        return Err(format!("mode {width}x{height} rejected: {error}"));
    }
    Ok(PreparedOutputMode {
        drm_mode: mode,
        configured_mode,
        buffers,
        mode_blob_id,
        geometry: primary_plane_geometry(u64::from(width), u64::from(height)),
    })
}

pub(crate) fn discard_prepared_mode(&mut self, prepared: PreparedOutputMode) {
    self.renderer.make_current();
    let _ = self.fd.destroy_property_blob(prepared.mode_blob_id);
    drop(prepared);
}

/// Keep what a `test` prepared for a later test or apply of the same mode.
pub(crate) fn keep_tested_mode(&mut self, drm_crtc_id: u32, prepared: PreparedOutputMode) {
    let replaced = match self.outputs.get_mut(&drm_crtc_id) {
        Some(output) => output.tested_mode.replace(prepared),
        None => Some(prepared),
    };
    if let Some(old) = replaced {
        self.discard_prepared_mode(old);
    }
}

/// Record a tested mode: state sees it now; buffers swap when the next frame starts.
pub(crate) fn stage_output_mode(&mut self, drm_crtc_id: u32, prepared: PreparedOutputMode) {
    let (replaced, cached) = match self.outputs.get_mut(&drm_crtc_id) {
        Some(output) => {
            output.drm_mode = prepared.drm_mode;
            output.configured_mode = prepared.configured_mode.clone();
            (output.staged_mode.replace(prepared), output.tested_mode.take())
        }
        None => (Some(prepared), None),
    };
    for old in replaced.into_iter().chain(cached) {
        self.discard_prepared_mode(old);
    }
}

/// Swap in staged buffers and arm the modeset. Only while the pipeline is idle: right
/// after `begin_render`, or from a restore (pipeline quiesced).
fn install_staged_mode(&mut self, drm_crtc_id: u32) {
    let (older, previous_blob) = {
        let Some(output) = self.outputs.get_mut(&drm_crtc_id) else {
            return;
        };
        let Some(staged) = output.staged_mode.take() else {
            return;
        };
        let PreparedOutputMode { buffers, mode_blob_id, geometry, .. } = staged;
        let old = output.pipeline.replace_buffers(buffers);
        let previous_blob = output
            .pending_modeset
            .and_then(|pending| pending.crtc)
            .map(|crtc| crtc.mode_blob_id);
        output.pending_modeset = Some(PendingModeset {
            geometry,
            crtc: Some(PendingCrtc { mode_blob_id }),
        });
        (output.retired_buffers.replace(old), previous_blob)
    };
    if older.is_some() {
        self.renderer.make_current();
        drop(older);
    }
    if let Some(blob) = previous_blob {
        let _ = self.fd.destroy_property_blob(blob);
    }
}
```

### 5b-4. `src/drm.rs` — install, retire, disable
1. `DrmOutputModel::render_frame`: the `let ready = { … }` block becomes
   ```rust
   let ready = {
       let drm = state.drm.get_mut(self.drm_id);
       let ready = drm
           .output_mut(drm_crtc_id)
           .is_some_and(|output| output.begin_render());
       if ready {
           drm.install_staged_mode(drm_crtc_id);
       }
       ready
   };
   ```
2. `Drm::test_crtc_restore`: first statement `self.install_staged_mode(drm_crtc_id);`
   (VT resume, power-on and re-enable restore the new mode with its buffers; the restore
   blob later replaces the staged one through `arm_tested_crtc_restore`'s
   `mode_blob_replaced`).
3. `submit_render_buffer`'s success branch, inside `if let Some(pending) = pending_modeset { … }`,
   right after `self.output_mut(drm_crtc_id).unwrap().pending_modeset = None;` add
   `let retired = self.output_mut(drm_crtc_id).unwrap().retired_buffers.take();` and
   `drop(retired);` (the renderer is current: this frame was just rendered).
4. `deactivate_output_crtc` (Phase 4a): inside the block that already takes the pending
   and owned blobs, also take `let tested = output.tested_mode.take();` and
   `let retired = output.retired_buffers.take();` and return them with the blobs
   (`(blobs, tested, retired)`). After the block: `if let Some(tested) = tested {
   self.discard_prepared_mode(tested); }`, then `self.renderer.make_current();
   drop(retired);`. **Do not** touch `staged_mode`: `drm_mode` already names the staged
   mode, and the re-enable's `test_crtc_restore` installs those buffers first.
5. Free functions next to `reactivate_output`:
   ```rust
   pub(crate) fn prepare_output_mode(
       state: &mut State,
       output_id: OutputId,
       mode: &OutputMode,
   ) -> Result<PreparedOutputMode, String> {
       let (drm_id, drm_crtc_id) = output_drm(state, output_id)?;
       let drm = state.drm.try_get_mut(drm_id).ok_or_else(|| "backend disappeared".to_string())?;
       let drm_mode = drm
           .drm_mode_for(drm_crtc_id, mode)
           .ok_or_else(|| "connector does not advertise this mode".to_string())?;
       drm.prepare_output_mode(drm_crtc_id, drm_mode)
   }

   pub(crate) fn discard_output_mode(state: &mut State, output_id: OutputId, prepared: PreparedOutputMode) {
       if let Ok((drm_id, _)) = output_drm(state, output_id) {
           if let Some(drm) = state.drm.try_get_mut(drm_id) {
               drm.discard_prepared_mode(prepared);
           }
       }
   }

   pub(crate) fn keep_tested_mode(state: &mut State, output_id: OutputId, prepared: PreparedOutputMode) {
       match output_drm(state, output_id) {
           Ok((drm_id, drm_crtc_id)) => match state.drm.try_get_mut(drm_id) {
               Some(drm) => drm.keep_tested_mode(drm_crtc_id, prepared),
               None => drop(prepared),
           },
           Err(_) => drop(prepared),
       }
   }

   pub(crate) fn stage_output_mode(state: &mut State, output_id: OutputId, prepared: PreparedOutputMode) {
       match output_drm(state, output_id) {
           Ok((drm_id, drm_crtc_id)) => match state.drm.try_get_mut(drm_id) {
               Some(drm) => drm.stage_output_mode(drm_crtc_id, prepared),
               None => drop(prepared),
           },
           Err(_) => drop(prepared),
       }
   }
   ```
   (A `PreparedOutputMode` only exists when its backend existed, so the `drop` branches
   are unreachable in practice.)

### 5b-5. `src/output_management.rs`
1. Delete the `"mode"` check in `unsupported_change`.
2. Add:
   ```rust
   fn discard_modes(state: &mut State, prepared: Vec<(OutputId, crate::drm::PreparedOutputMode)>) {
       for (output_id, ready) in prepared {
           crate::drm::discard_output_mode(state, output_id, ready);
       }
   }
   ```
3. Replace `apply_configuration` with the complete function:
   ```rust
   /// `apply` or `test` one configuration: all heads or none.
   pub(crate) fn apply_configuration(
       state: &mut State,
       dispatcher: &mut Dispatcher,
       requests: &[HeadRequest],
       kind: ApplyKind,
   ) -> Result<(), ConfigFailure> {
       // (1) Plan.
       let targets = plan_configuration(state, requests)?;
       if let Some(what) = targets.iter().find_map(|target| unsupported_change(state, target)) {
           return Err(ConfigFailure::NotSupportedYet(what));
       }
       let enabling: Vec<OutputId> = targets
           .iter()
           .filter(|target| target.enabled && !was_enabled(state, target.output_id))
           .map(|target| target.output_id)
           .collect();
       let disabling: Vec<OutputId> = targets
           .iter()
           .filter(|target| !target.enabled && was_enabled(state, target.output_id))
           .map(|target| target.output_id)
           .collect();
       let mode_changes: Vec<(OutputId, OutputMode)> = targets
           .iter()
           .filter(|target| {
               target.enabled
                   && state
                       .outputs
                       .try_get(target.output_id)
                       .is_some_and(|output| output.current_mode != target.mode)
           })
           .map(|target| (target.output_id, target.mode.clone()))
           .collect();
       let changes_mode = |output_id: &OutputId| {
           mode_changes.iter().any(|(changed, _)| changed == output_id)
       };

       // (2) TEST_ONLY every mode change and every re-enable without a mode change.
       let mut prepared: Vec<(OutputId, crate::drm::PreparedOutputMode)> = Vec::new();
       for (output_id, mode) in &mode_changes {
           match crate::drm::prepare_output_mode(state, *output_id, mode) {
               Ok(ready) => prepared.push((*output_id, ready)),
               Err(error) => {
                   discard_modes(state, prepared);
                   return Err(ConfigFailure::Drm(error));
               }
           }
       }
       let mut tested: Vec<(OutputId, u64)> = Vec::new();
       for output_id in enabling.iter().filter(|output_id| !changes_mode(output_id)) {
           match crate::drm::test_output_reactivation(state, *output_id) {
               Ok(blob) => tested.push((*output_id, blob)),
               Err(error) => {
                   discard_all(state, &tested);
                   discard_modes(state, prepared);
                   return Err(ConfigFailure::Drm(error));
               }
           }
       }
       if kind == ApplyKind::Test {
           discard_all(state, &tested);
           for (output_id, ready) in prepared {
               crate::drm::keep_tested_mode(state, output_id, ready);
           }
           return Ok(());
       }

       // (3) Real disables.
       let mut turned_off: Vec<OutputId> = Vec::new();
       for output_id in &disabling {
           let result = crate::drm::deactivate_output(state, dispatcher, *output_id);
           // Even a failed disable quiesced and disarmed the output.
           turned_off.push(*output_id);
           if let Err(error) = result {
               for back in &turned_off {
                   crate::drm::relight_output(state, dispatcher, *back);
               }
               discard_all(state, &tested);
               discard_modes(state, prepared);
               return Err(ConfigFailure::Drm(error));
           }
       }

       // (4) Arm the re-enables without a mode change; then stage modes.
       let mut armed: Vec<OutputId> = Vec::new();
       let mut pending = tested.into_iter();
       while let Some((output_id, blob)) = pending.next() {
           if let Err(error) = crate::drm::reactivate_output(state, dispatcher, output_id, blob) {
               let rest: Vec<(OutputId, u64)> = pending.collect();
               discard_all(state, &rest);
               for back in &armed {
                   if let Err(error) = crate::drm::deactivate_output(state, dispatcher, *back) {
                       log::warn!("output {back:?}: undo re-enable: {error}");
                   }
               }
               for back in &turned_off {
                   crate::drm::relight_output(state, dispatcher, *back);
               }
               discard_modes(state, prepared);
               return Err(ConfigFailure::Drm(error));
           }
           armed.push(output_id);
       }
       for (output_id, ready) in prepared {
           crate::drm::stage_output_mode(state, output_id, ready);
           crate::capture::output_removed(state, dispatcher, output_id);
       }
       // A re-enable with a new mode is armed after staging: its TEST_ONLY installs the
       // staged buffers first. Its mode passed a full TEST_ONLY in (2), so a failure here
       // is logged and handed to the power path instead of rolled back.
       for output_id in enabling.iter().filter(|output_id| changes_mode(output_id)) {
           let result = crate::drm::test_output_reactivation(state, *output_id)
               .and_then(|blob| crate::drm::reactivate_output(state, dispatcher, *output_id, blob));
           if let Err(error) = result {
               log::warn!("output {output_id:?}: re-enable with a new mode: {error}");
               dispatcher.dispatch_to(*output_id, crate::drm::DrmAction::SyncPower);
           }
       }

       // (5) Infallible state updates. Enables first, so evacuated workspaces find a group.
       for output_id in &enabling {
           enable_in_layout(state, dispatcher, *output_id);
       }
       for output_id in &disabling {
           disable_in_layout(state, dispatcher, *output_id);
       }
       // After the enables: refresh reads the staged configured_mode and recomputes the
       // scale with `enabled == true`.
       for (output_id, _) in &mode_changes {
           state.refresh_output_from_backend(*output_id);
       }
       let mut changed = commit_layout(state, &targets);
       changed.extend(enabling.iter().copied());
       changed.extend(mode_changes.iter().map(|(output_id, _)| *output_id));
       changed.sort_unstable();
       changed.dedup();

       // (6) Publish.
       if !enabling.is_empty() || !disabling.is_empty() {
           crate::wayland_objects::zwp_linux_dmabuf_feedback_v1::refresh_dmabuf_feedback(state, dispatcher);
           crate::wayland_objects::zwp_linux_dmabuf_feedback_v1::reorder_surface_feedback(state, dispatcher);
           crate::udev::sync_color_control_globals(state, dispatcher);
       }
       if !disabling.is_empty() {
           publish_layout_after_disable(state, dispatcher);
       }
       publish_output_changes(state, dispatcher, &changed);
       Ok(())
   }
   ```
   `changes_mode` borrows `mode_changes` only; calls that take `state` mutably while it is
   alive are fine. If the borrow checker objects, inline the `any(…)` at each use.

### Tests (Phase 5b)
GPU buffers cannot be created in unit tests, so the DRM methods have no unit test.
`src/output_management.rs`:
1. `a_mode_change_without_drm_fails_cleanly` — DP-1 to `1280x720@60000` with no DRM
   backend: `Err(ConfigFailure::Drm(_))`; `current_mode`, `scale` unchanged; no
   `OutputStateChanged` queued.
2. `test_with_a_mode_change_without_drm_fails_cleanly` — same with `ApplyKind::Test`.

Earlier tests this phase invalidates (update them in the same commit):
- Phase 2a test 8 `a_real_change_is_not_supported_yet` (a mode change since Phase 4c): mode
  changes are supported now. Change it to `set_adaptive_sync(false)` on a VRR-capable
  DP-1 (`vrr_capable = true`, `vrr_range = Some(VrrRange { min_refresh_millihz: 48_000,
  max_refresh_millihz: 60_000 })`, default config) and expect
  `Err(ConfigFailure::NotSupportedYet("adaptive sync"))`.

**Done when:** `cargo build` (no new warnings) and `cargo test` pass; on hardware
`wlr-randr --output DP-1 --mode 1280x720` switches mode with one blank flash, windows
relayout, `wlr-randr` shows the new current mode; a VT switch away and back and
`wlopm --off`/`--on` keep 1280x720; `--off` then `--on` keeps it too; `--custom-mode`
with the native size and refresh switches back; nwg-displays dragging a mode selector
does not grow memory without bound.

**Commit** (stage only this phase's files by name; message exactly):
```
Change output modes from output-management clients

Allocate scanout buffers for the new mode, check the modeset with
TEST_ONLY and stage it; the next frame installs the buffers and commits the
modeset. The last tested mode is cached per output. Capture sessions on a
mode-changed output stop.
```

---

## Phase 6 — Adaptive sync, and documentation

**Goal:** `set_adaptive_sync` overrides the VRR mode of one output until restart (or
until that output's `[output.vrr]` entry changes). Document the feature.

### 6-1. `src/state.rs`
1. `OutputManagementState`: add
   ```rust
   /// Client `set_adaptive_sync`: `Some(true)` acts as VRR mode `on`, `Some(false)` as `off`.
   pub adaptive_sync: Option<bool>,
   ```
2. `State::output_vrr_allowed` (CONTENT_TYPE_PLAN): right after its
   `let Some(output) = … else { return false; };` statement add
   ```rust
   if let Some(enabled) = output.management.adaptive_sync {
       return enabled;
   }
   ```

### 6-2. `src/config.rs`
After `output_color` in `impl RuntimeConfig` add
```rust
/// The `[output.vrr]` entry for this connector, without the `general.vrr` fallback.
pub fn output_vrr_entry(&self, output_name: &str) -> Option<VrrMode> {
    self.output_vrr.get(output_name).copied()
}
```

### 6-3. `src/output_management.rs`
1. `adaptive_sync_reported`: replace its last condition
   `&& state.config.output_vrr(&output.name) != crate::config::VrrMode::Off` with
   ```rust
   && match output.management.adaptive_sync {
       Some(enabled) => enabled,
       None => state.config.output_vrr(&output.name) != crate::config::VrrMode::Off,
   }
   ```
2. `commit_layout`: replace the function with
   ```rust
   /// Move/scale/VRR for enabled targets. Returns the outputs that changed.
   pub(crate) fn commit_layout(state: &mut State, targets: &[HeadTarget]) -> Vec<OutputId> {
       let mut changed = Vec::new();
       for target in targets.iter().filter(|target| target.enabled) {
           let Some((old_x, old_y, old_scale, configured)) = state
               .outputs
               .try_get(target.output_id)
               .map(|output| (output.x, output.y, output.scale, output.configured_scale(&state.config)))
           else {
               continue;
           };
           let (dx, dy) = (target.x - old_x, target.y - old_y);
           if dx != 0 || dy != 0 {
               let workspaces = state
                   .workspace_group_for_output(target.output_id)
                   .and_then(|group_id| state.workspace_groups.try_get(group_id))
                   .map(|group| group.workspaces.clone())
                   .unwrap_or_default();
               for workspace_id in workspaces {
                   state.translate_workspace_floating_windows(workspace_id, dx, dy);
               }
           }
           let Some(output) = state.outputs.try_get_mut(target.output_id) else {
               continue;
           };
           output.x = target.x;
           output.y = target.y;
           if let Some(scale) = target.scale_override {
               // The config's own value is not pinned: the output follows the config again.
               output.management.scale_override = (scale != configured).then_some(scale);
               output.scale = scale;
           }
           let mut vrr_changed = false;
           if let Some(enabled) = target.adaptive_sync {
               if output.management.adaptive_sync != Some(enabled) {
                   output.management.adaptive_sync = Some(enabled);
                   vrr_changed = true;
               }
           }
           if dx != 0 || dy != 0 || output.scale != old_scale || vrr_changed {
               changed.push(target.output_id);
           }
       }
       changed
   }
   ```
   (`publish_output_changes` forces a full redraw so `VRR_ENABLED` is committed without
   damage, sends `ModeUpdated` — the scheduler re-reads `output_vrr_allowed` in
   `sync_mode_from_state` — and `OutputStateChanged`, which makes heads resend
   `adaptive_sync`.)
3. Replace `forget_config_overrides` with
   ```rust
   /// Config reload (`state.config` is already the new config): drop the client's scale
   /// where the `[output.scales]` entry changed and its adaptive sync where the
   /// `[output.vrr]` entry changed, so the config applies again. Outputs whose VRR
   /// override was dropped get `ModeUpdated` and a frame; they are returned.
   pub(crate) fn forget_config_overrides(
       state: &mut State,
       dispatcher: &mut Dispatcher,
       previous: &crate::config::RuntimeConfig,
   ) -> Vec<OutputId> {
       let mut vrr_cleared = Vec::new();
       let output_ids: Vec<OutputId> = state.outputs.iter().map(|(output_id, _)| output_id).collect();
       for output_id in output_ids {
           let Some(name) = state.outputs.try_get(output_id).map(|output| output.name.clone()) else {
               continue;
           };
           let scale_changed = previous.output_scale(&name) != state.config.output_scale(&name);
           let vrr_changed = previous.output_vrr_entry(&name) != state.config.output_vrr_entry(&name);
           let Some(output) = state.outputs.try_get_mut(output_id) else {
               continue;
           };
           if scale_changed {
               output.management.scale_override = None;
           }
           if vrr_changed && output.management.adaptive_sync.take().is_some() {
               vrr_cleared.push(output_id);
           }
       }
       for output_id in &vrr_cleared {
           dispatcher.dispatch_to(
               crate::scheduler::output_scheduler_id(*output_id),
               crate::scheduler::OutputSchedulerAction::ModeUpdated,
           );
           crate::drm::request_output(state, *output_id, dispatcher);
       }
       vrr_cleared
   }
   ```
4. Delete `unsupported_change` and replace `apply_configuration` with the complete
   function (identical to Phase 5b's except that the `unsupported_change` check is gone):
   ```rust
   /// `apply` or `test` one configuration: all heads or none.
   pub(crate) fn apply_configuration(
       state: &mut State,
       dispatcher: &mut Dispatcher,
       requests: &[HeadRequest],
       kind: ApplyKind,
   ) -> Result<(), ConfigFailure> {
       // (1) Plan.
       let targets = plan_configuration(state, requests)?;
       let enabling: Vec<OutputId> = targets
           .iter()
           .filter(|target| target.enabled && !was_enabled(state, target.output_id))
           .map(|target| target.output_id)
           .collect();
       let disabling: Vec<OutputId> = targets
           .iter()
           .filter(|target| !target.enabled && was_enabled(state, target.output_id))
           .map(|target| target.output_id)
           .collect();
       let mode_changes: Vec<(OutputId, OutputMode)> = targets
           .iter()
           .filter(|target| {
               target.enabled
                   && state
                       .outputs
                       .try_get(target.output_id)
                       .is_some_and(|output| output.current_mode != target.mode)
           })
           .map(|target| (target.output_id, target.mode.clone()))
           .collect();
       let changes_mode = |output_id: &OutputId| {
           mode_changes.iter().any(|(changed, _)| changed == output_id)
       };

       // (2) TEST_ONLY every mode change and every re-enable without a mode change.
       let mut prepared: Vec<(OutputId, crate::drm::PreparedOutputMode)> = Vec::new();
       for (output_id, mode) in &mode_changes {
           match crate::drm::prepare_output_mode(state, *output_id, mode) {
               Ok(ready) => prepared.push((*output_id, ready)),
               Err(error) => {
                   discard_modes(state, prepared);
                   return Err(ConfigFailure::Drm(error));
               }
           }
       }
       let mut tested: Vec<(OutputId, u64)> = Vec::new();
       for output_id in enabling.iter().filter(|output_id| !changes_mode(output_id)) {
           match crate::drm::test_output_reactivation(state, *output_id) {
               Ok(blob) => tested.push((*output_id, blob)),
               Err(error) => {
                   discard_all(state, &tested);
                   discard_modes(state, prepared);
                   return Err(ConfigFailure::Drm(error));
               }
           }
       }
       if kind == ApplyKind::Test {
           discard_all(state, &tested);
           for (output_id, ready) in prepared {
               crate::drm::keep_tested_mode(state, output_id, ready);
           }
           return Ok(());
       }

       // (3) Real disables.
       let mut turned_off: Vec<OutputId> = Vec::new();
       for output_id in &disabling {
           let result = crate::drm::deactivate_output(state, dispatcher, *output_id);
           // Even a failed disable quiesced and disarmed the output.
           turned_off.push(*output_id);
           if let Err(error) = result {
               for back in &turned_off {
                   crate::drm::relight_output(state, dispatcher, *back);
               }
               discard_all(state, &tested);
               discard_modes(state, prepared);
               return Err(ConfigFailure::Drm(error));
           }
       }

       // (4) Arm the re-enables without a mode change; then stage modes.
       let mut armed: Vec<OutputId> = Vec::new();
       let mut pending = tested.into_iter();
       while let Some((output_id, blob)) = pending.next() {
           if let Err(error) = crate::drm::reactivate_output(state, dispatcher, output_id, blob) {
               let rest: Vec<(OutputId, u64)> = pending.collect();
               discard_all(state, &rest);
               for back in &armed {
                   if let Err(error) = crate::drm::deactivate_output(state, dispatcher, *back) {
                       log::warn!("output {back:?}: undo re-enable: {error}");
                   }
               }
               for back in &turned_off {
                   crate::drm::relight_output(state, dispatcher, *back);
               }
               discard_modes(state, prepared);
               return Err(ConfigFailure::Drm(error));
           }
           armed.push(output_id);
       }
       for (output_id, ready) in prepared {
           crate::drm::stage_output_mode(state, output_id, ready);
           crate::capture::output_removed(state, dispatcher, output_id);
       }
       for output_id in enabling.iter().filter(|output_id| changes_mode(output_id)) {
           let result = crate::drm::test_output_reactivation(state, *output_id)
               .and_then(|blob| crate::drm::reactivate_output(state, dispatcher, *output_id, blob));
           if let Err(error) = result {
               log::warn!("output {output_id:?}: re-enable with a new mode: {error}");
               dispatcher.dispatch_to(*output_id, crate::drm::DrmAction::SyncPower);
           }
       }

       // (5) Infallible state updates. Enables first, so evacuated workspaces find a group.
       for output_id in &enabling {
           enable_in_layout(state, dispatcher, *output_id);
       }
       for output_id in &disabling {
           disable_in_layout(state, dispatcher, *output_id);
       }
       for (output_id, _) in &mode_changes {
           state.refresh_output_from_backend(*output_id);
       }
       let mut changed = commit_layout(state, &targets);
       changed.extend(enabling.iter().copied());
       changed.extend(mode_changes.iter().map(|(output_id, _)| *output_id));
       changed.sort_unstable();
       changed.dedup();

       // (6) Publish.
       if !enabling.is_empty() || !disabling.is_empty() {
           crate::wayland_objects::zwp_linux_dmabuf_feedback_v1::refresh_dmabuf_feedback(state, dispatcher);
           crate::wayland_objects::zwp_linux_dmabuf_feedback_v1::reorder_surface_feedback(state, dispatcher);
           crate::udev::sync_color_control_globals(state, dispatcher);
       }
       if !disabling.is_empty() {
           publish_layout_after_disable(state, dispatcher);
       }
       publish_output_changes(state, dispatcher, &changed);
       Ok(())
   }
   ```
   `ConfigFailure::NotSupportedYet` is now unused: delete the variant.

### 6-4. `ARCHITECTURE.md`
Add a section `## 5.6 Output management` right after `## 5.5 Output power` (5.3 and 5.4
belong to the pointer-warp and virtual-pointer plans; section 30 is taken by other plans):

> `zwlr_output_manager_v1` (hidden from sandboxed clients) shows one head per
> `state::Output`, enabled or not, with its modes. A client's managers are found by
> type on the client; `Client::refresh_output_managers` runs on `OutputStateChanged`,
> `OutputRemoved` and `OutputHeadsChanged` and sends only what changed, then `done` with
> a new per-manager serial. `apply`/`test` sync the manager first; an old serial is
> `cancelled`.
>
> `output_management::plan_configuration` checks a whole configuration without touching
> state (normal transform only, advertised modes, scales 0.25–10 snapped to the mode, at
> least one output enabled). `apply_configuration` then `TEST_ONLY`s every mode change and
> re-enable, commits disables, arms re-enables (undoing its own KMS changes on failure),
> and only then changes state: enables, disables, staged modes, positions, scales,
> adaptive sync. A staged mode swaps its buffers when the next frame starts and is
> committed by the existing deferred modeset; restores and power-on program
> `DrmOutput.drm_mode`. `test` keeps the last tested mode's buffers per output.
>
> Disabled is not powered off (5.5): a disabled output leaves the layout like a
> hot-unplug (workspaces move, `wl_output` withdrawn, power controls fail) and its CRTC
> is fully off, but it stays in `state.outputs`, so its head stays. Disabling resets
> `powered` to `true`; `State::output_wants_crtc` (enabled and powered) keeps the power
> path from relighting it.
>
> Client changes are runtime only. A reload drops `management.scale_override` for outputs
> whose `[output.scales]` entry changed and `management.adaptive_sync` for those whose
> `[output.vrr]` entry changed; enabled state, mode and position are not config values
> and stay.
>
> Manual check: `wlr-randr`; `wlr-randr --output DP-1 --pos 1920,0 --scale 1.5`;
> `--off`/`--on`; `--mode 1280x720`; `--adaptive-sync disabled`; kanshi with two profiles.

### Tests (Phase 6)
`src/output_management.rs`:
1. `adaptive_sync_override_beats_the_config` — VRR-capable DP-1 (`vrr_capable = true`,
   `vrr_range = Some(VrrRange { min_refresh_millihz: 48_000, max_refresh_millihz: 60_000 })`),
   config `[output.vrr]\n"DP-1" = "off"`: reported `false`; apply `set_adaptive_sync(true)`:
   `management.adaptive_sync == Some(true)`, `state.output_vrr_allowed(dp1)`, reported
   `true`, `OutputStateChanged` queued for DP-1.
2. `disabling_adaptive_sync_wins_over_on` — default config (`on`), apply `false`:
   `!output_vrr_allowed`, reported `false`.
3. `forget_config_overrides_is_per_table` — DP-1 with both overrides set; `previous` =
   config with `[output.scales] "DP-1" = 1.0`, new = `"DP-1" = 1.5`, no `[output.vrr]`
   change: scale override `None`, adaptive sync still `Some`, returns `[]`. Then a change of
   only `[output.vrr] "DP-1"`: adaptive sync `None`, returns `[dp1]`, a `ModeUpdated` for
   DP-1's scheduler queued.
4. `adaptive_sync_on_an_incapable_output_still_fails` — `Err(AdaptiveSyncUnsupported)`.
In the manager tests: `the_head_reports_adaptive_sync_changes` — after test 1's apply,
`refresh_output_managers`: head opcode 13 with arg 1, manager `done`.

Earlier tests this phase invalidates:
- Delete Phase 2a test 8 `a_real_change_is_not_supported_yet` (`NotSupportedYet` no
  longer exists).

**Done when:** `cargo build` (no new warnings) and `cargo test` pass;
`wlr-randr --output DP-1 --adaptive-sync disabled` turns VRR off (`drm_info` shows
`VRR_ENABLED 0` on that CRTC) and the head reports it; `--adaptive-sync enabled` turns it
back on; ARCHITECTURE.md has section 5.6.

**Commit** (stage only this phase's files by name; message exactly):
```
Let output-management clients toggle adaptive sync

set_adaptive_sync overrides general.vrr and [output.vrr] for that output
until restart or until its [output.vrr] entry changes. Every change is now
supported, so the not-yet gate goes. Document output management.
```

---

## Open questions (DEFAULTs taken; the user may change them)

1. **Config reload scope** — DEFAULT: per property: a changed `[output.scales]` entry drops
   the client's scale, a changed `[output.vrr]` entry drops its adaptive sync; enabled
   state, mode and position are kept. Alternative: "config re-applied" = back to startup
   state (re-enable, preferred mode, auto position).
2. **Custom modes** — DEFAULT: matched to an advertised mode of the same size (±500 mHz;
   0 = current or highest refresh); no CVT/GTF timing generation.
3. **Scale bounds** — DEFAULT `0.25..=10.0` → `failed` outside.
4. **Multi-head `TEST_ONLY`** — DEFAULT: one test per CRTC; a set of modes that fits per
   CRTC but not together on one GPU is only caught when the deferred commit fails.
5. **`succeeded` before the real modeset** — DEFAULT: sent after `TEST_ONLY` and staging,
   like startup and VT restore. A later real commit failure is logged, not reverted.
6. **Capture sessions on a mode change** — DEFAULT: stopped.
7. **Released heads** — DEFAULT: not required in later configurations; keep their state.
8. **Heads of another manager** — DEFAULT: ignored (no spec error); the configuration's
   own head is still required.
9. **Tested-mode cache** — DEFAULT: one cached prepared mode per output, dropped on a
   different test, a stage or a disable; no timer.
10. **Transforms** — rejected with `failed` until tema has output rotation.
11. **Late flip event after a disable** — the blocking disable waits for a flip in flight;
    a late event finds an idle pipeline (`finish_page_flip` returns `None`) and
    `resync_power_after_flip` sees `output_wants_crtc == crtc_powered == false`. Not
    unit-tested (needs DRM).
