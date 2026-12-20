# M6b Plan — KMS Color/HDR Property Lifecycle & 10-Bit Scanout Gating

## Summary

This plan implements **Milestone M6b** of `RENDER_REVIEW_DESIGN.md`: fixing HDR infoframe property-blob reuse on payload change (`6-#2`), restoring HDR, `GAMMA_LUT`, `DEGAMMA_LUT`, `CTM`, and VRR on VT resume (`1-#5`, `6-#3`), normalizing SDR/LUT/CTM signalling at startup and resetting them cleanly on exit and best-effort on VT pause (`6-#4`, `8-#12` color resets), gating HDR scanout strictly on ≥10-bit scanout formats with `max bpc` plumbed through staged modesets and rollback (`6-#9`), reallocating staged 10-bit scanout buffers with `TEST_ONLY` validation on runtime SDR→HDR config reload (D16), and falling back cleanly to SDR (including notifying `State` and Wayland color-management clients) whenever runtime KMS commits reject HDR with `EINVAL` (`6-#8`).

## Prerequisites

- Base commit: `render-review` @ `189f7bc` (includes `M1`–`M4a`, `M5a`, `M6a`).
- Dedicated worktree/branch for M6b: `/home/sebastien/travaux/tema/.claude/worktrees/rr-m6b` on branch `rr-m6b` cut from `render-review` (`189f7bc`).

## Read First

- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/RENDER_REVIEW_DESIGN.md` (Goals, Section 6, Decisions D5, D16, Milestone M6b).
- `/home/sebastien/travaux/tema/RENDER_REVIEW/6-color-hdr.md` (`#2`, `#3`, `#4`, `#8`, `#9`).
- `/home/sebastien/travaux/tema/RENDER_REVIEW/1-frame-submission.md` (`#5`).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/drm.rs` (lines 225–260, 405–425, 640–970, 1550–1610, 2140–2165, 2520–2575, 3065–3430, 3595–3775, 3835–4330, 4695–4745, 4995–5530, 6005–6365, 6705–6750, 7735–7765, 8660–9585, 9860–9910, 16518–17255, 18789–18840, 19365–19410, 20215–20246).
- `/home/sebastien/travaux/tema/.claude/worktrees/render-review/src/state.rs` (lines 5623–5715, 5985–6215).

## What It Is, and What It Is Not

**What works when M6b is done:**
- Changing HDR metadata (`max_luminance`, `min_luminance`, `max_fall`) while HDR is active creates a fresh `HDR_OUTPUT_METADATA` property blob for the new 32-byte payload, swaps it on commit success, destroys the old blob, and cleans up the new blob if the commit fails (`6-#2`).
- VT restore (`arm_tested_crtc_restore`) re-arms `programmed_hdr = None`, `committed_vrr_enabled = None`, and `gamma_dirty`/`degamma_dirty`/`ctm_dirty` for every supported CRTC color property so HDR (or SDR `Default`/0), gamma LUTs, `DEGAMMA_LUT = 0`, and CTM (set or cleared) are reliably re-programmed on the first post-resume commit (`1-#5`, `6-#3`).
- SDR outputs on HDR-capable connectors explicitly normalize `Colorspace = Default` and `HDR_OUTPUT_METADATA = Blob(0)` on the first commit (and startup `TEST_ONLY`), and all outputs clear inherited `GAMMA_LUT`/`DEGAMMA_LUT`/`CTM` to `Blob(0)` on startup (`6-#4`).
- `DrmOutput::hdr_update()` gates on `connector.hdr.is_some()` so non-HDR monitors never mark `hdr_dirty = true` or block async flips (`AsyncFlipGate`).
- Exit (`output_disable_request`) resets `Colorspace = Default`, `HDR_OUTPUT_METADATA = 0`, `GAMMA_LUT = 0`, `DEGAMMA_LUT = 0`, `CTM = 0` alongside `VRR_ENABLED = false` and `max bpc = 8` (`6-#4`, `8-#12`).
- VT pause (`best_effort_reset_outputs_for_pause`) resets VRR, LUTs, CTM, HDR, and `max bpc` best-effort using `NONBLOCK | ALLOW_MODESET` when modeset props are present, falling back to `NONBLOCK`-only non-modeset reset (`VRR_ENABLED`, `GAMMA_LUT`, `DEGAMMA_LUT`, `CTM`) if `NONBLOCK | ALLOW_MODESET` fails (except on `EACCES`/`EPERM`), never blocking `DevicePauseQuiesced`, and always resetting local tracking state (`6-#4`, `8-#12`).
- Startup `scanout_attempts` refuses HDR on 8-bit `Xrgb8888`; HDR is only attempted with ≥10-bit `FormatKind::Rgb10` formats (`Xrgb2101010` / `Xbgr2101010`) (`6-#9`).
- `scanout_max_bpc` is included in `modeset_request`, `PreparedOutputMode`, `RetiredOutputMode`, and `committed_scanout_max_bpc`, so `TEST_ONLY` validates `max bpc` and failed modesets restore the prior `scanout_max_bpc` (`6-#9`, D16).
- Runtime SDR→HDR config reload on an 8-bit output allocates staged 10-bit scanout buffers, runs `TEST_ONLY | ALLOW_MODESET` with `max bpc` + `Colorspace = BT2020_RGB` + `HDR_OUTPUT_METADATA`, stages the new 10-bit buffers on success, and rejects cleanly back to SDR without publishing a PQ `ImageDescription` on failure (D16).
- Runtime atomic commits (`submit_render_buffer`) retry without HDR properties on `EINVAL` (isolating `content type` vs HDR vs plane options without collateral disablement of `FB_DAMAGE_CLIPS` or `IN_FENCE_FD`), latch `hdr_kms_rejected = true` and clear `desired_hdr` when HDR is rejected, handle failed staged 10-bit modeset rollback by rejecting HDR if rolled back to 8-bit, and trigger `State::refresh_output_color` + `request_output_color_redraws` so `output.color_description` and Wayland color-management clients revert cleanly to SDR (`6-#8`).

**What is out of scope:**
- Multi-CRTC VT restore, 0-connector startup GPUs, and `link-status == BAD` retrain (M5b).
- Direct scanout caching / fullscreen layering (M4b).
- Animation timing / pointer picking (M7).
- SHM caching / GPU resource pooling (M8a/b).

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| **D5** | Per-format primary-plane modifier lookup (`8-#5`, already landed in M5a) ensures 10-bit scanout allocation succeeds before gating HDR on ≥10-bit in M6b. |
| **D16** | Runtime SDR→HDR reload reallocates staged 10-bit scanout buffers with `TEST_ONLY` validation and falls back cleanly to SDR on `EINVAL` (`6-#8`, `6-#9`). |

## Versions

No new dependencies.

## Phase Dependency Graph

```text
M6b-P1 (src/drm.rs: HeldHdrBlob, DEGAMMA_LUT, SDR normalization, VT restore)
   │
   ▼
M6b-P2 (src/drm.rs: exit & pause color/HDR/max_bpc resets, startup TEST_ONLY normalization)
   │
   ▼
M6b-P3 (src/drm.rs, src/state.rs: >=10-bit HDR gating, staged 10-bit runtime SDR->HDR, EINVAL fallback)
```

All three phases edit `src/drm.rs`, so they run sequentially on branch `rr-m6b`.

---

## Phase M6b-P1 — HDR Infoframe Blob Invalidation, `DEGAMMA_LUT`, SDR Startup Normalization & VT Restore Re-Arming

**Goal:** Fix stale HDR infoframe blob reuse on metadata updates, discover and clear `DEGAMMA_LUT`, normalize SDR signalling on the first commit for HDR-capable connectors without blocking async flips on non-HDR connectors, and re-arm all color/HDR/VRR state on VT restore.

**Edit:**
- `src/drm.rs`

**Contracts:**

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HeldHdrBlob {
    id: u64,
    bytes: [u8; 32],
}

fn reusable_hdr_blob_id(held: Option<HeldHdrBlob>, desired: [u8; 32]) -> Option<u64> {
    held.and_then(|blob| (blob.bytes == desired).then_some(blob.id))
}

#[derive(Clone, Debug, Default)]
struct CrtcColorProperties {
    gamma_lut: Option<control::property::Handle>,
    gamma_lut_size: u32,
    degamma_lut: Option<control::property::Handle>,
    ctm: Option<control::property::Handle>,
}

#[derive(Debug, Default)]
struct OutputColorState {
    gamma_lut: Option<Vec<u16>>,
    ctm: Option<ColorTransformMatrix>,
    gamma_dirty: bool,
    degamma_dirty: bool,
    ctm_dirty: bool,
    gamma_blob_id: Option<u64>,
    ctm_blob_id: Option<u64>,
}

impl OutputColorState {
    fn arm_for_crtc_properties(&mut self, props: &CrtcColorProperties) {
        if props.gamma_lut.is_some() {
            self.gamma_dirty = true;
        }
        if props.degamma_lut.is_some() {
            self.degamma_dirty = true;
        }
        if props.ctm.is_some() {
            self.ctm_dirty = true;
        }
    }

    fn apply_committed_color_blobs(
        &mut self,
        new_gamma_blob: Option<u64>,
        new_ctm_blob: Option<u64>,
        degamma_applied: bool,
    ) -> (Option<u64>, Option<u64>) {
        let old_gamma = if self.gamma_dirty || new_gamma_blob.is_some() {
            self.gamma_dirty = false;
            std::mem::replace(&mut self.gamma_blob_id, new_gamma_blob)
        } else {
            None
        };
        if degamma_applied {
            self.degamma_dirty = false;
        }
        let old_ctm = if self.ctm_dirty || new_ctm_blob.is_some() {
            self.ctm_dirty = false;
            std::mem::replace(&mut self.ctm_blob_id, new_ctm_blob)
        } else {
            None
        };
        (old_gamma, old_ctm)
    }
}

/// `None` when the connector already matches the desired HDR state.
/// When `programmed` is `None` (startup or post-VT-restore), `desired == None` returns
/// `Some(ProgrammedHdr::Off)` so SDR outputs normalize `Colorspace=Default` and `HDR_OUTPUT_METADATA=0`.
fn hdr_property_update(
    programmed: Option<ProgrammedHdr>,
    desired: Option<[u8; 32]>,
) -> Option<ProgrammedHdr> {
    match (programmed, desired) {
        (Some(ProgrammedHdr::Off), None) => None,
        (Some(ProgrammedHdr::On(current)), Some(wanted)) if current == wanted => None,
        (_, Some(wanted)) => Some(ProgrammedHdr::On(wanted)),
        (_, None) => Some(ProgrammedHdr::Off),
    }
}
```

Add `degamma_applied: bool` to `PendingColorBlobs`, add `degamma_dirty: bool` to `AsyncFlipGate` (checked alongside `gamma_dirty || ctm_dirty || hdr_dirty || content_type_dirty` in `async_flip_block_reason`), and add a helper on `DrmOutput`:

```rust
impl DrmOutput {
    fn hdr_update(&self) -> Option<ProgrammedHdr> {
        self.in_use
            .connector
            .hdr
            .as_ref()
            .and_then(|_| hdr_property_update(self.programmed_hdr, self.desired_hdr))
    }
}
```

**Steps:**
1. Replace `DrmOutput.held_hdr_blob: Option<u64>` with `held_hdr_blob: Option<HeldHdrBlob>` and add `HeldHdrBlob` and `reusable_hdr_blob_id`. Update blob cleanup in `Drop for Drm` (`output.held_hdr_blob.map(|b| b.id)`), `drop_unplugged_output` (`output.held_hdr_blob.map(|b| b.id)`), and `init_drm_output` (`held_hdr_blob: hdr_blob.zip(programmed_metadata).map(|(id, bytes)| HeldHdrBlob { id, bytes })`).
2. Update `append_hdr_metadata`:
   - Query `output.hdr_update()` (so connectors without `connector.hdr` return `None` early).
   - For `ProgrammedHdr::On(bytes)`, use `reusable_hdr_blob_id(held, bytes)`: if `Some(id)`, reuse `id`; otherwise create a new property blob with `self.fd.create_property_blob(&bytes)?` and guard it in `pending.new_hdr_blob`.
3. Update `finish_output_color_commit`:
   - Pass `blobs.degamma_applied` into `output.color_state.apply_committed_color_blobs(new_gamma_blob, new_ctm_blob, blobs.degamma_applied)`.
   - On `ProgrammedHdr::Off`, `output.held_hdr_blob.take().map(|blob| blob.id)`.
   - On `ProgrammedHdr::On(bytes)`, when `blobs.new_hdr_blob` disarms to `Some(blob_id)`, replace `output.held_hdr_blob` with `Some(HeldHdrBlob { id: blob_id, bytes })` and return `old.map(|b| b.id)` to be destroyed.
4. Add `degamma_lut: Option<control::property::Handle>` to `CrtcColorProperties` and populate it from `props.get("DEGAMMA_LUT").map(|(_, info)| info.handle())` in `Drm::make_crtc` (and set `degamma_lut: None` in `crtc_assignment_tests::test_crtc` at line `18827`).
5. Add `degamma_dirty: bool` to `OutputColorState`, `arm_for_crtc_properties`, and `degamma_applied: bool` to `PendingColorBlobs`.
   - In `init_drm_output`, initialize `let mut color_state = OutputColorState::default(); color_state.arm_for_crtc_properties(&in_use.crtc.color);` so the first real commit clears any inherited `GAMMA_LUT`, `DEGAMMA_LUT`, or `CTM` left by a previous DRM master.
   - In `append_output_color_changes`, read `degamma_dirty = output.color_state.degamma_dirty`: if `degamma_dirty`, look up `color_props.degamma_lut`; if `Some(property)`, add `(crtc_handle, property, control::property::Value::Blob(0))` and set `pending.degamma_applied = true` (if `None`, leave `degamma_applied = false` without erroring).
6. Update `hdr_property_update` so `(None, None) => Some(ProgrammedHdr::Off)`, and update the stale doc comment on `append_hdr_metadata` (`src/drm.rs:3290–3292`) to state that the first SDR frame normalizes `Colorspace=Default` and `HDR_OUTPUT_METADATA=0` when the connector exposes HDR properties.
   - Update `Drm::hdr_needs_modeset` to `self.output(drm_crtc_id).is_some_and(|output| output.hdr_update().is_some())`.
   - Update `Drm::async_flip_gate` to set `degamma_dirty: output.color_state.degamma_dirty` and `hdr_dirty: output.hdr_update().is_some()` (so connectors without `connector.hdr` NEVER block async flips!).
   - Update `async_flip_block_reason` to include `gate.degamma_dirty` in the `AsyncFlipBlock::Color` check.
7. Update `Drm::arm_tested_crtc_restore` (lines 4111–4116) and `dispatch_gamma_control_failed_if_pending` (line 7749):
   - Extract a small testable helper `fn rearm_output_color_and_vrr_for_restore(programmed_content_type: &mut Option<u64>, programmed_hdr: &mut Option<ProgrammedHdr>, committed_vrr_enabled: &mut Option<bool>, color_state: &mut OutputColorState, color_props: &CrtcColorProperties)` that sets:
     - `*programmed_content_type = None;`
     - `*programmed_hdr = None;`
     - `*committed_vrr_enabled = None;`
     - `color_state.arm_for_crtc_properties(color_props);`
   - Call it inside `arm_tested_crtc_restore`.
   - **Update** `dispatch_gamma_control_failed_if_pending` (`src/drm.rs:7749`) from `output.color_state.gamma_dirty` to `output.color_state.gamma_dirty && output.color_state.gamma_lut.is_some()` so a transient commit error while clearing a previous master's LUT (when no client gamma LUT is set) does not spuriously emit `GammaControlFailed`.
8. Update existing unit tests affected by the contract updates:
   - `presentation_timing_tests::matching_async_gate` (`src/drm.rs:17060`): initialize `degamma_dirty: false`.
   - `presentation_timing_tests::async_flip_allowed_requires_every_gate` (`src/drm.rs:17165`): update `hdr_property_update(None, None)` assertion at line `17188` from `.is_none()` to `assert_eq!(hdr_property_update(None, None), Some(ProgrammedHdr::Off))`; also assert `degamma_dirty = true` yields `Some(AsyncFlipBlock::Color)`.
   - `property_blob_tests::output_color_state_apply_committed_blobs_stores_ctm_even_when_not_dirty` (`src/drm.rs:20231`): pass `false` as the 3rd argument.

**Tests (in `src/drm.rs` `presentation_timing_tests` / `property_blob_tests`):**
- `reusable_hdr_blob_id_matches_only_identical_payload`: returns `Some(id)` when bytes match, `None` when bytes change (`On(old) -> On(new)`) or when `held` is `None`.
- `hdr_property_update_normalizes_unprogrammed_sdr_to_off`: verifies `(None, None) => Some(ProgrammedHdr::Off)`, `(Some(Off), None) => None`, `(None, Some(b)) => Some(On(b))`, `(Some(On(a)), Some(b)) => Some(On(b))` when `a != b`, `(Some(On(a)), Some(a)) => None`.
- `output_color_state_arm_for_crtc_properties_sets_dirty_only_for_present_props`: verifies `gamma_dirty`, `degamma_dirty`, `ctm_dirty` are set iff the corresponding `CrtcColorProperties` handle is `Some`, and cleared by `apply_committed_color_blobs`.
- `rearm_output_color_and_vrr_for_restore_resets_hdr_vrr_content_type_and_color_dirty`: verifies all 4 fields reset/arm on VT restore, preserving existing `gamma_lut` / `ctm` values so the next commit re-programs them (or clears to `Blob(0)` when `None`).
- `async_flip_gate_blocks_when_degamma_dirty`: verifies `AsyncFlipBlock::Color` when `degamma_dirty` is `true`.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema -- presentation_timing_tests property_blob_tests crtc_assignment_tests`

**Commit:** `Fix HDR infoframe blob invalidation, SDR startup normalization, DEGAMMA_LUT, and VT color restore`

---

## Phase M6b-P2 — Exit & Best-Effort Pause Resets and Startup `TEST_ONLY` Normalization

**Goal:** Reset HDR (`Colorspace`, `HDR_OUTPUT_METADATA`), `GAMMA_LUT`, `DEGAMMA_LUT`, and `CTM` alongside `VRR_ENABLED` and `max bpc` on compositor exit (`output_disable_request`) and best-effort on VT pause (`best_effort_reset_outputs_for_pause`), and mirror SDR/LUT/CTM normalization in `program_scanout_buffers` startup `TEST_ONLY`.

**Edit:**
- `src/drm.rs`

**Contracts:**

```rust
fn append_crtc_color_clear_properties(
    changes: &mut TaggedAtomicModeReq,
    crtc: crtc::Handle,
    color: &CrtcColorProperties,
) -> bool {
    let mut added = false;
    if let Some(gamma_lut) = color.gamma_lut {
        changes.add_property(crtc, gamma_lut, control::property::Value::Blob(0));
        added = true;
    }
    if let Some(degamma_lut) = color.degamma_lut {
        changes.add_property(crtc, degamma_lut, control::property::Value::Blob(0));
        added = true;
    }
    if let Some(ctm) = color.ctm {
        changes.add_property(crtc, ctm, control::property::Value::Blob(0));
        added = true;
    }
    added
}

fn append_connector_hdr_off_properties(
    changes: &mut TaggedAtomicModeReq,
    connector: connector::Handle,
    hdr: Option<ConnectorHdrProperties>,
) -> bool {
    let Some(hdr) = hdr else {
        return false;
    };
    changes.add_property(
        connector,
        hdr.colorspace,
        control::property::Value::Unknown(hdr.default_colorspace),
    );
    changes.add_property(connector, hdr.metadata, control::property::Value::Blob(0));
    true
}

#[derive(Debug)]
struct PauseResetPlan {
    /// Full reset including modeset-capable props (`Colorspace`, `HDR_OUTPUT_METADATA`, `max bpc`).
    full: TaggedAtomicModeReq,
    full_flags: control::AtomicCommitFlags,
    /// Optional non-modeset fallback (`VRR_ENABLED`, `GAMMA_LUT`, `DEGAMMA_LUT`, `CTM`) used only
    /// if `full` needed `ALLOW_MODESET` and failed with a non-permission error.
    nonmodeset_fallback: Option<TaggedAtomicModeReq>,
}

fn output_pause_reset_plan(in_use: &ConnectorInUse) -> Option<PauseResetPlan>
```

**Steps:**
1. Add `append_crtc_color_clear_properties` and `append_connector_hdr_off_properties`.
2. Update `output_disable_request(in_use: &ConnectorInUse)` and `deactivate_output_crtc` (`src/drm.rs:3755`):
   - In `output_disable_request`: call `append_crtc_color_clear_properties(&mut changes, in_use.crtc.handle, &in_use.crtc.color)` and `append_connector_hdr_off_properties(&mut changes, in_use.connector.handler, in_use.connector.hdr)`. Keep existing `ACTIVE = 0`, `MODE_ID = Blob(0)`, `VRR_ENABLED = false`, `connector.CRTC_ID = None`, `max bpc = 8.clamp(min, max)`, and plane detachments.
   - In `deactivate_output_crtc` (`src/drm.rs:3755`): alongside `output.committed_vrr_enabled = None;`, also set `output.programmed_hdr = None;` and `output.color_state.arm_for_crtc_properties(&output.in_use.crtc.color);` so local tracking stays consistent with the reset sent by `disable_output`.
3. Replace `output_pause_vrr_reset_request` with `output_pause_reset_plan(in_use: &ConnectorInUse) -> Option<PauseResetPlan>`:
   - Build `nonmodeset` request: adds `VRR_ENABLED = false` (if present) and calls `append_crtc_color_clear_properties`. Track `has_nonmodeset: bool`.
   - Build `full` request: starts with the same non-modeset properties, then calls `append_connector_hdr_off_properties` and adds `max bpc = 8u64.clamp(max_bpc.min, max_bpc.max)` (if `max_bpc.min <= max_bpc.max`). Track `has_modeset: bool`.
   - If `!has_nonmodeset && !has_modeset`, return `None`.
   - `full_flags`: if `has_modeset`, `AtomicCommitFlags::NONBLOCK | AtomicCommitFlags::ALLOW_MODESET`, else `AtomicCommitFlags::NONBLOCK`.
   - `nonmodeset_fallback`: if `has_modeset && has_nonmodeset`, `Some(nonmodeset)`, else `None`.
4. Update `Drm::best_effort_reset_outputs_for_pause(&mut self)`:
   - For every output in `self.outputs.values_mut()`:
     - Always reset local tracking regardless of commit result or power state:
       - `output.committed_vrr_enabled = None;`
       - `output.programmed_hdr = None;`
       - `output.color_state.arm_for_crtc_properties(&output.in_use.crtc.color);`
     - Skip kernel commit if `output.unplugged || output.layout_disabled || !output.crtc_powered`.
     - If `let Some(plan) = output_pause_reset_plan(&output.in_use)`:
       - Attempt `self.fd.atomic_commit_tagged(plan.full_flags, plan.full, 0)`.
       - If `Err(err)`:
         - Log at `debug` with connector name and error.
         - Check `let permission_denied = matches!(err.raw_os_error(), Some(libc::EACCES | libc::EPERM));`
         - If `!permission_denied`, and `let Some(fallback) = plan.nonmodeset_fallback`, attempt `self.fd.atomic_commit_tagged(AtomicCommitFlags::NONBLOCK, fallback, 0)` and log any error at `debug`.
       - Never return an error, never block on a synchronous modeset, and never block `DevicePauseQuiesced`.
5. Update `Drm::program_scanout_buffers` and `ProgrammedScanout` (startup `TEST_ONLY` with `EINVAL` fallback for SDR HDR-off normalization):
   - Add `hdr_off_rejected: bool` to `ProgrammedScanout` (`src/drm.rs:5958`).
   - Extract a small request builder closure/helper inside `program_scanout_buffers(include_hdr_off: bool) -> TaggedAtomicModeReq` that builds the primary plane, optional `mode_blob_id`, `max_bpc`, `VRR_ENABLED = false`, `append_crtc_color_clear_properties`, and either `hdr_metadata` (`BT2020_RGB` + `hdr_blob`) when `Some` OR `append_connector_hdr_off_properties` when `None && include_hdr_off`.
   - Run `TEST_ONLY | ALLOW_MODESET` with `include_hdr_off = true`.
   - If `Err(error)` AND `hdr_metadata.is_none()` AND `in_use.connector.hdr.is_some()` AND `error.raw_os_error() == Some(libc::EINVAL)`:
     - Retry `TEST_ONLY | ALLOW_MODESET` once with `include_hdr_off = false`.
     - If that retry succeeds, log a warning and return `Ok(ProgrammedScanout { buffers, geometry, max_bpc, hdr_blob: None, hdr_off_rejected: true })`.
   - In `init_drm_output`: destructure `hdr_off_rejected` from `ProgrammedScanout`, set `programmed_hdr: if hdr_off_rejected { Some(ProgrammedHdr::Off) } else { None }`, and `hdr_kms_rejected: (metadata.is_some() && programmed_metadata.is_none()) || hdr_off_rejected`.
6. Update `crtc_assignment_tests` (`src/drm.rs:18800, 19366–19409`):
   - Replace `output_pause_vrr_reset_request` import with `output_pause_reset_plan` and import `ConnectorHdrProperties`.
   - Update `output_disable_request_resets_vrr_and_max_bpc` and replace `output_pause_vrr_reset_request_emits_vrr_false_only_when_prop_present` with tests covering the expanded reset helpers.

**Tests (in `src/drm.rs` `crtc_assignment_tests`):**
- `output_disable_request_resets_vrr_max_bpc_hdr_and_crtc_color_props`: verifies `VRR_ENABLED = 0`, `max bpc = 8` (and clamped `min`), `Colorspace = default_colorspace`, `HDR_OUTPUT_METADATA = 0`, `GAMMA_LUT = 0`, `DEGAMMA_LUT = 0`, `CTM = 0` are all emitted when properties are present, and omitted when absent.
- `output_pause_reset_plan_builds_nonmodeset_and_modeset_plans`:
  - Returns `None` when no resettable properties exist.
  - Returns `NONBLOCK` only and `nonmodeset_fallback == None` when only `VRR_ENABLED`/`GAMMA_LUT`/`DEGAMMA_LUT`/`CTM` exist.
  - Returns `NONBLOCK | ALLOW_MODESET` and `nonmodeset_fallback == Some(...)` (containing only VRR + LUT/CTM, not `Colorspace`/`HDR_OUTPUT_METADATA`/`max bpc`) when both modeset and non-modeset properties exist.
  - Returns `NONBLOCK | ALLOW_MODESET` and `nonmodeset_fallback == None` when only HDR/`max bpc` exist.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema -- crtc_assignment_tests presentation_timing_tests`

**Commit:** `Reset HDR, LUT, and CTM properties on exit, pause, and startup normalization`

---

## Phase M6b-P3 — ≥10-Bit HDR Gating, Runtime Staged 10-Bit SDR→HDR Reallocation & Runtime `EINVAL` Fallback

**Goal:** Enforce ≥10-bit scanout formats for HDR at startup and runtime, plumb `scanout_max_bpc` through `modeset_request`/`PreparedOutputMode`/`RetiredOutputMode`, reallocate staged 10-bit scanout buffers with `TEST_ONLY` validation on runtime SDR→HDR config reload, and fall back cleanly to SDR (updating `State` and notifying Wayland clients) on runtime `EINVAL` or failed modeset rollback.

**Edit:**
- `src/drm.rs`
- `src/state.rs`

**Contracts:**

```rust
// In src/drm.rs:

pub(crate) fn is_ten_bit_scanout_fourcc(fourcc: DrmFourcc) -> bool {
    output_format(fourcc).is_some_and(|format| format.kind == FormatKind::Rgb10)
}

/// Startup tries the preferred format with HDR metadata only when `fourcc` is >=10-bit.
/// A failed 10-bit HDR attempt retries the same 10-bit format without metadata, then `XRGB8888`
/// without metadata. An 8-bit format never attempts HDR.
pub(crate) fn scanout_attempts(fourcc: DrmFourcc, hdr: bool) -> Vec<(DrmFourcc, bool)> {
    let allow_hdr = hdr && is_ten_bit_scanout_fourcc(fourcc);
    let mut attempts = vec![(fourcc, allow_hdr)];
    if allow_hdr {
        attempts.push((fourcc, false));
    }
    if fourcc != DrmFourcc::Xrgb8888 {
        attempts.push((DrmFourcc::Xrgb8888, false));
    }
    attempts.dedup();
    attempts
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HdrSetOutcome {
    /// Queued HDR state did not change.
    Unchanged,
    /// Queued HDR state changed (and any needed 10-bit scanout reallocation passed TEST_ONLY and was staged).
    Accepted,
    /// Transient permission failure (`EACCES`/`EPERM`, e.g. VT paused): stay SDR for now without
    /// latching `hdr_kms_rejected` so VT resume can re-probe cleanly.
    Deferred,
    /// HDR could not be enabled (no >=10-bit format, missing connector HDR props, allocation failed, or TEST_ONLY rejected).
    /// `hdr_kms_rejected` is now latched true and `desired_hdr` is `None`.
    Rejected,
}

#[derive(Debug)]
enum PrepareModeError {
    PermissionDenied(String),
    Other(String),
}

impl PrepareModeError {
    fn from_io(context: impl std::fmt::Display, error: std::io::Error) -> Self {
        let message = format!("{context}: {error}");
        if matches!(error.raw_os_error(), Some(libc::EACCES | libc::EPERM)) {
            Self::PermissionDenied(message)
        } else {
            Self::Other(message)
        }
    }

    fn into_string(self) -> String {
        match self {
            Self::PermissionDenied(msg) | Self::Other(msg) => msg,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RenderCommitAttempt {
    damage_clips: bool,
    in_fence: bool,
    content_type: bool,
    hdr: bool,
}

#[derive(Default, Debug, Clone, Copy)]
struct OptionalColorEinval {
    /// `(damage_clips, in_fence)` pairs where EINVAL occurred for each `(content_type, hdr)` combo.
    ct_with_hdr: Option<(bool, bool)>,
    ct_without_hdr: Option<(bool, bool)>,
    hdr_with_ct: Option<(bool, bool)>,
    hdr_without_ct: Option<(bool, bool)>,
}

impl OptionalColorEinval {
    fn record(
        &mut self,
        attempt: RenderCommitAttempt,
        content_type_written: bool,
        hdr_written: bool,
    ) {
        let plane = (attempt.damage_clips, attempt.in_fence);
        if content_type_written {
            if hdr_written {
                self.ct_with_hdr = Some(plane);
            } else {
                self.ct_without_hdr = Some(plane);
            }
        }
        if hdr_written {
            if content_type_written {
                self.hdr_with_ct = Some(plane);
            } else {
                self.hdr_without_ct = Some(plane);
            }
        }
    }

    fn content_type_rejected(self, attempt: RenderCommitAttempt) -> bool {
        if attempt.content_type {
            return false;
        }
        let plane = (attempt.damage_clips, attempt.in_fence);
        if attempt.hdr {
            self.ct_with_hdr == Some(plane)
        } else {
            self.ct_without_hdr == Some(plane)
        }
    }

    fn hdr_rejected(self, attempt: RenderCommitAttempt) -> bool {
        if attempt.hdr {
            return false;
        }
        let plane = (attempt.damage_clips, attempt.in_fence);
        if attempt.content_type {
            self.hdr_with_ct == Some(plane)
        } else {
            self.hdr_without_ct == Some(plane)
        }
    }
}

fn render_commit_attempts(
    want_damage_clips: bool,
    want_in_fence: bool,
    writes_content_type: bool,
    writes_hdr: bool,
) -> Vec<RenderCommitAttempt> {
    optional_plane_attempts(want_damage_clips, want_in_fence)
        .into_iter()
        .flat_map(|(damage_clips, in_fence)| {
            let combos: Vec<(bool, bool)> = match (writes_content_type, writes_hdr) {
                (false, false) => vec![(false, false)],
                (true, false) => vec![(true, false), (false, false)],
                (false, true) => vec![(false, true), (false, false)],
                (true, true) => vec![(true, true), (false, true), (true, false), (false, false)],
            };
            combos.into_iter().map(move |(content_type, hdr)| RenderCommitAttempt {
                damage_clips,
                in_fence,
                content_type,
                hdr,
            })
        })
        .collect()
}
```

Add `scanout_max_bpc: Option<ScanoutMaxBpc>` to `PreparedOutputMode` and `RetiredOutputMode`, add `committed_scanout_max_bpc: Option<ScanoutMaxBpc>` to `DrmOutput` (initialized to `max_bpc` in `init_drm_output`, updated on commit success in `submit_render_buffer` alongside `committed_drm_mode`), and add `hdr_rejected: bool` to `SubmittedFrameRegistration` (`false` in async and direct-scanout paths; `true` when `submit_render_buffer` fell back from a rejected `ProgrammedHdr::On(_)`).

**Steps:**
1. **≥10-bit startup gating (`6-#9`):**
   - Add `is_ten_bit_scanout_fourcc` and update `scanout_attempts` per the contract above.
   - Update `format_table_tests::hdr_scanout_falls_back_without_repeating_an_eight_bit_request`: `scanout_attempts(DrmFourcc::Xrgb8888, true)` must now equal `vec![(DrmFourcc::Xrgb8888, false)]` (and add assertion for `Xbgr2101010`).
2. **`scanout_max_bpc` plumbing through `modeset_request`, `PreparedOutputMode`, `RetiredOutputMode`, and rollback:**
   - Update `Drm::modeset_request` signature to accept `max_bpc: Option<ScanoutMaxBpc>` (in addition to `output`, `mode_blob_id`, `fb`, `(width, height)`), and when `Some(setting)` add `(setting.connector, setting.property, Value::UnsignedRange(setting.bits))`.
   - In `Drm::test_crtc_restore`, pass `output.scanout_max_bpc` to `Self::modeset_request`.
   - Add `scanout_max_bpc: Option<ScanoutMaxBpc>` to `PreparedOutputMode` and `RetiredOutputMode`, and `committed_scanout_max_bpc: Option<ScanoutMaxBpc>` to `DrmOutput` (initialized from `max_bpc` in `init_drm_output`).
   - Extract a shared private helper `Drm::prepare_output_mode_with_fourcc(&mut self, drm_crtc_id: u32, mode: control::Mode, fourcc: DrmFourcc, hdr_test_metadata: Option<&[u8; 32]>) -> Result<PreparedOutputMode, PrepareModeError>`:
     - Check `self.outputs.get(&drm_crtc_id)` upfront; if missing return `Err(PrepareModeError::Other("missing DRM output".into()))`. If `hdr_test_metadata.is_some()` and `output.in_use.connector.hdr.is_none()`, return `Err(PrepareModeError::Other("connector is missing Colorspace or HDR_OUTPUT_METADATA".into()))` **before** touching `tested_mode` or allocating buffers/blobs.
     - Only call `output.tested_mode.take()` when `hdr_test_metadata.is_none()` (so a failed HDR `TEST_ONLY` never evicts a valid cached `tested_mode`). Reuse `cached` only when `same_drm_mode(&cached.drm_mode, &mode)` AND `cached.buffers[0].bo.dmabuf().map(|d| d.format.drm) == Some(fourcc)`.
     - Allocate 2 `RenderBuffer`s at `mode` + `fourcc` (or reuse `cached.buffers`), create `mode_blob_id` (or reuse `cached.mode_blob_id`), and immediately wrap `mode_blob_id` in `let mut mode_blob_guard = PropertyBlobGuard::new(self.fd.clone(), mode_blob_id);` so ANY early error return destroys the blob leak-free.
     - Compute `max_bpc = scanout_max_bpc(&output.in_use, fourcc)` and build `changes = Self::modeset_request(output, mode_blob_id, buffers[0].drm_fb.id(), (width, height), max_bpc)`.
     - If `let Some(bytes) = hdr_test_metadata`: create a temporary `PropertyBlobGuard` for `bytes` (borrowing `self.fd`, disjoint from `self.outputs.get(&drm_crtc_id)`) and add `Colorspace = Unknown(hdr_props.bt2020_rgb)` and `HDR_OUTPUT_METADATA = Blob(hdr_blob_id)`.
     - Run `TEST_ONLY | ALLOW_MODESET`. Map every `std::io::Error` in `prepare_output_mode_with_fourcc` (`make_render_buffer`, `create_property_blob`, and `atomic_commit_tagged`) via `PrepareModeError::from_io(...)` so any `EACCES`/`EPERM` (e.g. during master revocation) returns `PrepareModeError::PermissionDenied` instead of latching `hdr_kms_rejected` (guards automatically destroy `mode_blob_id` and temp HDR blob, and `buffers` drop cleanly). On success: disarm `mode_blob_guard` (`mode_blob_guard.disarm().expect("mode blob id")`), let the temp HDR blob guard drop cleanly, and return `Ok(PreparedOutputMode { drm_mode: mode, configured_mode, buffers, mode_blob_id, geometry, scanout_max_bpc: max_bpc })`.
   - Update `Drm::prepare_output_mode` to select `fourcc` from `output.staged_mode.as_ref().map(|m| &m.buffers[0]).unwrap_or_else(|| output.render_buffer())` (so a concurrent mode change while a 10-bit HDR modeset is staged stays 10-bit) and delegate to `self.prepare_output_mode_with_fourcc(drm_crtc_id, mode, fourcc, None).map_err(PrepareModeError::into_string)`.
   - In `Drm::install_staged_mode`:
     - Save `committed_scanout_max_bpc` into `RetiredOutputMode { ..., scanout_max_bpc: committed_scanout_max_bpc }`.
     - Set `output.scanout_max_bpc = staged.scanout_max_bpc`.
   - In `Drm::submit_render_buffer` (on modeset commit success):
     - Set `output.committed_scanout_max_bpc = output.scanout_max_bpc;`.
   - In `Drm::rollback_failed_modeset`:
     - Restore `output.scanout_max_bpc = retired.scanout_max_bpc;`.
     - Return `let rolled_back_to_eight_bit_with_hdr = output.desired_hdr.is_some() && !output.render_buffer().bo.dmabuf().is_some_and(|d| is_ten_bit_scanout_fourcc(d.format.drm));` from the mutable-borrow block, and after dropping `failed_buffers`/`pending_blob` call `if rolled_back_to_eight_bit_with_hdr { self.note_hdr_rejected(drm_crtc_id, "failed 10-bit HDR modeset rolled back to 8-bit"); }`.
3. **Runtime SDR→HDR staged 10-bit reallocation & `TEST_ONLY` (`6-#8`, `6-#9`, D16):**
   - Update stale doc comments on `DrmOutput.hdr_kms_rejected` (`src/drm.rs:720`) and `Drm::hdr_kms_available` (`src/drm.rs:3147`) to note that both startup and runtime KMS rejections latch this flag (until cleared on switch back to SDR).
   - Add `Drm::clear_hdr_kms_rejected(&mut self, drm_crtc_id: u32)` (clears `output.hdr_kms_rejected = false`).
   - Add `Drm::note_hdr_rejected(&mut self, drm_crtc_id: u32, log_reason: &str)` that sets `output.hdr_kms_rejected = true`, `output.desired_hdr = None`, destroys `output.held_hdr_blob.take().map(|b| b.id)` after dropping the borrow on `self.outputs`, and logs a warning (once per rejection).
   - Update `Drm::set_output_hdr(&mut self, drm_crtc_id: u32, metadata: Option<[u8; 32]>, session_active: bool) -> HdrSetOutcome`:
     - Check in exact order:
       1. Missing output -> `HdrSetOutcome::Unchanged`.
       2. `output.desired_hdr == metadata` -> `HdrSetOutcome::Unchanged` (so unrelated config reloads while VT-paused do nothing to already-HDR outputs).
       3. `metadata.is_none()` -> `output.desired_hdr = None;` return `HdrSetOutcome::Accepted` (leaving HDR requires no KMS probe).
       4. `!session_active` -> return `HdrSetOutcome::Deferred` (do not probe KMS or latch `hdr_kms_rejected` while paused; `resume_drm_backend` re-probes on VT resume).
     - Otherwise `metadata == Some(bytes)` and `session_active == true`:
       - Borrow `self.outputs.get(&drm_crtc_id)` (disjoint from `self.fd` and `self.renderer`) and extract: `hdr_props`, `drm_mode = output.drm_mode`, `already_ten_bit` (checking `output.staged_mode.as_ref().map(|m| &m.buffers[0]).unwrap_or_else(|| output.render_buffer()).bo.dmabuf().is_some_and(|d| is_ten_bit_scanout_fourcc(d.format.drm))`).
       - If `hdr_props.is_none()`, call `self.note_hdr_rejected(drm_crtc_id, "connector is missing Colorspace or HDR_OUTPUT_METADATA")` and return `HdrSetOutcome::Rejected`.
       - **If `already_ten_bit`:**
         - Build a **complete** modeset request via `Self::modeset_request(output, mode_blob_id, fb, mode_size, max_bpc)` + HDR props (`Colorspace = Unknown(hdr_props.bt2020_rgb)`, `HDR_OUTPUT_METADATA = Blob(hdr_blob_id)`):
           - `fb`, `mode_size`, `max_bpc`, and existing `mode_blob_id`: if `let Some(staged) = output.staged_mode.as_ref()`, use `(staged.buffers[0].drm_fb.id(), staged.drm_mode.size(), staged.scanout_max_bpc, Some(staged.mode_blob_id))`; else use `(output.render_buffer().drm_fb.id(), output.drm_mode.size(), output.scanout_max_bpc, output.pending_modeset.and_then(|p| p.crtc).map(|c| c.mode_blob_id).or(output.in_use.crtc.owned_mode_blob_id))`.
           - If no existing `mode_blob_id` is `Some`, create a temporary `PropertyBlobGuard` from `Self::modeinfo_from_mode(drm_mode)` (keeping the guard alive across `TEST_ONLY`). If `create_property_blob` fails: map `EACCES | EPERM` to `HdrSetOutcome::Deferred` (log at `debug`), otherwise call `self.note_hdr_rejected(...)` and return `HdrSetOutcome::Rejected`.
           - Create a temporary `PropertyBlobGuard` for `bytes` (using `self.fd`, disjoint from `self.outputs.get(&drm_crtc_id)`). If `create_property_blob` fails: map `EACCES | EPERM` to `HdrSetOutcome::Deferred` (log at `debug`), otherwise call `self.note_hdr_rejected(...)` and return `HdrSetOutcome::Rejected` (any temp mode blob guard drops cleanly).
         - Run `self.fd.atomic_commit_tagged(ALLOW_MODESET | TEST_ONLY, changes, 0)`:
           - `Ok(())` -> `self.outputs.get_mut(&drm_crtc_id).unwrap().desired_hdr = Some(bytes);` return `HdrSetOutcome::Accepted`.
           - `Err(err)` if `matches!(err.raw_os_error(), Some(libc::EACCES | libc::EPERM))` -> log at `debug`, return `HdrSetOutcome::Deferred` (do NOT latch `hdr_kms_rejected`!).
           - `Err(err)` -> call `self.note_hdr_rejected(drm_crtc_id, &format!("TEST_ONLY rejected HDR: {err}"))`, return `HdrSetOutcome::Rejected`.
       - **If `!already_ten_bit` (8-bit → 10-bit runtime SDR→HDR reallocation, D16):**
         - Borrow `let output = self.outputs.get(&drm_crtc_id).unwrap();` (disjoint from `self.renderer.as_ref()`) and compute `ten_bit_allowed = output.in_use.connector.max_bpc.is_none_or(|r| r.includes(10))` and `fourcc = preferred_scanout_fourcc(ten_bit_allowed, |fourcc| renderer_render_modifiers(self.renderer.as_ref(), fourcc).zip(output.in_use.primary_plane_modifiers(fourcc)).is_some_and(|(rm, pm)| !intersect_scanout_modifiers(rm, pm).is_empty()))`.
         - Drop the borrow on `output`; if `!is_ten_bit_scanout_fourcc(fourcc)` -> call `self.note_hdr_rejected(drm_crtc_id, "no 10-bit scanout format available")`, return `HdrSetOutcome::Rejected`.
         - Call `self.prepare_output_mode_with_fourcc(drm_crtc_id, drm_mode, fourcc, Some(&bytes))`:
           - `Err(PrepareModeError::PermissionDenied(err))` -> log at `debug`, return `HdrSetOutcome::Deferred`.
           - `Err(PrepareModeError::Other(err))` -> call `self.note_hdr_rejected(drm_crtc_id, &err)`, return `HdrSetOutcome::Rejected`.
           - `Ok(prepared)` -> `self.stage_output_mode(drm_crtc_id, prepared);`, `self.outputs.get_mut(&drm_crtc_id).unwrap().desired_hdr = Some(bytes);`, return `HdrSetOutcome::Accepted`.
4. **Runtime `EINVAL` HDR fallback in `submit_render_buffer` (`6-#8`):**
   - Update `Drm::append_output_color_changes` to take `include_hdr: bool, include_content_type: bool, now: Instant`. Only call `self.append_hdr_metadata(...)` when `include_hdr` is `true`.
   - Update `submit_direct_scanout` to pass `include_hdr: true, include_content_type: true`, use `color_blobs.hdr_applied.is_some()` in `scanout_flags` (instead of `self.hdr_needs_modeset`), and set `hdr_rejected: false` on both `SubmittedFrameRegistration` returns.
   - Update `submit_render_buffer`:
     - Compute `let pending_hdr_update = self.output(drm_crtc_id).and_then(|output| output.hdr_update());` and `let writes_hdr = pending_hdr_update.is_some();`.
     - Replace `content_type_einval` with `let mut color_einval = OptionalColorEinval::default();`.
     - Iterate `for attempt in render_commit_attempts(want_damage_clips, want_in_fence, writes_content_type, writes_hdr)`:
       - Use `attempt.damage_clips`, `attempt.in_fence`, `attempt.content_type`, `attempt.hdr`.
       - Pass `attempt.hdr` and `attempt.content_type` into `append_output_color_changes`.
       - Compute `commit_flags = render_buffer_commit_flags(pending_modeset.is_some() || color_blobs.hdr_applied.is_some() || color_blobs.content_type_applied.is_some());`.
       - On `Ok(())`:
         - `let content_type_landed = color_einval.content_type_rejected(attempt);`
         - `let hdr_landed = color_einval.hdr_rejected(attempt);`
         - Call `self.finish_output_color_commit(drm_crtc_id, color_blobs);`.
         - If `einval_counts_as_content_type_rejection(content_type_landed, commit_flags)` -> `self.note_content_type_rejected(drm_crtc_id);`.
         - `let mut hdr_rejected = false;`
         - If `hdr_landed`:
           - Match `pending_hdr_update`:
             - `Some(ProgrammedHdr::On(_))` -> `self.note_hdr_rejected(drm_crtc_id, "atomic commit rejected HDR properties with EINVAL"); hdr_rejected = true;`
             - `Some(ProgrammedHdr::Off)` -> set `output.programmed_hdr = Some(ProgrammedHdr::Off); output.hdr_kms_rejected = true;` and destroy `output.held_hdr_blob.take().map(|b| b.id)` after dropping the mutable borrow on `self.outputs` (stops retrying SDR normalization on drivers that reject `Colorspace=Default` / `Blob(0)` and releases any stale blob immediately).
             - `None` -> {}
         - Include `hdr_rejected` in `SubmittedFrameRegistration` (and `hdr_rejected: false` in the async-flip return).
       - On `Err(error)`:
         - `let content_type_written = color_blobs.content_type_applied.is_some();`
         - `let hdr_written = color_blobs.hdr_applied.is_some();`
         - `drop(color_blobs); drop(damage_blob_guard);`
         - `let einval = error.raw_os_error() == Some(libc::EINVAL);`
         - If `einval`: `color_einval.record(attempt, content_type_written, hdr_written);`
         - `let retryable = einval && (content_type_written || hdr_written || (want_damage_clips && attempt.damage_clips) || (want_in_fence && attempt.in_fence));`
         - If `retryable`, log warning (including `hdr_written`) and `continue`.
   - Remove now-unused `Drm::hdr_needs_modeset` and `content_type_was_rejected` (replaced by `color_blobs.hdr_applied.is_some()` and `OptionalColorEinval::content_type_rejected`), keeping `einval_counts_as_content_type_rejection`.
   - In `presentation_timing_tests` (`src/drm.rs:16524, 17117–17153`): remove `content_type_was_rejected` from `use super::{ ... }`, import `OptionalColorEinval` and `RenderCommitAttempt`, and replace `each_attempt_is_retried_once_without_the_content_type`, `only_the_retry_without_it_proves_a_rejection`, and `a_retry_with_other_plane_options_is_not_a_rejection` with the new tests listed below.
5. **Reverting `State` color description after runtime HDR rejection, modeset rollback, or VT-paused config reload (`src/drm.rs` + `src/state.rs`):**
   - In `DrmOutputModel::render_frame`:
     - Change `let rolled_back = { ... };` (`src/drm.rs:8667`) to `let (rolled_back, hdr_rejected) = { ... };`.
     - Update ALL 6 block return values:
       - Idle branch (`src/drm.rs:8987`): change `false` to `(false, false)`.
       - Both `Ok(registration)` branches (`src/drm.rs:9320` software-cursor fallback and `src/drm.rs:9564` primary): return `(false, registration.hdr_rejected)`.
       - All 3 `Err` branches (`src/drm.rs:9392`, `9456`, `9513`): return `(rolled_back, false)`.
     - Right after `if rolled_back { ... }` (`src/drm.rs:9569`), add:
       ```rust
       if rolled_back || hdr_rejected {
           state.refresh_output_color(self.output_id);
           request_output_color_redraws(state, dispatcher);
       }
       ```
   - In `resume_drm_backend` (`src/drm.rs:9864–9899`):
     - Collect `restored_outputs: Vec<OutputId>` for each `Ok(...)` restored output.
     - After the loop, for each `output_id` in `restored_outputs`, call `state.refresh_output_color(output_id);` so any HDR config reload that was deferred while VT-paused is probed and applied now that DRM master is restored.
     - Dispatch `ClientManagerAction::OutputColorDescriptionChanged { output_id }` for each `output_id` in `state.take_output_description_changes()`, and drain `let _ = state.take_output_color_redraws();` (do NOT call `request_outputs` here because `confirm_ready_outputs` schedules the restored outputs immediately after `resume_drm_backend`).
   - In `State::refresh_output_color` (`src/state.rs:5638–5704`):
     - If `setting.mode != crate::config::OutputColorMode::Hdr`:
       - Clear `self.hdr_rejected_logged.remove(&name);` and if `let Some(drm) = self.drm.try_get_mut(drm_id) { drm.clear_hdr_kms_rejected(crtc_id); }` so switching back to SDR and later retrying HDR (e.g. after a mode change) is permitted without ever looping while `mode == Hdr`.
     - After computing `hdr` and `metadata`:
       ```rust
       let session_active = self.session_active;
       let outcome = self
           .drm
           .try_get_mut(drm_id)
           .map_or(crate::drm::HdrSetOutcome::Unchanged, |drm| {
               drm.set_output_hdr(crtc_id, metadata, session_active)
           });
       if outcome == crate::drm::HdrSetOutcome::Deferred {
           // Leave `output.color_description` unchanged (matching `drm.desired_hdr`) until
           // VT resume re-runs `refresh_output_color`.
           return false;
       }
       let effective_hdr = match outcome {
           crate::drm::HdrSetOutcome::Rejected => None,
           crate::drm::HdrSetOutcome::Accepted
           | crate::drm::HdrSetOutcome::Unchanged
           | crate::drm::HdrSetOutcome::Deferred => hdr,
       };
       let kms_changed = outcome == crate::drm::HdrSetOutcome::Accepted;
       ```
     - If `outcome == crate::drm::HdrSetOutcome::Rejected && self.hdr_rejected_logged.insert(name.clone())`:
       - `log::warn!("output {name}: HDR modeset was rejected; staying in SDR");`
     - Pass `effective_hdr.as_ref()` into `output_image_description(&self.color_manager, setting, edid, effective_hdr.as_ref())`.
     - Note: when `self.drm.try_get_mut(drm_id)` is `None` (headless unit tests), `outcome` is `HdrSetOutcome::Unchanged` and `effective_hdr == hdr`, preserving all existing headless `state.rs` HDR tests.

**Tests:**
- In `src/drm.rs`:
  - `format_table_tests::hdr_scanout_falls_back_without_repeating_an_eight_bit_request`: asserts `scanout_attempts(Xrgb8888, true) == vec![(Xrgb8888, false)]`, `scanout_attempts(Xrgb2101010, true) == vec![(Xrgb2101010, true), (Xrgb2101010, false), (Xrgb8888, false)]`, and `scanout_attempts(Xbgr2101010, true) == vec![(Xbgr2101010, true), (Xbgr2101010, false), (Xrgb8888, false)]`.
  - `format_table_tests::is_ten_bit_scanout_fourcc_accepts_only_rgb10_outputs`: checks `Xrgb2101010`, `Xbgr2101010` are `true`; `Xrgb8888`, `Argb8888`, `Nv12` are `false`.
  - `presentation_timing_tests::render_commit_attempts_isolates_content_type_and_hdr_before_plane_options`: verifies attempt ordering for all 4 `(writes_content_type, writes_hdr)` combinations.
  - `presentation_timing_tests::optional_color_einval_isolates_content_type_only_hdr_only_and_both`:
    - Only `content_type` rejected (`(T, T) -> EINVAL`, `(F, T) -> Ok`): `content_type_rejected == true`, `hdr_rejected == false`.
    - Only `hdr` rejected (`(T, T) -> EINVAL`, `(F, T) -> EINVAL`, `(T, F) -> Ok`): `content_type_rejected == false`, `hdr_rejected == true`.
    - Both rejected (`(T, T)`, `(F, T)`, `(T, F)` all `EINVAL`, `(F, F) -> Ok`): both `true`.
    - Different plane options (`(true, true)` fails, `(false, true)` succeeds): neither falsely flagged as rejected.
- In `src/state.rs`:
  - Verify existing `output_description_follows_config_and_notifies_when_the_id_changes` and `hdr_output_uses_pq_bt2020_and_maps_sdr_white_to_203` pass.
  - Add `hdr_output_rejected_logged_clears_when_switching_to_sdr`: inserts the output name into `state.hdr_rejected_logged`, switches output color config to `OutputColorMode::Sdr`, calls `refresh_output_color(output_id)`, and asserts `!state.hdr_rejected_logged.contains(&name)`.

**Done when:**
- `cargo fmt -- --check`
- `cargo check --bins`
- `cargo test --bin tema -- format_table_tests presentation_timing_tests crtc_assignment_tests property_blob_tests hdr_output output_description`

**Commit:** `Gate HDR on 10-bit scanout, reallocate 10-bit buffers at runtime, and fall back cleanly on EINVAL`
