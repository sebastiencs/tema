# M6a: KMS Plane & Atomic Submission Extraction Plan *(Behavior-Preserving Refactor)*

Extract KMS plane-state types, atomic plane-staging helpers, and `Drm`'s atomic submission methods (`submit_render_buffer`, `submit_direct_scanout`, async flip fast-path, cursor plane staging) out of the 24k LOC `src/drm.rs` monolith into `src/drm/kms_submit.rs`, providing a live `PlaneCommit` / `stage_plane_commit` abstraction ready for M6b's multi-plane `TEST_ONLY` overlay allocator. 100% behavior-preserving with zero dead code.

## Prerequisites

- Design doc: `docs/designs/COMPOSITOR_PARITY_DESIGN.md` (M6a, hard refactor boundary).
- Branch `parity-m1-m8` (after M4a).
- No new Cargo dependencies.

## Read first

- `src/drm/kms_submit.rs` (lines 1–77)
- `src/drm.rs` (lines 1630–1710, 1850–2120, 2180–2230, 5960–6885)
- `src/kms/atomic.rs` & `src/kms/types.rs` (lines 310–325)

## What it is, and what it is not

**What works when done:**
- All plane-commit types (`PrimaryPlaneGeometry`, `PrimaryPlaneProps`, `PendingCrtcCommit`, `CommittedCursor`, `RecordedCursor`, `CommittedFramebufferKind`, `AsyncFlipGate`, `AsyncFlipBlock`, `AsyncFlipStep`, `AsyncFencePlan`, `DirectScanoutSubmitError`, `ScanoutAcquireFence`), pure `AtomicReq` builders, and a live `PlaneCommit` / `stage_plane_commit` helper live in `src/drm/kms_submit.rs`.
- `Drm`'s atomic submission methods (`append_cursor_plane_changes`, `async_flip_gate`/`block`/`allowed`, `requested_render_geometry`, `commit_async_primary_plane`, `note_async_flip_rejected`/`note_successful_commit`, `submit_render_buffer`, `submit_direct_scanout`) live in `src/drm/kms_submit.rs` as `impl Drm` methods, using `stage_plane_commit` for primary, cursor, and detached planes.
- All existing tests in `src/drm.rs` pass unchanged (with moved symbols re-exported via `use kms_submit::*;` inside `src/drm.rs` so existing test modules keep compiling without churn).

**Out of scope:**
- Probing `COLOR_ENCODING` / `COLOR_RANGE` / `zpos` / `alpha` or promoting `OVERLAY` planes (M6b).
- `DRM_CLIENT_CAP_PLANE_COLOR_PIPELINE` / `DrmColorop` (M7).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| Refactor Boundary | End M6a right after the behavior-preserving extraction so the compiler and existing tests verify the real `kms_submit` API before drafting M6b. |
| Live Callers Only | Every helper added to `kms_submit.rs` (including `PlaneCommit` / `stage_plane_commit`) is called by live production paths in the same phase; no unused M6b fields (`COLOR_ENCODING`, `zpos`, etc.) are added yet. |

## Versions

No new dependencies.

## Phase dependency graph

```
Phase 1 (Move plane/async/commit types & pure AtomicReq builders to kms_submit.rs)
   └──► Phase 2 (Move Drm atomic submission methods to kms_submit.rs + wire stage_plane_commit)
```

| Phase | Files touched |
|---|---|
| Phase 1 | `src/drm/kms_submit.rs`, `src/drm.rs` |
| Phase 2 | `src/drm/kms_submit.rs`, `src/drm.rs` |

---

## Phase 1: Move plane/commit types & pure `AtomicReq` builders into `src/drm/kms_submit.rs`

**Goal:** Relocate the plane geometry/props, cursor commit, async-flip gate, and pure `AtomicReq` builder types and functions from `src/drm.rs` into `src/drm/kms_submit.rs` with zero behavioral change.

**Edit:**
- `src/drm/kms_submit.rs`
- `src/drm.rs`

### Steps

1. Move the following types and pure functions from `src/drm.rs` into `src/drm/kms_submit.rs` (making them, their struct fields, and their inherent methods `pub(super)` and importing them in `src/drm.rs` via `use kms_submit::{...};` so all callers and unit tests in `src/drm.rs` continue compiling unchanged):
   - Types (with `pub(super)` fields & methods such as `PrimaryPlaneGeometry::values`, `CommittedFramebufferKind::label`, `ScanoutAcquireFence::as_fd`): `PrimaryPlaneGeometry`, `primary_plane_geometry`, `PrimaryPlaneProps`, `DirectScanoutSubmitError`, `CommittedCursor`, `RecordedCursor`, `CommittedFramebufferKind`, `AsyncFlipGate`, `AsyncFlipBlock`, `AsyncFlipStep`, `AsyncFencePlan`, `ScanoutAcquireFence`, `resolve_scanout_acquire_fence`, `PendingCrtcCommit`.
   - Pure helpers: `async_flip_block_reason`, `async_flip_is_allowed`, `recorded_cursor`, `async_flip_steps`, `async_fence_plan`, `log_async_flip_rejection`, `append_primary_plane_geometry`, `render_buffer_commit_flags`, `async_page_flip_flags`, `build_async_flip_request`, `append_pending_crtc_properties`, `detach_plane`, `append_cursor_hotspot_properties`.
2. Add `pub(super) hotspot_x: Option<PropId>` and `pub(super) hotspot_y: Option<PropId>` to `PrimaryPlaneProps` and populate them in `Plane::commit_props(&self)` (`hotspot_x: self.hotspot_x, hotspot_y: self.hotspot_y`), keeping `Plane::commit_props` working (either on `impl Plane` in `src/drm.rs` or in `src/drm/kms_submit.rs`).

### Tests

- All existing `drm` unit tests referencing these types/builders (`presentation_timing_tests`, `crtc_assignment_tests`, `overlay_tests`, etc.) pass unchanged.

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema drm:: -- --test-threads=8 && cargo test --bin tema overlay_tests -- --test-threads=8
```

**Commit:** `drm: move plane commit types and pure AtomicReq builders to kms_submit`

---

## Phase 2: Move `Drm` atomic submission methods into `src/drm/kms_submit.rs` with `stage_plane_commit`

**Goal:** Move `Drm`'s atomic submission methods into `src/drm/kms_submit.rs` and introduce the live `PlaneCommit` / `stage_plane_commit` abstraction used by primary, cursor, and detached planes.

**Edit:**
- `src/drm/kms_submit.rs`
- `src/drm.rs`

### Contracts

In `src/drm/kms_submit.rs`:
```rust
#[derive(Clone, Copy, Debug)]
pub(super) enum PlaneCommit {
    /// Full plane state update (used for primary plane attach, cursor plane attach,
    /// and cursor plane hide/clear with `crtc: None, fb: None` + zeroed geometry,
    /// `in_fence_fd: Some(-1)`, `damage_clips: Some(0)`, `hotspot: Some((0, 0))`).
    Attach {
        props: PrimaryPlaneProps,
        crtc: Option<CrtcId>,
        fb: Option<FbId>,
        geometry: Option<PrimaryPlaneGeometry>,
        in_fence_fd: Option<i64>,
        damage_clips: Option<u64>,
        /// `Some((hx, hy))` writes `HOTSPOT_X = hx, HOTSPOT_Y = hy` when the plane
        /// exposes those properties; `None` omits hotspot properties (primary planes).
        hotspot: Option<(i32, i32)>,
    },
    /// Minimal plane detach (`FB_ID = 0, CRTC_ID = 0`), used for `stale_non_primary_planes`.
    Detach {
        handle: PlaneId,
        fb_id: PropId,
        crtc_id: PropId,
    },
}

pub(super) fn stage_plane_commit(req: &mut AtomicReq, commit: &PlaneCommit)
```

### Steps

1. In `src/drm/kms_submit.rs`:
   - Implement `PlaneCommit` and `stage_plane_commit(req: &mut AtomicReq, commit: &PlaneCommit)`:
     - `PlaneCommit::Attach`: writes `FB_ID` (`fb`), `CRTC_ID` (`crtc`), optional `geometry` via `append_primary_plane_geometry`, optional `in_fence_fd` (if both `props.in_fence_fd` and `in_fence_fd` are `Some`), optional `damage_clips` (if both `props.fb_damage_clips` and `damage_clips` are `Some`), and optional `hotspot` (if `hotspot` is `Some((hx, hy))`, writes `HOTSPOT_X` / `HOTSPOT_Y` when `props.hotspot_x` / `props.hotspot_y` are `Some`). *(Note: unifying `submit_render_buffer` and `submit_direct_scanout` writes `IN_FENCE_FD` before `FB_DAMAGE_CLIPS` on both; semantically identical in KMS atomic commits.)*
     - `PlaneCommit::Detach`: delegates to `detach_plane(req, handle, fb_id, crtc_id)`.
   - Move `Drm` methods from `src/drm.rs` (`L5961–6020` and `L6063–6880` — leaving `wait_cursor_render_from`, `wait_cursor_render`, `wait_fence_dup`, and `cursor_plane_sync_mode` at `L6022–6061` in `src/drm.rs`) into `impl Drm` in `src/drm/kms_submit.rs`, marking methods called from `src/drm.rs` (`async_flip_block`, `requested_render_geometry`, etc.) `pub(super) fn`:
     - `append_cursor_plane_changes`
     - `async_flip_gate`, `pub(super) async_flip_block`, `async_flip_allowed`
     - `pub(super) requested_render_geometry`, `commit_async_primary_plane`
     - `note_async_flip_rejected`, `note_successful_commit`
     - `submit_render_buffer`, `submit_direct_scanout`
   - Refactor primary-plane attachment, cursor-plane attachment/hide (`hotspot: Some(cursor.map(|c| (c.hotspot_x, c.hotspot_y)).unwrap_or((0, 0)))` and zeroed `PrimaryPlaneGeometry` when hidden), and `stale_non_primary_planes` detachment inside `append_cursor_plane_changes`, `submit_render_buffer`, and `submit_direct_scanout` to call `stage_plane_commit` (preserving exact property set).
2. Keep `pub(super) fn submit_render_buffer(...)` and `pub(super) fn submit_direct_scanout(...)` entry points in `src/drm/kms_submit.rs` cleanly calling the moved `impl Drm` methods.

### Tests

1. Add unit test in `src/drm/kms_submit.rs`: `stage_plane_commit_attach_and_detach_stage_expected_properties` verifying `PlaneCommit::Attach` (with/without geometry, fence, damage clips, hotspot) and `PlaneCommit::Detach` produce identical `AtomicReq` entries to the previous inline builders.
2. Existing `drm` atomic/async-flip/scanout/overlay tests pass unchanged.

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema drm:: -- --test-threads=8 && cargo build --bin tema
```

**Commit:** `drm: move atomic submission methods to kms_submit with stage_plane_commit`
