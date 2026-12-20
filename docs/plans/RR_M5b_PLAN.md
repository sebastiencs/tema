# M5b Plan — KMS 0-Connector Startup GPUs, Multi-CRTC VT Restore & Hotplug Completeness

## Summary

This plan implements **Milestone M5b** of `RENDER_REVIEW_DESIGN.md`: keeping display-capable GPUs with 0 connected monitors at startup alive in `awaiting_monitor` for late hotplug (`8-#1`), verifying inherited CRTC modes (`Crtc.current_mode`) and disabling unused active CRTCs and stale overlay planes at startup (`8-#2`), matching modes by full timing (`same_drm_mode` including `hskew`/`vscan`) and excluding `non-desktop` swaps on hotplug/resume (`8-#10`), handling `"link-status" == "Bad"` link retraining on startup, hotplug, and resume (`8-#12`), and upgrading VT restore to refresh full `DrmResources` / `Connector` state, validate multi-CRTC restores atomically in one `TEST_ONLY` (with per-output fallback and conflicting/unused CRTC reset before deferred per-output commits), tear down failed restore CRTCs cleanly into `awaiting_monitor` with zero zombie `DrmOutput` or fatal session exit, and sync refreshed output metadata into `State` (`8-#3`, `8-#4`, `8-#10`).

## Prerequisites

- Base commit: `render-review` @ `4afdd36` (includes `M1`–`M4b`, `M5a`, `M6a`–`M6b`).
- Dedicated worktree/branch for M5b: `/home/sebastien/travaux/tema/.claude/worktrees/rr-m5b` on branch `rr-m5b` cut from `render-review` (`4afdd36`).

## Read First

- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/RENDER_REVIEW_DESIGN.md` (Section 6, Milestone M5b).
- `/home/sebastien/travaux/tema/RENDER_REVIEW/8-kms-discovery.md` (`#1`, `#2`, `#3`, `#4`, `#10`, `#12` `link-status`).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/drm.rs` (lines 1005–1025, 2180–2225, 2915–2945, 3165–3430, 4140–4325, 4515–4565, 4880–5185, 5740–5795, 5915–5955, 6070–6120, 6920–7260, 7605–7705, 7845–7970, 10915–10965, 14595–14620, 18655–18680, 20430–20565).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/udev.rs` (lines 75–95, 220–245, 440–620, 835–885, 950–1075, 1300–1340, 1790–1850).

## What It Is, and What It Is Not

**What works when M5b is done:**
- A display-capable GPU (`!resources.crtcs.is_empty() && !resources.connectors.is_empty()`) with 0 connected monitors at startup succeeds in `Drm::create_drm`, enters `Udev.awaiting_monitor` (keeping the session and GPU alive for late hotplug/resume), and skips empty `add_output_nodes` (`8-#1`). Displayless/compute-only cards (`crtcs.is_empty() || connectors.is_empty()`) are still rejected cleanly.
- Startup verifies `Crtc.current_mode` (read via `drm.get_crtc`) against `connector.preferred_mode` using full-timing `same_drm_mode` (including `hskew`/`vscan`) before inheriting a live CRTC, disables unused active/routed CRTCs in `reset_stale_pipelines` (without touching `existing` live outputs), and detaches stale non-primary overlay planes on inherited CRTCs in both `program_scanout_buffers` and `submit_render_buffer` (`8-#2`).
- `unplugged_outputs` and VT restore validate retained modes with full-timing `same_drm_mode` (including `hskew`/`vscan`) and reject `non-desktop` swaps (`8-#10`).
- Connector `"link-status"` (`"Good"` / `"Bad"`) is parsed in `make_connector`; `inherits_live_crtc` returns `false` when `is_bad`; `ALLOW_MODESET` commits (`program_scanout_buffers`, `modeset_request`, `append_pending_crtc_properties`) write `link-status = Good` when `is_bad`; commit success clears `is_bad = false`; and udev `change` (`reprobe_connectors`) arms full-modeset retrains on powered surviving outputs with `is_bad == true` (without discarding in-flight flips) and triggers redraw + `RequestFrameReason::ModeChange` in `Udev` (`8-#12`).
- VT restore (`restore_outputs_in_place`) refreshes `self.resources = Self::list_resources(&self.fd)` once, updates full `Connector`/CRTC/plane metadata for retained outputs, validates all restored outputs + unused/disabled CRTC disables together in one atomic multi-CRTC `TEST_ONLY` (falling back per-output if one monitor fails), switches off conflicting/unused CRTCs in a single `ALLOW_MODESET` commit before arming per-output `PendingModeset`s, tears down failed restore CRTCs cleanly via the unplug path into `awaiting_monitor` with `FinalizeOutputRemoval` (no zombie `DrmOutput`, no fatal `NoUsableOutput` exit), and calls `sync_output_nodes_for_backend` for surviving restored outputs (`8-#3`, `8-#4`, `8-#10`).

**What is out of scope:**
- Rotated output rendering (`panel orientation`, D11).
- Animation timing/picking (M7, running in parallel in Wave 3).
- SHM caching and GPU pooling (M8a/b).

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| **D2** | Keep the DRM monolith in place for behavioral fixes (no structural split of `src/drm.rs`). |
| **D11** | `panel orientation` stays read/logged only (already landed in M5a); no rotated rendering. |

## Versions

No new dependencies.

## Phase Dependency Graph

```text
M5b-P1 (drm.rs, udev.rs: 0-connector startup GPUs in awaiting_monitor + full-timing same_drm_mode/unplugged_outputs)
   │
   ▼
M5b-P2 (drm.rs: Crtc.current_mode verification + unused active CRTC cleanup + inherited CRTC overlay detach)
   │
   ▼
M5b-P3 (drm.rs, udev.rs: link-status == BAD discovery, ALLOW_MODESET Good programming, hotplug retrain)
   │
   ▼
M5b-P4 (drm.rs, udev.rs: atomic multi-CRTC VT restore, full connector refresh, non-fatal failed-restore teardown + sync_output_nodes)
```

All four phases edit `src/drm.rs`, so they run sequentially on branch `rr-m5b`.

---

## Phase M5b-P1 — 0-Connector Startup GPUs (`awaiting_monitor`) & Full-Timing Mode Matching

**Goal:** Keep display-capable GPUs with 0 connected monitors at startup alive in `Udev.awaiting_monitor`, and upgrade `same_drm_mode` and `unplugged_outputs` to compare full timings (`hskew`, `vscan`) and reject `non-desktop` swaps.

**Edit:**
- `src/drm.rs`
- `src/udev.rs`

**Contracts:**

```rust
// src/drm.rs:
fn same_drm_mode(a: &control::Mode, b: &control::Mode) -> bool {
    a.size() == b.size()
        && a.clock() == b.clock()
        && a.hsync() == b.hsync()
        && a.vsync() == b.vsync()
        && a.hskew() == b.hskew()
        && a.vscan() == b.vscan()
        && a.flags() == b.flags()
}

fn resources_support_display(
    crtcs: &BTreeMap<crtc::Handle, Crtc>,
    connectors: &BTreeMap<connector::Handle, Connector>,
) -> bool {
    !crtcs.is_empty() && !connectors.is_empty()
}
```

**Steps:**
1. **`src/drm.rs` (`same_drm_mode` & `unplugged_outputs`):**
   - Update `same_drm_mode` (`src/drm.rs:1011–1017`) to include `a.hskew() == b.hskew() && a.vscan() == b.vscan()`.
   - Update `unplugged_outputs` (`src/drm.rs:2919–2938`):
     - Require `connected` to also exclude `connector.non_desktop`:
       `let connected = connector.is_some_and(|c| matches!(c.state, connector::State::Connected) && !c.non_desktop);`
     - Replace `candidate.size() == mode.size()` with `same_drm_mode(candidate, mode)`.
2. **`src/drm.rs` (`Drm::create_drm`, lines 4181–4202):**
   - Add `resources_support_display(&resources.crtcs, &resources.connectors)`.
   - Right after `let resources = Self::list_resources(&drm)?;`, check:
     ```rust
     if !resources_support_display(&resources.crtcs, &resources.connectors) {
         return Err("DRM device has no display CRTCs or connectors".into());
     }
     ```
   - Remove the `if outputs.is_empty() { return Err("no usable connector".into()); }` check at lines `4199–4201`, and log at `info` when `outputs.is_empty()` ("DRM backend initialized with no connected monitor; waiting for hotplug").
   - Note: `Drm::init_drm_outputs` still runs `reset_stale_pipelines` even when `selected` is empty (which Phase 2 will extend to switch off any unused active CRTCs on a 0-connected-monitor GPU too!).
3. **`src/udev.rs` (`Udev::on_drm_taken`, lines 1001–1032):**
   - When `drm_output_ids.is_empty()`:
     - Log `log::info!("DRM device {devnum} started with no connected monitor; waiting for one");`
     - Insert `self.awaiting_monitor.insert(devnum);`
     - Do **not** call `self.add_output_nodes(...)` (avoids spurious `OutputHeadsChanged` and empty `sync_output_nodes_for_backend`).
   - Otherwise (`!drm_output_ids.is_empty()`):
     - Call `self.awaiting_monitor.remove(&devnum);` and `self.add_output_nodes(drm_id, drm_output_ids, state, dispatcher);` as before.
   - Keep `DrmReader`, `wp_linux_drm_syncobj`, `sync_color_control_globals`, `refresh_dmabuf_feedback`, `reorder_surface_feedback`, and `self.settle_initial_drm(devnum, state)` running for both cases. Because `self.awaiting_monitor` contains `devnum`, `drm_restore_pending()` returns `true` and `settle_initial_drm` -> `fatal_if_no_output` keeps the session alive waiting for hotplug!
   - Also extract a small testable helper on `Udev`, e.g. `fn record_drm_startup_outputs(&mut self, devnum: libc::dev_t, has_outputs: bool)` (inserts `devnum` into `awaiting_monitor` when `!has_outputs`, removes when `has_outputs`), so `udev::tests` can unit-test 0-output startup settling + `bringup_decision` + `fatal_if_no_output` directly without a real DRM fd!

**Tests:**
- In `src/drm.rs` (`crtc_assignment_tests`):
  - `same_drm_mode_distinguishes_timings_hskew_vscan_and_flags`: checks identical modes match, while differing `clock`, `hsync`, `vsync`, `hskew`, `vscan`, or `flags` (at the same `1920x1080` size) do NOT match.
  - `unplugged_outputs_rejects_same_size_different_timing_and_non_desktop_swap`: extends `a_reprobe_reports_outputs_whose_monitor_left_or_changed` (or adds a sibling test) verifying that a monitor swapped at the same `1920x1080` resolution with a different pixel clock / flags, OR swapped to a `non_desktop = true` connector, is reported as unplugged.
  - `resources_support_display_requires_both_crtcs_and_connectors`: verifies `false` when `crtcs` or `connectors` is empty, `true` when both are non-empty.
- In `src/udev.rs` (`tests`):
  - `zero_output_startup_gpu_enters_awaiting_monitor_and_keeps_session_alive`: inserts `devnum` into `initial_drm`, calls `record_drm_startup_outputs(devnum, false)` + `settle_initial_drm(devnum, &state)`, verifies `Ok(())` (no `NoUsableOutput` shutdown) and `udev.awaiting_monitor.contains(&devnum)`; then verifying removing `devnum` from `awaiting_monitor` triggers `NoUsableOutput` when no other outputs exist.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema -- crtc_assignment_tests udev::tests`

**Commit:** `Keep 0-connector startup GPUs in awaiting_monitor and match modes by full timing`

---

## Phase M5b-P2 — Startup Inherited CRTC Mode Verification, Unused CRTC Cleanup & Stale Overlay Detach

**Goal:** Verify inherited CRTC modes match `preferred_mode` before skipping a full modeset, switch off unused active/routed CRTCs at startup/hotplug without touching live outputs, and detach stale non-primary overlay planes on inherited CRTCs.

**Edit:**
- `src/drm.rs`

**Contracts:**

```rust
// src/drm.rs — add `current_mode` to Crtc:
#[derive(Clone, Debug)]
struct Crtc {
    handle: crtc::Handle,
    index: usize,
    possible_planes: HashSet<plane::Handle>,
    active: bool,
    active_prop: Option<control::property::Handle>,
    current_mode: Option<control::Mode>,
    owned_mode_blob_id: Option<u64>,
    mode_id_prop: Option<control::property::Handle>,
    color: CrtcColorProperties,
    vrr_enabled_prop: Option<control::property::Handle>,
    vrr_enabled: bool,
}

// Updated ConnectorInUse::inherits_live_crtc:
impl ConnectorInUse {
    fn inherits_live_crtc(&self) -> bool {
        self.crtc.active
            && self.connector.current_crtc == Some(self.crtc.handle)
            && self
                .crtc
                .current_mode
                .zip(self.connector.preferred_mode)
                .is_some_and(|(current, preferred)| same_drm_mode(&current, &preferred))
    }
}

// Shared predicate for active, connector-routed, or plane-holding CRTCs outside `keep` (reused in P4):
fn active_or_routed_crtcs_excluding(
    crtcs: &BTreeMap<crtc::Handle, Crtc>,
    connectors: &BTreeMap<connector::Handle, Connector>,
    planes: &BTreeMap<plane::Handle, Plane>,
    keep: &BTreeSet<crtc::Handle>,
) -> BTreeSet<crtc::Handle>

// Updated crtcs_to_reset taking free_crtcs and drm_resources so unused active/routed CRTCs are also reset:
fn crtcs_to_reset(
    selected: &[ConnectorInUse],
    free_crtcs: &BTreeMap<crtc::Handle, Crtc>,
    connectors: &BTreeMap<connector::Handle, Connector>,
    planes: &BTreeMap<plane::Handle, Plane>,
) -> BTreeSet<crtc::Handle>

// Update cached DrmResources after a successful CRTC-disable atomic commit so subsequent
// init_drm_outputs/add_plugged_outputs do not see stale active/routed/plane state:
fn mark_crtcs_disabled_in_resources(
    crtcs: &mut BTreeMap<crtc::Handle, Crtc>,
    connectors: &mut BTreeMap<connector::Handle, Connector>,
    planes: &mut BTreeMap<plane::Handle, Plane>,
    disabled: &BTreeSet<crtc::Handle>,
)
```

**Steps:**
1. **`Crtc.current_mode` (`src/drm.rs:3169`, `7657–7700`):**
   - Add `current_mode: Option<control::Mode>` to `Crtc`.
   - In `Drm::make_crtc`, query `let current_mode = drm.get_crtc(crtc).ok().and_then(|info| info.mode());` and store it on `Crtc`.
   - In `crtc_assignment_tests::test_crtc` (`src/drm.rs:20324`), initialize `current_mode: None`.
2. **`ConnectorInUse::inherits_live_crtc` (`src/drm.rs:3342–3344`):**
   - Require `self.crtc.current_mode.zip(self.connector.preferred_mode).is_some_and(|(current, preferred)| same_drm_mode(&current, &preferred))` in addition to `self.crtc.active && self.connector.current_crtc == Some(self.crtc.handle)`.
   - Update existing `crtc_assignment_tests::a_monitor_already_lit_on_its_crtc_keeps_it_without_a_modeset` (`src/drm.rs:20462`): set CRTC 40 to `active: false` (`test_crtc(40, 0, false, 140)`), set CRTC 41 `current_mode = Some(test_mode(1920, 1080))`, and set connector 7 `preferred_mode = Some(test_mode(1920, 1080))` so `assert!(crtcs_to_reset(...).is_empty())` tests live-CRTC inheritance cleanly without conflicting with unused-active-CRTC cleanup.
3. **Unused active/routed CRTC cleanup & resource cache sync (`crtcs_to_reset`, `build_crtc_reset_request`, `mark_crtcs_disabled_in_resources`, `reset_stale_pipelines`, `deactivate_output_crtc`, lines `3415–3428`, `4476–4517`, `6915–6965`, `7606–7655`):**
   - Implement `active_or_routed_crtcs_excluding`: for every `(handle, crtc)` in `crtcs` where `!keep.contains(handle)`, include `*handle` if `crtc.active` OR any connector in `connectors.values()` has `current_crtc == Some(*handle)` OR any plane in `planes.values()` has `crtc_handle == Some(*handle)`.
   - In `crtcs_to_reset`:
     - Compute `inherited` = handles of `selected` entries where `in_use.inherits_live_crtc()` is true.
     - Compute `selected_crtcs` = handles of ALL `selected` entries.
     - Start `reset` with `active_or_routed_crtcs_excluding(free_crtcs, connectors, planes, &selected_crtcs)`.
     - For every `in_use` in `selected` where `!in_use.inherits_live_crtc()`: insert `in_use.crtc.handle` and `in_use.connector.current_crtc` (if `Some`), excluding `inherited`.
     - Filter `reset.retain(|crtc| free_crtcs.contains_key(crtc));` so live `existing` outputs' CRTCs are NEVER touched.
   - Extract a pure request builder `fn build_crtc_reset_request(reset: &BTreeSet<crtc::Handle>, crtcs: &BTreeMap<crtc::Handle, Crtc>, connectors: &BTreeMap<connector::Handle, Connector>, planes: &BTreeMap<plane::Handle, Plane>) -> TaggedAtomicModeReq` that:
     - Sets `ACTIVE = 0`, `MODE_ID = Blob(0)` on every CRTC in `reset`.
     - Sets `connector.CRTC_ID = None` on every connector with `current_crtc` in `reset`.
     - Calls `detach_plane` on every plane with `crtc_handle` in `reset`.
   - Implement `mark_crtcs_disabled_in_resources`: for every CRTC in `disabled`, sets `crtc.active = false` and `crtc.current_mode = None`; for every connector in `connectors.values_mut()` whose `current_crtc` is in `disabled`, sets `connector.current_crtc = None`; for every plane in `planes.values_mut()` whose `crtc_handle` is in `disabled`, sets `plane.crtc_handle = None`.
   - Change `Drm::init_drm_outputs` (`src/drm.rs:6915`) and `Drm::reset_stale_pipelines` (`src/drm.rs:7606`) to take `drm_resources: &mut DrmResources` (and `selected: &mut [ConnectorInUse]` in `reset_stale_pipelines`). Update the 2 call sites (`Drm::create_drm` with `let mut resources = ...` and `Drm::add_connected_outputs` passing `&mut self.resources`).
   - In `Drm::reset_stale_pipelines`: call `build_crtc_reset_request(&reset, &drm_resources.crtcs, &drm_resources.connectors, &drm_resources.planes)` and commit with `ALLOW_MODESET`. On `Ok(())`, call `mark_crtcs_disabled_in_resources(&mut drm_resources.crtcs, &mut drm_resources.connectors, &mut drm_resources.planes, &reset)` and set `in_use.crtc.active = false; in_use.crtc.current_mode = None;` on every `selected` entry whose `crtc.handle` was in `reset`.
   - In `Drm::init_drm_outputs` (`src/drm.rs:6955–6964`): before calling `Self::init_drm_output(...)` (which moves `in_use`), capture `let crtc_handle = in_use.crtc.handle;` and `let inherited = in_use.inherits_live_crtc();`. On `Err(error)`, log the error and, if `inherited`, commit `build_crtc_reset_request(&BTreeSet::from([crtc_handle]), &drm_resources.crtcs, &drm_resources.connectors, &drm_resources.planes)` with `ALLOW_MODESET` (on `Ok(())`, call `mark_crtcs_disabled_in_resources` for `crtc_handle`) so a failed inherited output does not stay lit unmanaged.
   - In `Drm::deactivate_output_crtc` (`src/drm.rs:4476–4517`): after `self.disable_output(drm_crtc_id)?` succeeds, also set `output.in_use.crtc.current_mode = None;` alongside `output.in_use.crtc.active = false;`, read `crtc_handle = output.in_use.crtc.handle`, and call `mark_crtcs_disabled_in_resources(&mut self.resources.crtcs, &mut self.resources.connectors, &mut self.resources.planes, &BTreeSet::from([crtc_handle]))` so subsequent hotplug `add_connected_outputs` never sees stale `active/current_crtc/crtc_handle` for a disabled or unplugged output.
4. **Detach stale non-primary overlay planes on inherited CRTCs (`8-#2d`):**
   - Extract helper `fn stale_non_primary_planes(in_use: &ConnectorInUse, include_cursor: bool) -> Vec<(plane::Handle, control::property::Handle, control::property::Handle)>`:
     - Returns `(plane.handle, plane.fb_id, plane.crtc_id)` for every plane in `in_use.planes` where `plane.handle != primary.handle` AND (`include_cursor || Some(plane.handle) != cursor_handle`).
   - In `program_scanout_buffers` (`src/drm.rs:7206–7224`): move `for (handle, fb_id, crtc_id) in stale_non_primary_planes(in_use, true) { detach_plane(&mut changes, handle, fb_id, crtc_id); }` **OUTSIDE** `if let Some(mode_blob_id) = mode_blob_id` so startup `TEST_ONLY` also detaches leftover overlays on inherited CRTCs.
   - In `submit_render_buffer` (`src/drm.rs:5763–5773`, `5922–5944`):
     - Populate `detached_planes` whenever `pending_modeset.is_some()` (NOT only `if crtc_commit.is_some()`!), using `stale_non_primary_planes(&output.in_use, crtc_commit.is_some())` (when `crtc_commit.is_none()`, we detach all overlay/extra planes while `append_cursor_plane_changes` at `:5945` manages the cursor plane cleanly; when `crtc_commit.is_some()`, detaching all non-primary planes before `append_cursor_plane_changes` preserves existing behavior!).
     - Move `for (handle, fb_id, crtc_id) in &detached_planes { detach_plane(&mut changes, *handle, *fb_id, *crtc_id); }` inside `if let Some(pending) = pending_modeset { ... }` **OUTSIDE** `if pending_modeset_scope(pending.crtc.is_some()) == PendingModesetScope::PlaneCrtcConnector` so inherited CRTCs also detach leftover overlays on frame 1!
     - Keep `pending_modeset_scope` and its existing test (`src/drm.rs:18660`) unchanged.
   - Update existing calls to `crtcs_to_reset` in `crtc_assignment_tests` (`src/drm.rs:20449, 20478, 20523`).

**Tests (in `src/drm.rs` `crtc_assignment_tests`):**
- `inherits_live_crtc_requires_matching_current_mode_timings`: verifies `true` when active + routed + matching full timings, `false` when `current_mode` is `None`, `false` when resolution differs, and `false` when resolution matches (`1920x1080`) but clock/flags differ.
- `crtcs_to_reset_includes_unused_active_and_routed_free_crtcs_without_touching_inherited`: verifies an unselected active CRTC (or inactive CRTC with a still-routed connector/plane) in `free_crtcs` is included in `crtcs_to_reset`, while an inherited selected CRTC is excluded and CRTCs absent from `free_crtcs` (existing live outputs) are excluded.
- `stale_non_primary_planes_selects_overlays_on_inherited_crtcs_without_touching_primary_or_cursor`: verifies `include_cursor == false` returns only non-primary, non-cursor planes (overlays), and `include_cursor == true` includes cursor plane too.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema -- crtc_assignment_tests presentation_timing_tests`

**Commit:** `Verify inherited CRTC modes, disable unused CRTCs, and detach stale overlays at startup`

---

## Phase M5b-P3 — Connector `link-status == BAD` Discovery, Programming & Hotplug Retrain

**Goal:** Parse `"link-status"`, refuse inheriting a `Bad` link, program `link-status = Good` on `ALLOW_MODESET` commits, clear `is_bad` on modeset commit success, and trigger modeset retraining when udev `change` reports `link-status == Bad`.

**Edit:**
- `src/drm.rs`
- `src/udev.rs`

**Contracts:**

```rust
// src/drm.rs:
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectorLinkStatus {
    pub handle: control::property::Handle,
    pub good: u64,
    pub bad: u64,
    pub is_bad: bool,
}

// Field on Connector:
pub link_status: Option<ConnectorLinkStatus>,

// Helper on Connector:
impl Connector {
    fn link_status_is_bad(&self) -> bool {
        self.link_status.is_some_and(|ls| ls.is_bad)
    }

    fn link_status_reset(&self) -> Option<(control::property::Handle, u64)> {
        self.link_status
            .filter(|ls| ls.is_bad)
            .map(|ls| (ls.handle, ls.good))
    }
}

// Returned by Drm::reprobe_connectors:
#[derive(Debug, Default)]
pub(crate) struct ReprobeOutcome {
    pub unplugged_crtcs: Vec<u32>,
    pub retrain_crtcs: Vec<u32>,
}
```

Add `link_status_good: Option<(control::property::Handle, u64)>` to `PendingCrtcCommit` (`src/drm.rs:2185`).

**Steps:**
1. **`ConnectorLinkStatus` parsing (`src/drm.rs`):**
   - Add `ConnectorLinkStatus`, `Connector.link_status`, `link_status_is_bad()`, and `link_status_reset()`.
   - Add helper `fn connector_link_status(props: &BTreeMap<String, (u64, property::Info)>) -> Option<ConnectorLinkStatus>` reading `"link-status"` using `colorspace_enum(info, b"Good")` and `colorspace_enum(info, b"Bad")`, setting `is_bad = *value == bad`.
   - Populate `link_status: connector_link_status(&props)` in `Drm::make_connector` (`src/drm.rs:7930+`) and `link_status: None` in `crtc_assignment_tests::test_connector`.
   - Update `ConnectorInUse::inherits_live_crtc` to also require `!self.connector.link_status_is_bad()` (so a bad link at startup or hotplug always triggers a full modeset with `link-status = Good`).
2. **Writing `link-status = Good` on `ALLOW_MODESET` commits only (`src/drm.rs`):**
   - Update `PendingCrtcCommit` (`src/drm.rs:2185`) to add `link_status_good: Option<(control::property::Handle, u64)>`, and update `append_pending_crtc_properties` (`src/drm.rs:2194`) to add `(commit.connector, handle, Value::Unknown(good))` when `Some((handle, good))`.
   - Update all 2 `PendingCrtcCommit` construction sites:
     - `program_scanout_buffers` (`src/drm.rs:7208`): `link_status_good: in_use.connector.link_status_reset()`.
     - `submit_render_buffer` (`src/drm.rs:5755`): `link_status_good: output.in_use.connector.link_status_reset()`.
   - Update `modeset_request` (`src/drm.rs:5113`): if `let Some((prop, good)) = output.in_use.connector.link_status_reset()`, add `(output.in_use.connector.handler, prop, Value::Unknown(good))`.
   - In `submit_render_buffer` (`src/drm.rs:6078–6088`), inside `pending.crtc.and_then(|crtc_state| { ... })` (when a full modeset commit succeeds), clear `if let Some(ls) = output.in_use.connector.link_status.as_mut() { ls.is_bad = false; }`.
3. **Hotplug `link-status == BAD` retrain arming (`src/drm.rs` & `src/udev.rs`):**
   - Add `Drm::arm_link_retrain(&mut self, drm_crtc_id: u32) -> Result<(), String>`:
     - Requires output exists, `!output.unplugged && !output.layout_disabled && output.crtc_powered`.
     - If `output.staged_mode.is_some()`: return `Ok(())` (the staged modeset will install and commit `PendingCrtc` + `link-status = Good` on the next frame without touching anything!).
     - If `output.pending_modeset.and_then(|p| p.crtc).is_some()`: return `Ok(())` (a full modeset is already armed and will write `link-status = Good` on the next frame!).
     - Otherwise: read `let mode = output.drm_mode; let (w, h) = mode.size();`, create `mode_blob_id` via `self.fd.create_property_blob(&Self::modeinfo_from_mode(mode)).map_err(|e| format!("mode blob: {e}"))?` and extract `let mode_blob_id = match blob { control::property::Value::Blob(id) => id, _ => return Err("mode blob id missing".into()) };` (matching `test_crtc_restore`), set `output.pending_modeset = Some(PendingModeset { geometry: primary_plane_geometry(u64::from(w), u64::from(h)), crtc: Some(PendingCrtc { mode_blob_id }) })`, and call `output.pipeline.set_force_full_redraw(true)`. **Do NOT call `reset_after_session_resume()`** (an in-flight flip may still be pending and will complete normally before the next frame commits the retrain!).
   - Update `Drm::reprobe_connectors(&mut self, arm_retrains: bool) -> Result<ReprobeOutcome, String>` (`src/drm.rs:4282–4301`):
     - After updating surviving outputs' `output.in_use.connector = connector.clone()`, if `arm_retrains` is `true`, collect all surviving powered non-unplugged non-disabled CRTC IDs where `output.in_use.connector.link_status_is_bad()`.
     - For each such `crtc_id`: log at `warn` ("connector {} reported link-status=BAD; scheduling modeset retrain"), call `self.arm_link_retrain(crtc_id)` (log warning on error, push `crtc_id` to `retrain_crtcs` on `Ok`).
     - When `arm_retrains` is `false` (used during VT resume before `resume_drm_backend`), leave `retrain_crtcs` empty so no throwaway mode blobs are allocated and immediately discarded.
     - Return `Ok(ReprobeOutcome { unplugged_crtcs: gone, retrain_crtcs })`.
   - Update `Udev::remove_unplugged_outputs(&mut self, drm_id: DrmId, devnum: libc::dev_t, arm_retrains: bool, state: &mut State, dispatcher: &mut Dispatcher) -> Vec<u32>` (`src/udev.rs:474–507`):
     - Call `state.drm.get_mut(drm_id).reprobe_connectors(arm_retrains)`. On `Err`, log warning and return `Vec::new()`.
     - If `outcome.unplugged_crtcs.is_empty()`, **`return outcome.retrain_crtcs;`** (do NOT return `Vec::new()` — a connected monitor reporting `link-status=BAD` has no unplugged CRTCs!).
     - Otherwise tear down each CRTC in `outcome.unplugged_crtcs`, call `self.publish_outputs_unplugged(state, dispatcher)`, and return `outcome.retrain_crtcs`.
     - In `Udev::handle_drm_change_for_devnum` (`src/udev.rs:457`): call `let retrain_crtcs = self.remove_unplugged_outputs(drm_id, devnum, true, state, dispatcher);` and after `add_plugged_outputs` / `sync_output_nodes_for_backend`, for each `crtc_id` in `retrain_crtcs`, if `let Some(output_id) = state.output_id_for_drm_crtc(drm_id, crtc_id)`: call `state.force_output_redraw(output_id)` and `crate::drm::request_output_frame(state, output_id, crate::scheduler::RequestFrameReason::ModeChange, dispatcher)`.
     - In `Udev::restore_ready_drm` (`src/udev.rs:858`): call `let _ = self.remove_unplugged_outputs(drm_id, devnum, false, state, dispatcher);` because `resume_drm_backend` immediately arms full restores for all retained outputs anyway!

**Tests (in `src/drm.rs` `crtc_assignment_tests`):**
- `inherits_live_crtc_is_false_when_link_status_is_bad`: verifies a connected active matching-mode connector with `link_status.is_bad == true` returns `inherits_live_crtc() == false`.
- `append_pending_crtc_properties_writes_link_status_good_only_when_bad`: verifies `PendingCrtcCommit` with `link_status_good: Some((prop, 0))` emits `(connector, prop, 0)` in `TaggedAtomicModeReq`, and `None` omits it.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema -- crtc_assignment_tests presentation_timing_tests udev::tests`

**Commit:** `Handle connector link-status BAD retraining on startup, hotplug, and modeset`

---

## Phase M5b-P4 — Atomic Multi-CRTC VT Restore, Full Connector Refresh & Non-Fatal Restore Teardown

**Goal:** Refresh full `DrmResources`/`Connector` state during VT restore, validate restored outputs atomically in one multi-CRTC `TEST_ONLY` (with per-output fallback and conflicting/unused CRTC reset before deferred commits), tear down failed restore CRTCs cleanly into `awaiting_monitor` with zero zombie `DrmOutput` or fatal session exit, and sync refreshed output state into `State`.

**Edit:**
- `src/drm.rs`
- `src/udev.rs`

**Contracts:**

```rust
// src/drm.rs:
struct RestoreModesetTarget<'a> {
    in_use: &'a ConnectorInUse,
    mode_blob_id: u64,
    fb: control::framebuffer::Handle,
    size: (u16, u16),
    max_bpc: Option<ScanoutMaxBpc>,
}

fn append_modeset_request(
    changes: &mut TaggedAtomicModeReq,
    in_use: &ConnectorInUse,
    mode_blob_id: u64,
    fb: control::framebuffer::Handle,
    (width, height): (u16, u16),
    max_bpc: Option<ScanoutMaxBpc>,
)

/// Build a combined multi-CRTC restore `TaggedAtomicModeReq` in exact overwrite order:
/// 1. `build_crtc_reset_request(disabled_crtcs, crtcs, connectors, planes)` (switches off unused/disabled CRTCs),
/// 2. unroute (`CRTC_ID = None`) every connector in `connectors` whose `current_crtc` is in `restored_crtcs`
///    and whose `handler` is NOT in `restored_connectors` (prevents EINVAL from foreign connectors left on a restored CRTC),
/// 3. detach every foreign plane in `planes` whose `crtc_handle` is in `restored_crtcs`
///    and whose `handle` is NOT in that CRTC's `in_use.planes`,
/// 4. append `append_modeset_request` for every target in `restored` (overwriting any prior clear on restored objects).
fn build_multi_crtc_restore_request(
    crtcs: &BTreeMap<crtc::Handle, Crtc>,
    connectors: &BTreeMap<connector::Handle, Connector>,
    planes: &BTreeMap<plane::Handle, Plane>,
    disabled_crtcs: &BTreeSet<crtc::Handle>,
    restored: &[RestoreModesetTarget<'_>],
) -> TaggedAtomicModeReq

/// CRTCs that must be switched off via a blocking `ALLOW_MODESET` reset commit before
/// deferred per-output `PendingModeset` frames run:
/// - any unused/disabled CRTC in `crtcs` (not in `restored_crtcs`) that is currently active, routed, or has attached planes
///   (reusing `active_or_routed_crtcs_excluding`);
/// - any restored CRTC whose connector is currently routed to a DIFFERENT CRTC in `connectors`,
///   or that currently has a DIFFERENT connector routed to it, or foreign planes attached (preventing cross-CRTC EINVAL on per-output commits).
fn restore_crtcs_to_reset(
    crtcs: &BTreeMap<crtc::Handle, Crtc>,
    connectors: &BTreeMap<connector::Handle, Connector>,
    planes: &BTreeMap<plane::Handle, Plane>,
    restored_assignments: &[(crtc::Handle, connector::Handle)],
    restored_owned_planes: &BTreeMap<crtc::Handle, HashSet<plane::Handle>>,
) -> BTreeSet<crtc::Handle>

// src/udev.rs — add `retry_plugged: bool` to UdevAction::FinalizeOutputRemoval:
FinalizeOutputRemoval {
    drm_id: DrmId,
    drm_crtc_id: u32,
    retry_plugged: bool,
},
```

**Steps:**
1. **Un-gate `PropertyBlobGuard::id`, extract `append_modeset_request`, and replace `Drm::refresh_retained_output` (`src/drm.rs:1052, 4987–5047, 5113–5178`):**
   - Remove `#[cfg(test)]` from `PropertyBlobGuard::id(&self)` (`src/drm.rs:1052`) so Phase B can read each guard's blob id in production builds.
   - Extract `append_modeset_request` from `Drm::modeset_request` (`src/drm.rs:5113–5178`) and have `Drm::modeset_request` construct a `TaggedAtomicModeReq::new()`, call `append_modeset_request(&mut changes, &output.in_use, ...)`, and return `changes`.
   - **Replace** `Drm::refresh_retained_output` (`src/drm.rs:4987–5047`) with `Drm::refresh_retained_output_from_resources(&mut self, drm_crtc_id: u32) -> Result<(), String>` reading from freshly refreshed `self.resources`:
     - Look up `connector_handle`, `retained_mode = output.drm_mode`, `crtc_handle`, `primary_plane_handle`, and `cursor_plane_handle = output.in_use.cursor_plane().map(|p| p.handle)`.
     - Look up `connector = self.resources.connectors.get(&connector_handle)`.
     - `let connected = connector.is_some_and(|c| matches!(c.state, connector::State::Connected) && !c.non_desktop);`
     - `let advertised = connector.is_some_and(|c| c.modes.iter().any(|candidate| same_drm_mode(candidate, &retained_mode)));`
     - Check `Self::retained_assignment_failure(connected, true, advertised)` -> `Err(reason.into())` if `Some`.
     - Look up `crtc = self.resources.crtcs.get(&crtc_handle)` (require `active_prop.is_some()` and `mode_id_prop.is_some()`) and `plane = self.resources.planes.get(&primary_plane_handle)` (require `plane.formats.contains_key(&DrmFourcc::Xrgb8888)`, else return `Err("primary plane no longer supports XRGB8888".into())`).
     - Verify `connector.crtc_id_prop.is_some()`.
     - Update `output.in_use.connector = connector.clone()` (full refresh: `modes`, `preferred_mode`, `edid`, `cta`, `hdr`, `vrr_capable`, `max_bpc`, `mm_width/mm_height`, `model_name`, `manufacturer_id`, `panel_orientation`, `content_type_prop`, `current_crtc`, `link_status`!), update `output.in_use.crtc.{active_prop, mode_id_prop, color, vrr_enabled_prop, current_mode}` from `crtc`, replace `output.in_use.planes[output.in_use.primary_plane_index] = plane.clone()`, and if `cursor_plane_handle` is `Some(ch)` and present in `self.resources.planes`, replace `output.in_use.planes[cursor_idx]` with the cloned refreshed `Plane` (refreshing `fb_id`/`crtc_id`/`formats`/`hotspot_x`/`hotspot_y`/`size_hints`/`in_fence_fd` together).
2. **Atomic multi-CRTC VT restore (`Drm::restore_outputs_in_place`, `src/drm.rs:4521–4544`):**
   - Collect `crtc_ids`: all `self.outputs` where `!output.layout_disabled && !output.unplugged`.
   - If `crtc_ids.is_empty()`, return `Vec::new()`.
   - Refresh `self.resources = match Self::list_resources(&self.fd) { Ok(res) => res, Err(err) => return crtc_ids.into_iter().map(|id| (id, Err(OutputRestoreError::Refresh(err.clone())))).collect() };`.
   - Phase A — Refresh & stage per candidate:
     - Maintain `results: BTreeMap<u32, Result<..., OutputRestoreError>>` and `candidates: Vec<(u32, PropertyBlobGuard)>`.
     - For each `crtc_id` in `crtc_ids`:
       - Call `self.refresh_retained_output_from_resources(crtc_id)`. On `Err(e)` -> insert `Err(OutputRestoreError::Refresh(e))`, continue.
       - Call `self.install_staged_mode(crtc_id)`.
       - Recompute `output.scanout_max_bpc = output.render_buffer().bo.dmabuf().and_then(|d| scanout_max_bpc(&output.in_use, d.format.drm))` **after** `install_staged_mode` (so `scanout_max_bpc` always uses the freshly refreshed connector property handle/bounds, never stale pre-VT-switch handles from `staged_mode`).
       - Verify `OutputMode::from_drm_mode(&output.drm_mode).is_some()`; if `None`, insert `Err(OutputRestoreError::Refresh("unsupported retained DRM mode".into()))` and `continue`.
       - Create `mode_blob_id` via `self.fd.create_property_blob(&Self::modeinfo_from_mode(output.drm_mode))` and extract `Blob(id)`; on any `Err` or non-`Blob`, insert `Err(OutputRestoreError::Refresh(...))` and `continue`.
       - Wrap immediately in `PropertyBlobGuard::new(self.fd.clone(), mode_blob_id)` and push `(crtc_id, guard)` to `candidates`.
   - Phase B — Combined multi-CRTC `TEST_ONLY` with **greedy incremental** fallback (skip Phase B if `candidates.is_empty()`, leaving `passing = Vec::new()`):
     - Helper closure/fn to build `Vec<RestoreModesetTarget<'_>>` for a slice of `(crtc_id, &PropertyBlobGuard)` from `self.outputs`.
     - If `candidates.is_empty()`: `let passing = Vec::new();` (no empty `TEST_ONLY` commit).
     - Else:
       - Compute `candidate_crtcs` = CRTC handles of all `candidates`, and `disabled_crtcs = active_or_routed_crtcs_excluding(&self.resources.crtcs, &self.resources.connectors, &self.resources.planes, &candidate_crtcs)`.
       - Build combined `req = build_multi_crtc_restore_request(&self.resources.crtcs, &self.resources.connectors, &self.resources.planes, &disabled_crtcs, &targets)` and run `self.fd.atomic_commit_tagged(ALLOW_MODESET | TEST_ONLY, req, 0)`.
       - **If combined `TEST_ONLY` succeeds:** `passing = candidates`.
       - **If combined `TEST_ONLY` fails:** run a **greedy incremental** loop so `passing` is always jointly valid (never arming two outputs that each pass alone but exceed shared GPU bandwidth/PLLs together):
         - Start with `let mut passing: Vec<(u32, PropertyBlobGuard)> = Vec::new();`.
         - For each `(crtc_id, guard)` in `candidates`:
           - Build targets for `passing` plus `(crtc_id, &guard)`, compute `keep` = their CRTC handles, `disabled = active_or_routed_crtcs_excluding(..., &keep)`, build `req = build_multi_crtc_restore_request(..., &disabled, &trial_targets)`, and run `TEST_ONLY`.
           - If `Ok(())`: push `(crtc_id, guard)` to `passing`.
           - If `Err(err)`: insert `(crtc_id, Err(OutputRestoreError::Modeset(err.to_string())))` into `results` and drop `guard` leak-free!
   - Phase C — Conflicting/unused CRTC reset before arming deferred per-output commits:
     - Build `passing_assignments`: `(output.in_use.crtc.handle, output.in_use.connector.handler)` for each `(crtc_id, _)` in `&passing`, and `passing_owned_planes`: `(output.in_use.crtc.handle, output.in_use.planes.iter().map(|p| p.handle).collect())` (matching `build_multi_crtc_restore_request` step 3).
     - Compute `reset = restore_crtcs_to_reset(&self.resources.crtcs, &self.resources.connectors, &self.resources.planes, &passing_assignments, &passing_owned_planes)`.
     - If `!reset.is_empty()`: commit `build_crtc_reset_request(&reset, &self.resources.crtcs, &self.resources.connectors, &self.resources.planes)` with `ALLOW_MODESET`. On `Ok(())`, call `mark_crtcs_disabled_in_resources(&mut self.resources.crtcs, &mut self.resources.connectors, &mut self.resources.planes, &reset)`. On `Err`, log warning and continue (never abort). This clears any other VT master's swapped CRTC routing, unused active CRTCs, or foreign overlays so each output's subsequent deferred per-output `PendingModeset` commit in `render_frame` succeeds cleanly, AND keeps `self.resources` in sync so `add_plugged_outputs` does not fire a redundant reset commit!
   - Phase D — Arm passing candidates:
     - For each `(crtc_id, mut guard)` in `passing`:
       - `let mode_blob_id = guard.disarm().expect("mode blob id");`
       - Insert `self.arm_tested_crtc_restore(crtc_id, mode_blob_id)` into `results` (note `arm_tested_crtc_restore` destroys `mode_blob_id` on its own error paths).
   - Return `results.into_iter().collect()`.
   - Remove the now-unused single-CRTC `restore_output` helper (keep `arm_crtc_restore`, `test_crtc_restore`, `arm_tested_crtc_restore` for DPMS power-on & `wlr-output-management` reactivation!).
3. **Non-fatal failed-restore teardown + exact `sync_output_nodes_for_backend` ordering (`src/drm.rs:10984`, `src/udev.rs:136, 225–236, 474–507, 858–880, 1844`):**
   - In `crate::drm::quiesce_output` (`src/drm.rs:10984`): change `state.drm.get_mut(drm_id)` to `let Some(output) = state.drm.try_get_mut(drm_id).and_then(|drm| drm.output_mut(drm_crtc_id)) else { return; };` (matches `remove_drm_backend` and makes headless `udev::tests` safe).
   - Add `retry_plugged: bool` to `UdevAction::FinalizeOutputRemoval { drm_id, drm_crtc_id, retry_plugged }` (`src/udev.rs:136`, update handler at `:225–236` to guard `if retry_plugged { if let Some(devnum) = drm.devnum() { ... } }`, and update existing test at `:1844`).
   - Extract `Udev::teardown_unplugged_crtc(&mut self, drm_id: DrmId, devnum: libc::dev_t, drm_crtc_id: u32, retry_plugged: bool, reason: &str, state: &mut State, dispatcher: &mut Dispatcher)` shared by BOTH `remove_unplugged_outputs` (`retry_plugged: true`) and `restore_ready_drm` (`retry_plugged: false`):
     - Looks up `let output_id = state.output_id_for_drm_crtc(drm_id, drm_crtc_id);`.
     - Logs `info` with `devnum`, `drm_crtc_id`, and `reason`.
     - If `Some(output_id)`: calls `crate::drm::quiesce_output(state, dispatcher, drm_id, output_id)`.
     - Calls `if let Some(drm) = state.drm.try_get_mut(drm_id) { drm.disable_unplugged_output(drm_crtc_id); }`.
     - If `Some(output_id)`: calls `self.unplug_output_node(output_id, devnum, state, dispatcher)` (inserts `devnum` into `self.awaiting_monitor` when the backend has 0 outputs remaining!).
     - Else (orphan CRTC with no `state.outputs` entry): if `state.output_ids_for_backend(BackendOutputRef::new(drm_id)).is_empty()`, inserts `devnum` into `self.awaiting_monitor`.
     - Dispatches `UdevAction::FinalizeOutputRemoval { drm_id, drm_crtc_id, retry_plugged }` (which calls `drop_unplugged_output` once output models stop, freeing the CRTC, buffers, and cursor slots — ZERO zombie `DrmOutput`; with `retry_plugged: false`, failed-restore CRTCs stay cleanly parked in `awaiting_monitor` without immediately re-triggering a failing bring-up loop on the next tick).
   - In `Udev::restore_ready_drm` (`src/udev.rs:858–880`), follow this **exact order** (calling `sync_output_nodes_for_backend` BEFORE `add_plugged_outputs` so `add_output_nodes` does not swallow `changed_outputs` for surviving monitors!):
     1. `let _ = self.remove_unplugged_outputs(drm_id, devnum, false, state, dispatcher);`
     2. `let failed = resume_drm_backend(state, dispatcher, drm_id);`
     3. If `!failed.is_empty()`:
        - For each `crtc_id` in `failed`: call `self.teardown_unplugged_crtc(drm_id, devnum, crtc_id, false, "restore failed; parking for hotplug", state, dispatcher)`.
        - Call `self.publish_outputs_unplugged(state, dispatcher);`.
     4. `crate::wayland_objects::zwp_linux_dmabuf_feedback_v1::refresh_dmabuf_feedback(state, dispatcher);`
     5. If `!state.output_ids_for_backend(BackendOutputRef::new(drm_id)).is_empty()`:
        - `let changed_outputs = sync_output_nodes_for_backend(state, drm_id);`
        - `crate::drm::request_output_color_redraws(state, dispatcher);`
        - For each `output_id` in `changed_outputs`: dispatch `OutputSchedulerAction::ModeUpdated` and `ClientManagerAction::OutputStateChanged { output_id }`.
        - `sync_color_control_globals(state, dispatcher);`
     6. `if state.output_ids_for_backend(BackendOutputRef::new(drm_id)).is_empty() && !self.awaiting_monitor.contains(&devnum) { self.remove_drm_backend(drm_id, state, dispatcher); } else { self.add_plugged_outputs(drm_id, devnum, state, dispatcher); }`
        *(Note: if a monitor failed restore on CRTC 1 and a separate free CRTC 2 exists, `add_plugged_outputs` may intentionally try bringing that connector up fresh on CRTC 2 with its preferred mode; CRTC 1 remains reserved until `FinalizeOutputRemoval { retry_plugged: false }` drops it, so if no free CRTC works it stays cleanly parked in `awaiting_monitor`.)*
     7. `self.confirm_ready_outputs(state, dispatcher); return self.finish_drm_restore(state);`

**Tests:**
- In `src/drm.rs` (`crtc_assignment_tests`):
  - `build_multi_crtc_restore_request_combines_restored_crtcs_and_disables_unused_and_foreign_planes`: verifies one `TaggedAtomicModeReq` contains `ACTIVE=0`/`MODE_ID=0`/connector unroute/plane detach for unused CRTCs, foreign connector unroute (`CRTC_ID = None`) for a foreign connector routed to a restored CRTC, foreign overlay detach on a restored CRTC, and `ACTIVE=1`/`MODE_ID`/`CRTC_ID`/primary plane for two restored CRTCs.
  - `restore_crtcs_to_reset_detects_unused_active_swapped_routing_and_foreign_planes`: verifies (a) clean matching restore returns empty reset set, (b) unused active CRTC is included, (c) swapped connector routing (`X` on CRTC B while retained on CRTC A) includes both conflicting CRTCs, and (d) foreign overlay plane attached to a restored CRTC includes that CRTC.
- In `src/udev.rs` (`tests`):
  - `failed_restore_of_last_output_parks_backend_in_awaiting_monitor_without_session_exit`: calls `udev.teardown_unplugged_crtc(drm_id, devnum, crtc_id, false, "restore failed", &mut state, &mut dispatcher)` + `udev.finish_drm_restore(&state)` when the last output fails restore, asserting `Ok(())` (session stays alive), `udev.awaiting_monitor.contains(&devnum)`, and `UdevAction::FinalizeOutputRemoval { drm_id, drm_crtc_id, retry_plugged: false }` is queued in `dispatcher` (preventing zombie `DrmOutput`).

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- crtc_assignment_tests presentation_timing_tests drm_event_tests udev::tests`

**Commit:** `Restore multiple CRTCs atomically, refresh connector state, and handle failed restores without zombies or exit`
