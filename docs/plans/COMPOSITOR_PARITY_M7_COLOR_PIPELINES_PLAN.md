# M7: DRM Plane Color Pipelines Plan

Opt into `DRM_CLIENT_CAP_PLANE_COLOR_PIPELINE` when supported by the kernel, enumerate per-plane `COLOR_PIPELINE` chains and `DrmColorop` nodes (1D Curve, 1D LUT, 3×4 Matrix, Multiplier, 3D LUT), match `wp-color-management-v1` `ColorTransform`s onto hardware color pipelines for direct-scanout and overlay planes, and fall back automatically to `tema`'s existing GPU shader color pipeline whenever unsupported, unmatched, or rejected by KMS.

## Prerequisites

- Design doc: `docs/designs/COMPOSITOR_PARITY_DESIGN.md` (M7, D7).
- M6a + M6b merged on `parity-m1-m8` (`7efed2d`).
- No new Cargo dependencies.

## Read first

- `src/kms/abi.rs` (lines 1–35, 470–495, tests)
- `src/kms/types.rs` (lines 40–95, 155–175, 290–305, 475–495)
- `src/kms/device.rs` (lines 110–130, 425–440)
- `src/kms/atomic.rs` (lines 1–85)
- `src/color/transform.rs` (lines 13–170) & `src/color/tf.rs` (lines 16–150)
- `src/drm.rs` (lines 1055–1085, 1250–1275, 1630–1660, 2655–2760, 4070–4145, 7070–7220, 9780–9870, 11495–11510, 12250–12305)
- `src/drm/kms_submit.rs` (lines 70–85, 150–210, 985–1100, 1400–1450)
- `src/drm/overlay_alloc.rs` (lines 20–95, 170–295)
- `src/drm/render_planner.rs` (lines 230–255)

## What it is, and what it is not

**What works when done:**
- `src/kms/` exposes `DRM_CLIENT_CAP_PLANE_COLOR_PIPELINE` (`7`), `DRM_MODE_OBJECT_COLOROP` (`0xfafa_fafa`), `drm_color_ctm_3x4` (`ColorCtm3x4`), `drm_color_lut32` (`ColorLut32`), `ColoropId`, `KmsObject::Colorop`, `ClientCap::PlaneColorPipeline`, and `KmsBlobElement` impls so `create_blob_typed` / `create_blob_slice` and `AtomicReq::set` work cleanly for colorops.
- `Drm::create_drm` opts into `ClientCap::PlaneColorPipeline` (logging info if enabled, debug if unsupported) before `list_resources`.
- `src/drm/color_pipeline.rs` probes each plane's `COLOR_PIPELINE` enum and linked `DrmColorop` chains (`NEXT` traversal with cycle/depth guard), matches `ColorTransform` (1D Curve / 1D LUT + 3×4 CTM / Multiplier + 1D Curve / 1D LUT, or 3D LUT, handling `PQ 125` `1/125` & `125` linear scaling accurately), and stages `COLOR_PIPELINE` + colorop properties + temporary `PropertyBlobGuard`s via `stage_color_pipeline`.
- Direct-scanout primary planes and M6b overlay planes offload matched `ColorTransform`s to hardware `COLOR_PIPELINE`s (validated via `TEST_ONLY` for overlays and `atomic_commit` for direct scanout), resetting `COLOR_PIPELINE = 0` (Bypass) when committing composited render buffers or identity buffers.
- Async page flips are blocked (`AsyncFlipBlock::Color`) while a non-bypass plane color pipeline is active or transitioning.
- Any `Singular` transform, unmatched `ColorTransform`, unsupported kernel, or rejected commit falls back automatically to `tema`'s existing GPU shader color pipeline with zero visual artifacts.

**Out of scope:**
- Hardware cursor plane color pipelines (cursor keeps existing `is_identity()` check).
- Monitor ICC calibration UI.

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D7 | Hardware `DrmColorop` pipelines (`DRM_CLIENT_CAP_PLANE_COLOR_PIPELINE`) with automatic GPU shader fallback. |
| PQ 125 Scaling | Kernel `"PQ 125 EOTF"` maps `1.0` to `125.0` (`10000/80` nits) while `tema`'s `ColorTransform` uses `1.0 = 10000 cd/m²`; multiply matrix input by `1/125` after `"PQ 125 EOTF"` and matrix output by `125` before `"PQ 125 Inverse EOTF"`. |

## Versions

No new dependencies.

## Phase dependency graph

```
Phase 1 (src/kms/ Colorop UAPI, ColoropId, ColorCtm3x4, ColorLut32, ClientCap::PlaneColorPipeline)
   └──► Phase 2 (src/drm/color_pipeline.rs probing, matching & staging + unit tests)
           └──► Phase 3 (Wire into Drm, Plane, DirectScanout, overlay_alloc & kms_submit + GPU fallback)
```

| Phase | Files touched |
|---|---|
| Phase 1 | `src/kms/abi.rs`, `src/kms/types.rs`, `src/kms/device.rs`, `src/kms/atomic.rs` |
| Phase 2 | `src/drm/color_pipeline.rs` (create), `src/drm.rs` |
| Phase 3 | `src/drm.rs`, `src/drm/kms_submit.rs`, `src/drm/overlay_alloc.rs`, `src/drm/render_planner.rs`, `src/drm/lease.rs` |

---

## Phase 1: `src/kms/` Colorop UAPI, `ColoropId`, Blob Structs & `ClientCap::PlaneColorPipeline`

**Goal:** Add Linux 6.19+ DRM plane color-pipeline UAPI constants, `ColoropId` / `KmsObject::Colorop`, `ColorCtm3x4` / `ColorLut32` blob types, and `ClientCap::PlaneColorPipeline` to `src/kms/`.

**Edit:**
- `src/kms/abi.rs`
- `src/kms/types.rs`
- `src/kms/device.rs`
- `src/kms/atomic.rs`

### Contracts

In `src/kms/abi.rs`:
```rust
pub const DRM_CLIENT_CAP_PLANE_COLOR_PIPELINE: u64 = 7;
pub const DRM_MODE_OBJECT_COLOROP: u32 = 0xfafa_fafa;

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct drm_color_ctm_3x4 {
    pub matrix: [u64; 12],
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct drm_color_lut32 {
    pub red: u32,
    pub green: u32,
    pub blue: u32,
    pub reserved: u32,
}
```

In `src/kms/types.rs`:
- `define_kms_id!(ColoropId);`
- `KmsObject::Colorop(ColoropId)` (`id()` -> `id.raw()`, `object_type()` -> `abi::DRM_MODE_OBJECT_COLOROP`) + `impl From<ColoropId> for KmsObject`.
- `pub type ColorCtm3x4 = crate::kms::abi::drm_color_ctm_3x4;` and `pub type ColorLut32 = crate::kms::abi::drm_color_lut32;` with `Sealed` + `KmsBlobElement` impls.
- `ClientCap::PlaneColorPipeline`.

In `src/kms/device.rs`:
- Map `ClientCap::PlaneColorPipeline => abi::DRM_CLIENT_CAP_PLANE_COLOR_PIPELINE` in `KmsFd::set_client_cap`.

In `src/kms/atomic.rs`:
- `impl From<ColoropId> for AtomicValue` (`id.raw() as u64`) and `impl From<Option<ColoropId>> for AtomicValue` (`id.map_or(0, |id| id.raw() as u64)`).

### Steps

1. Update `src/kms/abi.rs`, `src/kms/types.rs`, `src/kms/device.rs`, and `src/kms/atomic.rs` with the contracts above.
2. Add ABI size/align assertions in `src/kms/abi.rs` (`drm_color_ctm_3x4`: `(96, 8)`, `drm_color_lut32`: `(16, 4)`) and `AtomicReq::set` / `KmsObject::Colorop` unit tests in `src/kms/atomic.rs`.

### Tests

1. `src/kms/abi.rs`: size/align checks for `drm_color_ctm_3x4` (`96, 8`) and `drm_color_lut32` (`16, 4`).
2. `src/kms/atomic.rs`: `atomic_req_stages_colorop_object_and_optional_colorop_id_bypass`.

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema kms:: -- --test-threads=8
```

**Commit:** `kms: add DRM_CLIENT_CAP_PLANE_COLOR_PIPELINE, ColoropId, and colorop blob UAPI`

---

## Phase 2: `src/drm/color_pipeline.rs` — Probing, Matching & Staging

**Goal:** Implement `PlaneColorPipelines`, `DrmColorop` chain enumeration, `ColorTransform` -> `PlannedColorPipeline` matching (1D Curve, 1D LUT, 3×4 CTM, Multiplier, 3D LUT), and `stage_color_pipeline` blob staging in `src/drm/color_pipeline.rs`.

**Edit:**
- `src/drm/color_pipeline.rs` (create)
- `src/drm.rs` (only add `mod color_pipeline;`)

### Contracts

In `src/drm/color_pipeline.rs`:
```rust
#[derive(Clone, Debug, Default)]
pub(super) struct PlaneColorPipelines {
    pub(super) prop: Option<PropId>,
    pub(super) pipelines: Vec<ColorPipeline>,
}

#[derive(Clone, Debug)]
pub(super) struct ColorPipeline {
    pub(super) head: ColoropId,
    pub(super) ops: Vec<DrmColorop>,
}

#[derive(Clone, Debug)]
pub(super) struct DrmColorop {
    pub(super) id: ColoropId,
    pub(super) bypass_prop: Option<PropId>,
    pub(super) kind: ColoropKind,
}

#[derive(Clone, Debug)]
pub(super) enum ColoropKind {
    Curve1d {
        prop: PropId,
        srgb_eotf: Option<u64>,
        srgb_inv_eotf: Option<u64>,
        pq_125_eotf: Option<u64>,
        pq_125_inv_eotf: Option<u64>,
        gamma22: Option<u64>,
        gamma22_inv: Option<u64>,
    },
    Lut1d {
        size: u32,
        data_prop: PropId,
        interp_prop: Option<PropId>,
        interp_linear: Option<u64>,
    },
    Ctm3x4 {
        data_prop: PropId,
    },
    Multiplier {
        prop: PropId,
    },
    Lut3d {
        size: u32,
        data_prop: PropId,
        interp_prop: Option<PropId>,
        interp_tetrahedral: Option<u64>,
    },
    Unsupported,
}

#[derive(Clone, Debug)]
pub(super) struct PlannedColorPipeline {
    pub(super) head: ColoropId,
    pub(super) ops: Vec<ColoropProgramming>,
}

#[derive(Clone, Debug)]
pub(super) struct ColoropProgramming {
    pub(super) id: ColoropId,
    pub(super) bypass: Option<(PropId, bool)>,
    pub(super) payload: ColoropPayload,
}

#[derive(Clone, Debug)]
pub(super) enum ColoropPayload {
    Bypass,
    Curve1d { prop: PropId, value: u64 },
    Multiplier { prop: PropId, value_s3132: u64 },
    Ctm3x4 { data_prop: PropId, matrix: ColorCtm3x4 },
    Lut1d { interp: Option<(PropId, u64)>, data_prop: PropId, entries: Vec<ColorLut32> },
    Lut3d { interp: Option<(PropId, u64)>, data_prop: PropId, entries: Vec<ColorLut32> },
}

pub(super) fn f64_to_s3132(value: f64) -> u64
pub(super) fn probe_plane_color_pipelines(
    drm: &DrmFd,
    plane_props: &BTreeMap<String, (u64, PropertyInfo)>,
) -> PlaneColorPipelines
pub(super) fn stage_color_pipeline(
    fd: &DrmFd,
    req: &mut AtomicReq,
    plane_handle: PlaneId,
    color_pipeline_prop: Option<PropId>,
    planned: Option<&PlannedColorPipeline>,
) -> std::io::Result<Vec<PropertyBlobGuard>>
```

### Steps

1. Create `src/drm/color_pipeline.rs` and declare `mod color_pipeline;` in `src/drm.rs`.
2. Implement `f64_to_s3132(value: f64) -> u64`: sign-magnitude S31.32 (`sign_bit = (1u64 << 63)` if `value < 0.0`, magnitude `((value.abs() * (1u64 << 32) as f64).round() as u64) & !(1u64 << 63)`), matching Linux DRM's S31.32 format.
3. Implement `probe_plane_color_pipelines(drm, plane_props)`:
   - Look up `"COLOR_PIPELINE"` in `plane_props`; if absent or not `PropertyValueType::Enum`, return `PlaneColorPipelines::default()`.
   - For each enum value with `value != 0`, traverse `ColoropId::new(value as u32)` via `Drm::readable_properties(drm, id)` following `"NEXT"` (up to 32 ops, with a `HashSet<ColoropId>` cycle guard).
   - Decode `"TYPE"` via `decode_enum_property_name(*value, info)` (`src/drm.rs:2847`), read optional `"BYPASS"` (`PropId`), and parse exact Linux 6.19+ DRM colorop property names & enum strings (using `colorspace_enum` at `src/drm.rs:2837`):
     - `"1D Curve"`: `"CURVE_1D_TYPE"` enum values `"sRGB EOTF"`, `"sRGB Inverse EOTF"`, `"PQ 125 EOTF"`, `"PQ 125 Inverse EOTF"`, `"Gamma 2.2"`, `"Gamma 2.2 Inverse"`.
     - `"1D LUT"`: `"SIZE"` (`u32`), `"DATA"` (`PropId`), optional `"LUT1D_INTERPOLATION"` with `"Linear"` (only populate `interp_prop` when `!info.immutable` — in Linux 6.19 `LUT1D_INTERPOLATION` is `DRM_MODE_PROP_IMMUTABLE`, and staging an immutable prop in `AtomicReq` causes `EINVAL`).
     - `"3x4 Matrix"`: `"DATA"` (`PropId`).
     - `"Multiplier"`: `"MULTIPLIER"` (`PropId`).
     - `"3D LUT"`: `"SIZE"` (`u32`), `"DATA"` (`PropId`), optional `"LUT3D_INTERPOLATION"` with `"Tetrahedral"` (only populate `interp_prop` when `!info.immutable`).
   - If any required prop is missing or `"TYPE"` is unknown, record `ColoropKind::Unsupported` (which can only be skipped if `bypass_prop.is_some()`).
4. Implement `PlaneColorPipelines::match_transform(&self, transform: &ColorTransform) -> Option<PlannedColorPipeline>`:
   - Try each advertised `ColorPipeline` in order and return the first exact match:
   - **Strategy A (Decomposed 1D + Linear Matrix/Multiplier + 1D, when `transform.tonemap.is_none()`):**
     - **Step 1 (Resolve Decode at front and Encode at back FIRST, so both `input_scale` and `output_scale` are known before evaluating the linear matrix!):**
       - *Decode (`src_tf`)*: if `src_tf == TransferFunction::ExtLinear`, `decode_idx = None, input_scale = 1.0`. Otherwise find the first op matching a `Curve1d` (`CompoundPower24` -> `srgb_eotf`, `Gamma22` or `Power(e)` with `(e - 2.2_f32).abs() < 1e-5` -> `gamma22`, `St2084Pq` -> `pq_125_eotf` with `input_scale = 1.0 / 125.0`) OR a `Lut1d` (`size >= 2`, `input_scale = 1.0`, rejecting `TransferFunction::St428` since `St428::decode(1.0) > 1.0`).
       - *Encode (`dst_tf`)*: if `dst_tf == TransferFunction::ExtLinear`, `encode_idx = None, output_scale = 1.0`. Otherwise search *after* `decode_idx` (from back to front, or strictly after `decode_idx`) for a `Curve1d` (`CompoundPower24` -> `srgb_inv_eotf`, `Gamma22` or `Power(e)` with `(e - 2.2_f32).abs() < 1e-5` -> `gamma22_inv`, `St2084Pq` -> `pq_125_inv_eotf` with `output_scale = 125.0`) OR a `Lut1d` (`size >= 2`, `output_scale = 1.0`).
     - **Step 2 (Compute `adjusted_matrix` and select Linear op strictly between `decode_idx` and `encode_idx`):**
       - Compute `adjusted_matrix`: for each row `r in 0..3`:
         - `adj[r][c] = transform.matrix[r][c] * input_scale * output_scale` for `c in 0..3`
         - `adj[r][3] = transform.matrix[r][3] * output_scale` (column 3 is an additive offset — NOT multiplied by `input_scale`!)
       - Check near-identity (`|adj[r][c] - (if r == c { 1.0 } else { 0.0 })| < 1e-6` for all `r in 0..3, c in 0..4`): if identity, `linear_idx = None`.
       - Otherwise, if `adj` is a uniform non-negative diagonal (`adj[0][0] >= 0.0`, `|adj[r][r] - s| < 1e-6`, off-diagonals and column 3 `< 1e-6`) and a `Multiplier` op exists strictly between `decode_idx` and `encode_idx`, use `Multiplier(f64_to_s3132(s))`.
       - Otherwise, find a `Ctm3x4` op strictly between `decode_idx` and `encode_idx` and encode all 12 entries via `f64_to_s3132` in row-major order `[adj[0][0..4], adj[1][0..4], adj[2][0..4]]`.
       - If a linear op is needed and none exists between `decode_idx` and `encode_idx`, Strategy A fails for this pipeline.
     - **Step 3 (Bypass check):** Every active op (`decode_idx`, `linear_idx`, `encode_idx`, and active `Lut3d` in Strategy B) must explicitly set `bypass = op.bypass_prop.map(|p| (p, false))` so a previously bypassed op is re-enabled on subsequent commits; every unused op in `pipeline.ops` must have `bypass_prop.is_some()` (programmed as `ColoropPayload::Bypass` with `bypass = Some((prop, true))`); otherwise this pipeline doesn't match.
   - **Strategy B (3D LUT fallback, works even when `transform.tonemap.is_some()`):**
     - If a pipeline contains a `Lut3d` (`size >= 2`, `size <= 33`) and all other ops in that pipeline are bypassable, sample `transform.map_rgb` at `(r, g, b)` grid points (`R + n * (G + n * B)`) into `Vec<ColorLut32>` (clamping `[0.0, 1.0]` to `0..=u32::MAX`).
   - If no pipeline matches, return `None` (caller falls back to GPU shader).
5. Implement `stage_color_pipeline(fd, req, plane_handle, color_pipeline_prop, planned)`:
   - If `color_pipeline_prop` is `None`: return `Ok(Vec::new())`.
   - If `planned` is `None`: `req.set(plane_handle, prop, 0u64)` (Bypass) and return `Ok(Vec::new())`.
   - Otherwise: `req.set(plane_handle, prop, planned.head)`, create blobs (`create_blob_typed` / `create_blob_slice`, wrapped in `PropertyBlobGuard`) for `Ctm3x4`/`Lut1d`/`Lut3d`, stage `BYPASS` and payload props on each `op.id`, and return `Ok(guards)`.

### Tests

Unit tests in `src/drm/color_pipeline.rs`:
1. `f64_to_s3132_encodes_positive_negative_and_zero`
2. `match_transform_maps_srgb_ctm_and_pq125_scaling_and_bypasses_unused_ops`
3. `match_transform_uses_multiplier_for_uniform_scale_and_1d_lut_for_custom_tf`
4. `match_transform_uses_3d_lut_for_tonemapped_transform_and_returns_none_when_unmatched`
5. `stage_color_pipeline_sets_bypass_zero_when_none`

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema drm::color_pipeline -- --test-threads=8
```

**Commit:** `drm: add color_pipeline probing, ColorTransform matching, and staging`

---

## Phase 3: Wire Plane Color Pipelines into `Drm`, Direct Scanout, Overlays & `kms_submit`

**Goal:** Opt into `ClientCap::PlaneColorPipeline` in `Drm::create_drm`, probe `Plane.color_pipelines`, enable hardware color-pipeline offload on direct-scanout and overlay planes with automatic GPU shader fallback, reset `COLOR_PIPELINE = 0` on composited frames, and gate async flips when a plane color pipeline is active.

**Edit:**
- `src/drm.rs`
- `src/drm/kms_submit.rs`
- `src/drm/overlay_alloc.rs`
- `src/drm/render_planner.rs`
- `src/drm/lease.rs`

### Steps

1. In `src/drm.rs`:
   - In `Drm::create_drm` (`L4076–4097`): opt into `ClientCap::PlaneColorPipeline` before `Self::list_resources(&drm)` (log info on `Ok`, debug on `Err`; no unused `Drm` field needed — `Drm::make_plane` probes `"COLOR_PIPELINE"` directly when present).
   - Add private field `color_pipelines: color_pipeline::PlaneColorPipelines` to `Plane` (child modules `kms_submit`, `overlay_alloc`, `lease` can access private fields of `Plane` without `E0446` visibility errors). Populate via `color_pipeline::probe_plane_color_pipelines(drm, &props)` in `Drm::make_plane`, and initialize `color_pipelines: Default::default()` in all test `Plane` literals (`src/drm.rs:22001`, `src/drm/lease.rs:418`, `src/drm/overlay_alloc.rs:395`).
   - Update `Plane::commit_props` (`L1634`) to copy `color_pipeline: self.color_pipelines.prop` into `PrimaryPlaneProps`.
   - Split `scene_item_requires_non_color_compositing(item)` (checking only `alpha < u8::MAX || alpha_multiplier < u32::MAX || !matches!(item.mask, SceneItemMask::None)`) alongside `scene_item_requires_compositor_compositing(item)` (`src/drm.rs:11944`: `item.color.is_some() || scene_item_requires_non_color_compositing(item)`).
   - In `push_scene_items_from_snapshots_with` (`src/drm.rs:12604–12745`):
     - Add two parameters: `mut supports_primary_color_transform: impl FnMut(&ColorTransform) -> bool` and `has_overlay_color_pipelines: bool`.
     - In `push_scene_items_from_snapshots` (`src/drm.rs:12506–12553`), compute them from the output's `primary_plane().0.color_pipelines.match_transform(t).is_some()` and `overlay_planes().any(|p| !p.color_pipelines.pipelines.is_empty())` (defaulting to `|_| false` and `false` if output missing).
     - Update all 7 test call sites in `src/drm.rs` (`L16441, L19011, L21076, L21106, L21138, L21171, L21248`) to pass `|_| false, false`.
     - Allow `scanout_candidate` when `color_result.is_identity() || color_result.transform().is_some_and(&mut supports_primary_color_transform)` (still rejecting `ColorTransformResult::Singular`!).
     - Allow `overlay_buffer` when `color_result.is_identity() || (color_result.transform().is_some() && has_overlay_color_pipelines)` (still rejecting `Singular`).
   - Carry `color: Option<ColorTransform>` on `PendingDirectScanout` and `color_pipeline: Option<PlannedColorPipeline>` on `DirectScanoutCandidate`. Resolve `primary_plane.color_pipelines.match_transform(&t)` when building `DirectScanoutCandidate` (if `None`, skip scanout and fall through to GPU composition!).
   - Track `committed_primary_color_pipeline: bool` on `DrmOutput` (initialized `false` at `src/drm.rs:6480`, reset to `false` at `src/drm.rs:4584` `disable_output`, `src/drm.rs:4614` `deactivate_output_crtc`, and `src/drm.rs:5273` modeset reset). Also reset `COLOR_PIPELINE = 0` (Bypass) on primary plane in `append_modeset_request` (`src/drm.rs:3179–3222`, which covers both `Drm::modeset_request` and multi-CRTC VT-resume restore) if `primary_plane.color_pipelines.prop` is `Some`.
2. In `src/drm/render_planner.rs`:
   - At `L239` (`sole_fullscreen`), use `!scene_item_requires_non_color_compositing(&items[0])` (since `scanout_candidate` already gated `color_result` against the primary plane's `color_pipelines`).
   - At `L252` (`PendingDirectScanout { ... }`), populate `color: items[0].color.as_deref().copied()`.
3. In `src/drm/overlay_alloc.rs`:
   - Add `pub(super) color_pipeline: Option<PlannedColorPipeline>` to `PlannedOverlay`.
   - In `select_overlay_candidate_indices`, use `scene_item_requires_non_color_compositing(item)` (and update the existing unit test `select_overlay_candidate_indices_promotes_unoccluded_opaque_and_yuv_and_skips_occluded_or_inhibited` at `src/drm/overlay_alloc.rs:442–487` so `item5_color` with `overlay_buffer: Some(...)` is either asserted as promoted or tested separately for plane-level matching fallback).
   - In `allocate_overlay_planes`: if `item.color` is `Some(transform)`, require `plane.color_pipelines.match_transform(&transform)` -> `Some(planned)` (otherwise try next free overlay plane or skip candidate so it falls back to GPU shader!); stage primary plane Bypass (`None`) and each accepted/candidate overlay's `color_pipeline` via `stage_color_pipeline` in the `TEST_ONLY` request, keeping the returned `Vec<PropertyBlobGuard>` alive across `atomic_commit(TEST_ONLY)` (if `stage_color_pipeline` returns `Err(_)`, `continue` to skip that candidate and fall back to GPU shader).
4. In `src/drm/kms_submit.rs`:
   - Add `pub(super) color_pipeline: Option<PropId>` to `PrimaryPlaneProps` (updating test literal `test_plane_props` at `src/drm/kms_submit.rs:1602` to initialize `color_pipeline: None`).
   - Add `pub(super) plane_color_pipeline_active_or_changing: bool` to `AsyncFlipGate` (`L151–208`, returning `Some(AsyncFlipBlock::Color)` when true), update the 2 test literals (`src/drm/kms_submit.rs:1813`, `src/drm.rs:19965`), add `has_primary_color_pipeline: bool` to `Drm::async_flip_gate` / `async_flip_block` / `async_flip_allowed` (`kms_submit.rs:583, 613, 628`, setting `plane_color_pipeline_active_or_changing: has_primary_color_pipeline || output.committed_primary_color_pipeline`), and update all 5 call sites (`src/drm.rs:9805, 10148, 10282`, `src/drm/kms_submit.rs:823, 1325`).
   - In `submit_direct_scanout` (`candidate`): stage `candidate.color_pipeline.as_ref()` via `stage_color_pipeline` (keeping `Vec<PropertyBlobGuard>` alive across `atomic_commit`; on `Err(error)`, call `self.wait_cursor_render_from(cursor_plane.take())` and return `Err(DirectScanoutSubmitError::Commit(error))` so `src/drm.rs` falls back to GPU compositing!), and update `output.committed_primary_color_pipeline = candidate.color_pipeline.is_some()` on success.
   - In `submit_render_buffer`: stage `None` (Bypass = `0`) on the primary plane via `stage_color_pipeline`, and stage each `PlannedOverlay.color_pipeline.as_ref()` via `stage_color_pipeline` (keeping all `Vec<PropertyBlobGuard>` alive across `atomic_commit`; on `Err(error)`, call `self.wait_cursor_render_from(cursor_plane.take())` and return `Err(error)`), clearing `output.committed_primary_color_pipeline = false` on success.

### Tests

1. `src/drm/overlay_alloc.rs` / `src/drm.rs`: `color_transformed_surface_falls_back_to_gpu_when_plane_has_no_matching_pipeline`
2. Full `drm::` and `kms::` test suites pass (with the updated `select_overlay_candidate_indices` test).

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema kms:: -- --test-threads=8 && cargo test --bin tema drm:: -- --test-threads=8 && cargo build --bin tema
```

**Commit:** `drm: wire hardware plane color pipelines into direct scanout and overlays with GPU fallback`
