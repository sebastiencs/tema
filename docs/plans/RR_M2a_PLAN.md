# Milestone 2a (`M2a`) Plan — Shared Renderer Damage/Clear Semantics, `DeviceLost` Trait & AMDGPU Correctness

This plan implements **Milestone 2a (`M2a`)** of `RENDER_REVIEW_DESIGN.md` in four cohesive phases. It introduces the shared damage/clear-scissor and element-damage helpers across all three backends (unblocking partial damage in `M4a`), adds `RendererError::DeviceLost` to the renderer trait contract along with AMDGPU terminal-loss detection and non-blocking `pending_frames` abandonment, and delivers AMDGPU correctness parity (`3-#16` padded `SurfaceBlurBackdrop`, `3-#17` `Normal`-transform blur orientation, `3-#18` legal non-bpp-aligned SHM strides, `4-#15e` odd-dimension NV12/P010, and `4-#9` skipping wasted effects in the HDR direct pass).

## Prerequisites
- Branch `render-review` after Milestone 1 (`a8b873d` or later).
- Baseline checks pass: `cargo fmt -- --check`, `cargo check --bins`, `cargo test` (`2,996 + 30` passing).

## Read first
- `RENDER_REVIEW_DESIGN.md` — Architecture §2, Decisions `D3`, `D4`, `D13`, and Milestone `M2a`.
- `src/region.rs` (lines 85–235), `src/render/mod.rs` (lines 1–41), `src/render/backend.rs` (lines 85–115).
- `src/render/gles/pipeline.rs` (lines 65–115, 160–215, 445–475).
- `src/render/vulkan/draw.rs` (lines 450–505, 745–790, 980–1010).
- `src/render/amdgpu/ioctl.rs` (lines 1015–1115), `src/render/amdgpu/sync.rs` (lines 1–105), `src/render/amdgpu/submit.rs` (lines 55–160, 325–360, 485–695).
- `src/render/amdgpu/renderer.rs` (lines 135–315, 345–650, 750–900, 940–1155).
- `src/render/amdgpu/effects.rs` (lines 200–235, 420–470, 510–635, 850–918).
- `src/render/amdgpu/resources.rs` (lines 475–530, 935–970, 1285–1315, 1480–1505, 1690–1725).
- `src/render/amdgpu/compare_tests.rs` (lines 2465–2585).

## What it is, and what it is not
- **What works when done:**
  - `DamageRegion::covers_rect` plus shared `effective_frame_damage`, `should_full_clear`, and `clipped_element_damage` helpers enforce uniform clear and element-clipping semantics across GLES, Vulkan, and AMDGPU (`4-#2`, `4-#11`).
  - Unscissored full clears happen only when `!preserve_contents` or the damage region actually covers the full target bounds (never merely when its bounding box equals target bounds). When `!preserve_contents`, effective frame damage expands to full target bounds for clears, linear-blend passes, textures, and effects.
  - Elements with empty `damage` are skipped (never expanded to `item_bounds`), and non-empty `item.damage` intersects as a region (`intersect_region`) rather than a single bounding box.
  - `RendererError::DeviceLost` is part of the shared `Renderer` contract (`3-#14`). AMDGPU detects terminal CS/USERQ/syncobj loss (`ECANCELED`, `ENODEV`) and persistent queue/fence timeouts, latches `device_lost`, abandons `pending_frames` and `UserqSubmitter` cleanly without blocking in `Drop`, clears `pending_acquires`, and rejects subsequent `Renderer` calls with `RendererError::DeviceLost`.
  - AMDGPU skips `FrameElement::Effect` in the HDR direct pass (`4-#9`), pads and clamps `SurfaceBlurBackdrop` via `blur_snapshot_bounds` (`3-#16`), preserves correct orientation for `Normal`-transform blur (`3-#17`), accepts legal non-bpp-aligned SHM strides (`3-#18`), and accepts odd-dimension NV12/P010 dma-bufs with `div_ceil(2)` chroma planes (`4-#15e`).
- **Out of scope (deferred to later milestones):**
  - Vulkan-specific UAF, async retirement, validation, `DeviceLost`, and Vulkan `3-#16`/`3-#17`/`3-#18`/`4-#9` fixes (`M2b`). Note: `src/render/amdgpu/compare_tests.rs` verifies AMDGPU's fixed `Normal` blur (against vertically flipped `FlipY`) and padded `SurfaceBlurBackdrop` (verifying edge-padding bleed) directly until `M2b` fixes Vulkan's matching `3-#16`/`3-#17` bugs.
  - GLES-specific bugs (`M2c`, `M2d`, including `GlesRenderer::render` on `OffscreenColorTarget` `4-#15i/j/k`) and DRM-side `DeviceLost` backend-removal wiring (`M3a`).
  - Re-enabling partial damage (`ENABLE_DAMAGE`, `M4a`).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D3 | Fix masked renderer clear/occlusion bugs (`4-#2`, `4-#11`) across all three backends before re-enabling partial damage in `M4a`. |
| D4 | Include `amdgpu` in every shared renderer fix and parity cleanup. |
| D13 | `RendererError::DeviceLost` is a terminal latch on each backend releasing internal `pending_frames` without blocking on dead fences (DRM-side removal lands in `M3a`). |

No new user answers are required for `M2a`.

## Versions
No new dependencies are added in `M2a`.

## Dependency Graph

```text
  M2a-P1 (region::covers_rect, shared damage helpers, RendererError::DeviceLost) ──┬──► M2a-P2 (GLES + Vulkan damage/clear/occlusion)
                                                                                   └──► M2a-P3 (AMDGPU damage/clear, HDR direct skip, DeviceLost)
  M2a-P4 (AMDGPU blur padding/Normal, SHM stride, odd YUV, compare_tests)  [independent — parallel with M2a-P1 or M2a-P2/P3]
```

**Parallelism:**
- Wave 1: `M2a-P1` and `M2a-P4` have completely disjoint **Edit** lists and run in parallel in separate worktrees.
- Wave 2 (after `M2a-P1` merges): `M2a-P2` and `M2a-P3` have completely disjoint **Edit** lists and run in parallel in separate worktrees.

| Phase | Files Edited |
|---|---|
| `M2a-P1` | `src/region.rs`, `src/render/mod.rs`, `src/render/backend.rs` |
| `M2a-P2` | `src/render/gles/pipeline.rs`, `src/render/vulkan/draw.rs` |
| `M2a-P3` | `src/render/amdgpu/ioctl.rs`, `src/render/amdgpu/sync.rs`, `src/render/amdgpu/submit.rs`, `src/render/amdgpu/renderer.rs` |
| `M2a-P4` | `src/render/amdgpu/effects.rs`, `src/render/amdgpu/resources.rs`, `src/render/amdgpu/compare_tests.rs` |

---

## Phase M2a-P1 — Shared Damage/Clear Helpers & `RendererError::DeviceLost` Contract

**Goal:** Add `DamageRegion::covers_rect`, shared frame/element damage helpers in `src/render/mod.rs`, and the `RendererError::DeviceLost` variant.

**Edit:**
- `src/region.rs`
- `src/render/mod.rs`
- `src/render/backend.rs`

### Contracts & Steps

1. **Add `DamageRegion::covers_rect` (`src/region.rs`):**
   Add to `impl DamageRegion`:
   ```rust
   /// Returns true when `self` covers every pixel of `rect`. Returns false for an empty `rect`.
   pub fn covers_rect(&self, rect: RectI) -> bool {
       if rect.is_empty() {
           return false;
       }
       let mut remaining = Self::from_rect(rect);
       remaining.subtract_region(self);
       remaining.is_empty()
   }
   ```

2. **Add shared damage/clear helpers (`src/render/mod.rs`):**
   Add the following `pub(crate)` helpers (using fully qualified `crate::region::DamageRegion` / `crate::region::RectI`, no unused imports):
   ```rust
   /// Effective frame damage clipped to `target_bounds`. When `preserve_contents` is false,
   /// the entire target is cleared and must be repainted.
   pub(crate) fn effective_frame_damage(
       damage: &crate::region::DamageRegion,
       target_bounds: crate::region::RectI,
       preserve_contents: bool,
   ) -> crate::region::DamageRegion {
       if !preserve_contents {
           return crate::region::DamageRegion::from_rect(target_bounds);
       }
       let mut clipped = damage.clone();
       clipped.intersect_rect(target_bounds);
       clipped
   }

   /// True only when the target may be cleared unscissored: either contents are not preserved,
   /// or `effective_damage` actually covers every pixel of `target_bounds` (not merely its
   /// bounding box).
   pub(crate) fn should_full_clear(
       effective_damage: &crate::region::DamageRegion,
       target_bounds: crate::region::RectI,
       preserve_contents: bool,
   ) -> bool {
       !preserve_contents || effective_damage.covers_rect(target_bounds)
   }

   /// Intersect frame damage with optional target bounds, element bounds, and the element's
   /// own visible damage region. An empty `item_damage` stays empty (skipping fully occluded
   /// items) rather than expanding to `item_bounds`.
   pub(crate) fn clipped_element_damage(
       frame_damage: &crate::region::DamageRegion,
       target_bounds: Option<crate::region::RectI>,
       item_bounds: crate::region::RectI,
       item_damage: &crate::region::DamageRegion,
   ) -> crate::region::DamageRegion {
       if frame_damage.is_empty() || item_damage.is_empty() || item_bounds.is_empty() {
           return crate::region::DamageRegion::new();
       }
       let mut clipped = frame_damage.clone();
       if let Some(bounds) = target_bounds {
           clipped.intersect_rect(bounds);
       }
       clipped.intersect_rect(item_bounds);
       clipped.intersect_region(item_damage);
       clipped
   }
   ```

3. **Add `RendererError::DeviceLost` (`src/render/backend.rs`):**
   Add variant to `pub enum RendererError`:
   ```rust
   #[error("renderer device lost")]
   DeviceLost,
   ```
   (Verified: 0 exhaustive matches on `RendererError` exist in the repo; `src/capture.rs:1692` uses non-exhaustive `matches!`.)

### Tests
- `region::tests::damage_region_covers_rect_distinguishes_full_coverage_from_bounding_box`:
  - Full rect covers target -> `true`.
  - Two adjacent halves covering target -> `true`.
  - Two opposite corners `(0,0,10,10)` and `(90,90,10,10)` whose `extents()` equals `(0,0,100,100)` -> `false`.
  - Empty target rect -> `false`.
- Add `#[cfg(test)] mod tests` to `src/render/mod.rs`:
  - `render::tests::effective_frame_damage_expands_to_target_when_not_preserving_contents`: partial damage with `preserve_contents = false` returns full `target_bounds` and `should_full_clear == true`; opposite corners with `preserve_contents = true` has `should_full_clear == false` even though `extents() == Some(target_bounds)`.
  - `render::tests::clipped_element_damage_skips_empty_and_intersects_non_convex_region`: empty `item_damage` returns empty (not `item_bounds`); L-shaped `item_damage` intersected with a frame rect in the hollow corner returns empty (proving region intersection, not bounding-box intersection).

### Done when
```bash
cargo fmt -- --check
cargo test --bin tema -- region::tests render::tests render::backend::tests
```

**Commit:** `Add shared renderer damage/clear helpers and RendererError::DeviceLost`

---

## Phase M2a-P2 — Apply Shared Damage/Clear & Occlusion Semantics in GLES and Vulkan

**Goal:** Fix `4-#2` (bounding-box full clear and `!preserve_contents` partial damage) and `4-#11` (empty/region element damage) in both OpenGL ES and Vulkan using the shared `crate::render` helpers.

**Depends on:** `M2a-P1`.

**Edit:**
- `src/render/gles/pipeline.rs`
- `src/render/vulkan/draw.rs`

### Contracts & Steps

1. **OpenGL ES (`src/render/gles/pipeline.rs`):**
   - In `EglFrameBuffer::clear_damage` (`pipeline.rs:68-114`):
     Compute `let effective = crate::render::effective_frame_damage(damage, output_bounds, preserve_contents);` and replace line 91's `if !preserve_contents || clipped_damage.extents() == Some(output_bounds)` with `if crate::render::should_full_clear(&effective, output_bounds, preserve_contents)`. In the scissored loop, iterate `effective.rects()`.
   - In `EglFrameBuffer::render` (`pipeline.rs:162-214`):
     Compute `let effective_damage = self.output_bounds().map(|bounds| crate::render::effective_frame_damage(damage, bounds, preserve_contents)).unwrap_or_else(|| damage.clone());`.
     Pass `&effective_damage` to `self.clear_damage(&effective_damage, preserve_contents, ...)`, `render_linear_blend(..., &effective_damage, ...)`, and `draw.render_frame_elements_to_target(..., &effective_damage, ...)`.
   - In `GlesDraw::render_texture_elements_to_target` (`pipeline.rs:459-467`):
     Replace lines 459–467 with:
     ```rust
     let clipped_damage =
         crate::render::clipped_element_damage(damage, output_bounds, item_bounds, &item.damage);
     if clipped_damage.is_empty() {
         continue;
     }
     ```

2. **Vulkan (`src/render/vulkan/draw.rs`):**
   - In `paint` (`draw.rs:452-501`):
     After validating `target.width() > 0 && target.height() > 0`, construct `let output_bounds = RectI::new(0, 0, target.width(), target.height()).ok_or(RendererError::RenderFailed)?;` and `let effective_damage = crate::render::effective_frame_damage(frame.damage, output_bounds, frame.preserve_contents);`.
     Build `let effective_frame = RenderFrame { damage: &effective_damage, ..frame };` and pass `&effective_frame` to `prepare_linear_pass` and `append_elements`, and pass `&effective_damage` to `clear_rects`.
   - In `clear_rects` (`draw.rs:982-1005`):
     Compute `let effective = crate::render::effective_frame_damage(damage, bounds, preserve_contents);`.
     Replace line 993's `if !preserve_contents || clipped.extents() == Some(bounds)` with `if crate::render::should_full_clear(&effective, bounds, preserve_contents)`.
     Iterate `effective.rects()` in the scissored branch.
   - In `prepare_sampled` (`draw.rs:771-777`):
     Replace lines 771–777 with:
     ```rust
     let clipped =
         crate::render::clipped_element_damage(frame.damage, Some(output_bounds), item_bounds, damage);
     if clipped.is_empty() {
         return Ok(None);
     }
     ```

### Tests
- In `src/render/vulkan/draw.rs` (add `#[cfg(test)] mod tests`):
  - `render::vulkan::draw::tests::clear_rects_does_not_full_clear_disjoint_corners_with_full_extents`: constructs a minimal test `PaintedTarget` (`100×100`), passes `DamageRegion` with `(0,0,10,10)` and `(90,90,10,10)` and `preserve_contents: true`, asserts `clear_rects` returns 2 rects matching those two corners (NOT 1 full-target rect).
  - `render::vulkan::draw::tests::clear_rects_full_clears_when_region_covers_target_or_not_preserving`: passes two halves `(0,0,50,100)` + `(50,0,50,100)` with `preserve_contents: true` -> 1 full-target rect; passes `(0,0,10,10)` with `preserve_contents: false` -> 1 full-target rect.
- In `src/render/gles/pipeline.rs` (`mod tests`):
  - `render::gles::pipeline::tests::clipped_element_damage_skips_empty_and_respects_disjoint_region`: verifies empty `item.damage` yields empty (even when `frame.damage` is full) and L-shaped `item.damage` avoids the hollow corner.

### Done when
```bash
cargo fmt -- --check
cargo test --bin tema -- render::gles::pipeline::tests render::vulkan::draw::tests render::gles::smoke render::vulkan::compare
```

**Commit:** `Fix damage clear extents and empty/region element damage in GLES and Vulkan`

---

## Phase M2a-P3 — AMDGPU Damage/Clear Semantics, HDR Direct-Pass Effect Skip & `DeviceLost` Latch

**Goal:** Apply the shared damage/clear and element-damage helpers in AMDGPU, skip wasted effect elements in the HDR direct pass (`4-#9`), and implement terminal `RendererError::DeviceLost` detection and non-blocking `pending_frames` abandonment (`3-#14`).

**Depends on:** `M2a-P1`.

**Edit:**
- `src/render/amdgpu/ioctl.rs`
- `src/render/amdgpu/sync.rs`
- `src/render/amdgpu/submit.rs`
- `src/render/amdgpu/renderer.rs`

### Contracts & Steps

1. **Errno-preserving AMDGPU ioctl wrappers (`src/render/amdgpu/ioctl.rs`):**
   Add raw `io::Result` helpers alongside the existing `String`-formatting wrappers (so existing callers like `compare_tests.rs:142` need zero changes):
   ```rust
   pub(crate) fn is_device_lost_errno(errno: Option<i32>) -> bool {
       matches!(errno, Some(libc::ECANCELED | libc::ENODEV))
   }

   pub(crate) fn amdgpu_cs_raw(
       fd: RawFd,
       ctx_id: u32,
       bo_list_handle: u32,
       chunk_ptrs: &[u64],
   ) -> std::io::Result<u64> {
       let num_chunks = u32::try_from(chunk_ptrs.len())
           .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "too many AMDGPU CS chunks"))?;
       let chunks = if chunk_ptrs.is_empty() { 0 } else { chunk_ptrs.as_ptr() as u64 };
       let mut arg = AmdGpuCs {
           in_: AmdGpuCsIn { ctx_id, bo_list_handle, num_chunks, flags: 0, chunks },
       };
       unsafe { ioctl_raw(fd, DRM_IOCTL_AMDGPU_CS, &mut arg) }?;
       Ok(unsafe { arg.out.handle })
   }

   pub(crate) fn amdgpu_userq_wait_raw(fd: RawFd, arg: &mut AmdGpuUserqWait) -> std::io::Result<()> {
       unsafe { ioctl_raw(fd, DRM_IOCTL_AMDGPU_USERQ_WAIT, arg) }
   }

   pub(crate) fn amdgpu_userq_signal_raw(
       fd: RawFd,
       arg: &mut AmdGpuUserqSignal,
   ) -> std::io::Result<()> {
       unsafe { ioctl_raw(fd, DRM_IOCTL_AMDGPU_USERQ_SIGNAL, arg) }
   }
   ```
   Update existing `amdgpu_cs`, `amdgpu_userq_wait`, and `amdgpu_userq_signal` to delegate to these `*_raw` functions with `.map_err(...)`.

2. **Typed syncobj poll & wait errors (`src/render/amdgpu/sync.rs`):**
   Add:
   ```rust
   #[derive(Clone, Copy, Debug, Eq, PartialEq)]
   pub enum SyncPollStatus {
       Signaled,
       Pending,
       DeviceLost(i32),
   }

   #[derive(Clone, Debug, Eq, PartialEq)]
   pub enum SyncWaitError {
       Timeout(String),
       DeviceLost(String),
       Other(String),
   }

   impl std::fmt::Display for SyncWaitError {
       fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
           match self {
               Self::Timeout(msg) | Self::DeviceLost(msg) | Self::Other(msg) => f.write_str(msg),
           }
       }
   }
   ```
   - Add `pub fn poll_status(&self) -> SyncPollStatus` on `SyncObj`:
     - `Ok(())` -> `SyncPollStatus::Signaled`
     - `Err(err)` with `is_device_lost_errno(err.raw_os_error())` -> `SyncPollStatus::DeviceLost(err.raw_os_error().unwrap_or(libc::ECANCELED))`
     - `Err(err)` with `Some(libc::ETIME | libc::EINVAL)` -> `SyncPollStatus::Pending`
     - Any other `Err(err)` -> log warning and return `SyncPollStatus::Pending`.
   - Keep `is_signaled(&self) -> bool` delegating to `matches!(self.poll_status(), SyncPollStatus::Signaled)`.
   - Add `pub fn wait_cpu_typed(&self, timeout: Duration) -> Result<(), SyncWaitError>` on `SyncObj`:
     - `Ok(())` -> `Ok(())`
     - `Err(err)` with `err.raw_os_error() == Some(libc::ETIME)` -> `Err(SyncWaitError::Timeout(...))`
     - `Err(err)` with `is_device_lost_errno(err.raw_os_error())` -> `Err(SyncWaitError::DeviceLost(...))`
     - Other errors -> `Err(SyncWaitError::Other(...))`.
   - Keep `wait_cpu(&self, timeout: Duration) -> Result<(), String>` delegating to `self.wait_cpu_typed(timeout).map_err(|e| e.to_string())`.

3. **Non-blocking abandonment & typed submit errors (`src/render/amdgpu/submit.rs`):**
   - Add:
     ```rust
     #[derive(Clone, Debug, Eq, PartialEq)]
     pub enum SubmitError {
         DeviceLost(String),
         Timeout(String),
         Other(String),
     }

     impl std::fmt::Display for SubmitError {
         fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
             match self {
                 Self::DeviceLost(msg) | Self::Timeout(msg) | Self::Other(msg) => f.write_str(msg),
             }
         }
     }

     impl SubmitError {
         pub fn is_terminal_loss(&self) -> bool {
             matches!(self, Self::DeviceLost(_) | Self::Timeout(_))
         }
     }
     ```
   - On `PendingFrame`:
     - Add field `skip_wait_on_drop: bool` (initialized `false` in `UserqSubmitter::submit_typed` and `CsSubmitter::submit_typed`).
     - In `Drop for PendingFrame`: if `!self.skip_wait_on_drop`, run the existing `!is_signaled()` / `wait_cpu(DRAIN_WAIT_TIMEOUT)` wait (also skip waiting if `self.completion.poll_status()` is `SyncPollStatus::DeviceLost(_)`!); always `self.resources.take();`.
     - Add `pub fn poll_status(&self) -> SyncPollStatus`, `pub fn wait_cpu_typed(&self, timeout: Duration) -> Result<(), SyncWaitError>`, and:
       ```rust
       /// Release retained resources immediately without blocking on a wedged/lost GPU fence.
       pub fn abandon(mut self) {
           self.skip_wait_on_drop = true;
           self.resources.take();
       }
       ```
   - On `UserqSubmitter`:
     - Add field `lost: bool` (initialized `false`).
     - In `Drop for UserqSubmitter`: if `!self.lost`, call `wait_user_fence(..., DRAIN_WAIT_TIMEOUT)`; always call `amdgpu_userq_free` (logging on error).
     - Add `pub fn mark_lost(&mut self)` on `QueueSubmitter` (sets `userq.lost = true` for `Userq`, no-op for `Cs`).
     - Implement `submit_typed(&mut self, request: &SubmitRequest<'_>, retained: Box<dyn Any>) -> Result<PendingFrame, SubmitError>` on `QueueSubmitter`, `UserqSubmitter`, and `CsSubmitter`:
       - At the top of `UserqSubmitter::submit_typed`, return `Err(SubmitError::DeviceLost("AMDGPU USERQ already lost".to_string()))` immediately if `self.lost`.
       - Replace the unused `amdgpu_cs`, `amdgpu_userq_wait`, `amdgpu_userq_signal` imports in `submit.rs` with `amdgpu_cs_raw`, `amdgpu_userq_wait_raw`, `amdgpu_userq_signal_raw`, and `is_device_lost_errno`.
       - Map `Result<_, String>` helpers (`validate_submit_request`, `SyncObj::new`, `build_userq_wait_args`, `build_userq_signal_args`, and `CsSubmitter`'s `u32::try_from` length checks) via `.map_err(SubmitError::Other)?`.
       - On BOTH `amdgpu_userq_wait_raw` calls (`submit.rs:537` and `545`): if `is_device_lost_errno(err.raw_os_error())`, set `self.lost = true` and return `Err(SubmitError::DeviceLost(...))`; otherwise return `Err(SubmitError::Other(...))`.
       - In `UserqSubmitter::wait_ring_space`: on timeout, set `self.lost = true` (at the `submit_typed` caller) and return `Err(SubmitError::Timeout(...))`.
       - In `UserqSubmitter::submit_typed`: when `amdgpu_userq_signal_raw` fails with `is_device_lost_errno`, set `self.lost = true` and return `Err(SubmitError::DeviceLost(...))` immediately **without** blocking for `DRAIN_WAIT_TIMEOUT` in `wait_user_fence`! For non-device-lost signal errors, keep the existing `wait_user_fence` fallback — and if `wait_user_fence` itself fails/times out, set `self.lost = true` and return `Err(SubmitError::Timeout(...))` (the queue is wedged).
       - In `CsSubmitter::submit_typed`: call `amdgpu_cs_raw`; if `is_device_lost_errno(err.raw_os_error())`, return `Err(SubmitError::DeviceLost(...))`, else `Err(SubmitError::Other(...))`.
     - Add a test-only constructor on `PendingFrame`:
       ```rust
       #[cfg(test)]
       pub(crate) fn from_syncobj_for_test(completion: SyncObj) -> Self {
           Self { completion, resources: None, skip_wait_on_drop: false }
       }
       ```
     - Keep `pub fn submit(&mut self, request: &SubmitRequest<'_>, retained: Box<dyn Any>) -> Result<PendingFrame, String>` delegating to `self.submit_typed(request, retained).map_err(|e| e.to_string())` (zero changes needed in `shaders_basic.rs` or existing tests).

4. **AMDGPU damage/clear (`4-#2`, `4-#11`), HDR direct-pass effect skip (`4-#9`), and `DeviceLost` latch (`3-#14`) (`src/render/amdgpu/renderer.rs`):**
   - **Device-lost latch & clean `pending_frames` release:**
     - Add `device_lost: bool` (initialized `false`) to `AmdGpuRenderer`.
     - Add helper:
       ```rust
       fn mark_device_lost(&mut self, reason: &str) {
           if !self.device_lost {
               log::error!("amdgpu renderer device lost: {reason}");
               self.device_lost = true;
           }
           self.ctx.submitter.mark_lost();
           self.pending_acquires.clear();
           for frame in self.pending_frames.drain(..) {
               frame.abandon();
           }
       }

       fn ensure_not_lost(&self) -> Result<(), RendererError> {
           if self.device_lost {
               Err(RendererError::DeviceLost)
           } else {
               Ok(())
           }
       }
       ```
     - Update `Drop for AmdGpuRenderer`:
       ```rust
       impl Drop for AmdGpuRenderer {
           fn drop(&mut self) {
               let mut lost = self.device_lost;
               for frame in self.pending_frames.drain(..) {
                   if lost {
                       frame.abandon();
                       continue;
                   }
                   if let Err(err) = frame.wait_cpu_typed(DROP_WAIT_TIMEOUT) {
                       log::warn!("amdgpu renderer drop wait failed: {err}");
                       if matches!(err, SyncWaitError::DeviceLost(_) | SyncWaitError::Timeout(_)) {
                           lost = true;
                       }
                       frame.abandon();
                   }
               }
               if lost {
                   self.ctx.submitter.mark_lost();
               }
           }
       }
       ```
       (Iterates the entire drained `pending_frames` without `break` so no remaining frame blocks in `PendingFrame::drop`, and marks `submitter` lost so `UserqSubmitter::drop` skips `wait_user_fence`.)
     - Update `reap(&mut self)`:
       ```rust
       fn reap(&mut self) {
           let mut lost_errno = None;
           self.pending_frames.retain(|frame| match frame.poll_status() {
               SyncPollStatus::Signaled => false,
               SyncPollStatus::Pending => true,
               SyncPollStatus::DeviceLost(errno) => {
                   lost_errno.get_or_insert(errno);
                   true
               }
           });
           if let Some(errno) = lost_errno {
               self.mark_device_lost(&format!("syncobj poll errno={errno}"));
           }
       }
       ```
       (Keeping `DeviceLost` frames in `retain` avoids dropping them inside `retain` before `mark_device_lost` abandons every frame.)
     - In `submit_pm4_with_sync`: call `self.ctx.submitter.submit_typed(...)`. If `Err(e)` where `e.is_terminal_loss()`, call `self.mark_device_lost(&e.to_string())` and return `Err(RendererError::DeviceLost)`; otherwise log warning and return `Err(err)`.
     - In `render` (both `BlockingFinishFallback` and `ExplicitInFence` export-fallback `wait_cpu`) and `readback` (`pending_frame.wait_cpu`): use `pending.wait_cpu_typed(SYNC_WAIT_TIMEOUT)`. On `Err(SyncWaitError::DeviceLost(msg) | SyncWaitError::Timeout(msg))`, call `pending.abandon()`, `self.mark_device_lost(&msg)`, and return `Err(RendererError::DeviceLost)`.
     - At the entry of `import_dmabuf`, `import_shm`, `upload_rgba`, `import_output_target`, `create_offscreen_target`, `render`, `readback`, `capture_transparent`, `wait_acquire`, and `wait_fence`: check `self.ensure_not_lost()?;` (and after `self.reap()` in methods that call `reap()`, re-check `self.ensure_not_lost()?;`). Note: in `render`, check `self.ensure_not_lost()?;` right after `self.reap()` so `pending_acquires` is already cleared if lost.
   - **Shared damage/clear semantics (`4-#2`, `4-#11`):**
     - In `compute_clear_scissors` (`renderer.rs:941-962`): compute `let effective = crate::render::effective_frame_damage(damage, output_bounds, preserve_contents);` and use `crate::render::should_full_clear(&effective, output_bounds, preserve_contents)` instead of `!preserve_contents || clear_clipped.extents() == Some(output_bounds)`. Iterate `effective.rects()` in the scissored branch.
     - In `AmdGpuRenderer::render` (`renderer.rs:364-543`): compute `let effective_damage = crate::render::effective_frame_damage(frame.damage, output_bounds, frame.preserve_contents);` once after `output_bounds` and use `&effective_damage` everywhere in `render` (`compute_clear_scissors`, `blend_damage`, `direct_damage`, `elided_frame`, and the non-linear-blend `RenderFrame { damage: &effective_damage, ..frame }`).
     - In `prepare_and_emit_pass` (`renderer.rs:1044-1050`): replace lines 1044–1050 with:
       ```rust
       let elem_clipped = crate::render::clipped_element_damage(
           pass_frame.damage,
           Some(output_bounds),
           item_bounds,
           &element.damage,
       );
       if elem_clipped.is_empty() {
           continue;
       }
       ```
   - **Skip wasted effects in the HDR direct pass (`4-#9`):**
     - Add `skip_effects: bool` parameter to `prepare_and_emit_pass`.
     - Pass `true` at the HDR direct pass call site (line 447), and `false` at the HDR blend pass (line 423), elided pass (line 518), and non-linear-blend pass (line 531).
     - In `prepare_and_emit_pass` at line 1134:
       ```rust
       FrameElement::Effect { .. } if skip_effects => {}
       FrameElement::Effect { element, .. } => { ... }
       ```

### Tests
- In `src/render/amdgpu/renderer.rs` (`mod tests`):
  - `render::amdgpu::renderer::tests::compute_clear_scissors_respects_disjoint_corners_and_preserve_contents`:
    - Disjoint corners `(0,0,10,10)` + `(90,90,10,10)` on `100×100` with `preserve_contents = true` -> 2 corner scissors (NOT 1 full-target scissor).
    - Two halves covering `100×100` with `preserve_contents = true` -> 1 full-target scissor.
    - Partial `(0,0,10,10)` with `preserve_contents = false` -> 1 full-target scissor.
  - `render::amdgpu::renderer::tests::device_lost_latch_rejects_operations_and_abandons_pending_without_blocking`: gated on `open_test_navi31()`, constructs `AmdGpuRenderer`, creates an unsignaled `SyncObj::new(&renderer.ctx.device, false)` wrapped via `PendingFrame::from_syncobj_for_test` and pushes it into `renderer.pending_frames`, records `Instant::now()`, calls `renderer.mark_device_lost("test loss")`, asserts `renderer.pending_frames.is_empty()`, verifies `upload_rgba` / `create_offscreen_target` / `wait_acquire` return `Err(RendererError::DeviceLost)`, drops `renderer`, and asserts total elapsed time is well below `DRAIN_WAIT_TIMEOUT` (e.g., `< Duration::from_millis(500)`).
  - `render::amdgpu::renderer::tests::prepare_and_emit_pass_skips_effects_in_hdr_direct_pass`: gated on `open_test_navi31()`, constructs `AmdGpuRenderer` and an offscreen target, builds a recipe containing an `EffectElement::WindowBlurBackdrop` (plus full-target damage), calls `prepare_and_emit_pass(..., clear_scissors: &[], ..., skip_effects: true)` into a fresh `Pm4Builder` and `FrameResources`, and asserts `resources.scratch_bos.is_empty()` and `resources.ubo_bos.is_empty()` (confirming no blur scratch BOs or effect UBOs are allocated when `skip_effects` is `true`), plus a control call with `skip_effects: false` asserting `!resources.scratch_bos.is_empty() && !resources.ubo_bos.is_empty()`.
- In `src/render/amdgpu/submit.rs` (`mod tests`):
  - `render::amdgpu::submit::tests::submit_error_classifies_terminal_loss_and_errno`: verifies `is_device_lost_errno(Some(libc::ECANCELED))` and `Some(libc::ENODEV)` are `true`, `Some(libc::EINVAL)` / `Some(libc::ETIME)` / `None` are `false`, and `SubmitError::DeviceLost` / `Timeout` have `is_terminal_loss() == true` while `Other` is `false`.

### Done when
```bash
cargo fmt -- --check
cargo test --bin tema -- render::amdgpu::ioctl:: render::amdgpu::sync:: render::amdgpu::submit:: render::amdgpu::renderer::tests render::amdgpu::compare_tests::live_compare_vulkan_linear_blend_hdr_and_effects
```

**Commit:** `Apply shared damage/clear semantics, HDR direct-pass effect skip, and DeviceLost in AMDGPU`

---

## Phase M2a-P4 — AMDGPU Parity Fixes (Blur Padding & `Normal` Orientation, SHM Stride, Odd YUV)

**Goal:** Fix AMDGPU `SurfaceBlurBackdrop` padding/clamping (`3-#16`), `Normal`-transform blur orientation (`3-#17`), legal non-bpp-aligned SHM strides (`3-#18`), and odd-dimension NV12/P010 dma-buf imports (`4-#15e`), and update affected AMDGPU tests.

**Edit:**
- `src/render/amdgpu/effects.rs`
- `src/render/amdgpu/resources.rs`
- `src/render/amdgpu/compare_tests.rs`

### Contracts & Steps

1. **Padded & reference-clamped `SurfaceBlurBackdrop` (`3-#16`, `src/render/amdgpu/effects.rs`):**
   - Generalize `blur_snapshot_bounds` (lines 206–220) or add a helper `blur_snapshot_bounds_for_rect(target_w: i32, target_h: i32, reference: Option<(i32, i32)>, rect: RectI, style: BlurVisualStyle) -> Option<RectI>` that computes:
     ```rust
     let (reference_width, reference_height) = reference.unwrap_or((target_w, target_h));
     let reference_bounds = RectI::new(0, 0, reference_width, reference_height)?;
     let target_bounds = RectI::new(0, 0, target_w, target_h)?;
     let padded = padded_blur_rect(rect, style)?;
     padded
         .intersection(reference_bounds)?
         .intersection(target_bounds)
     ```
     Have `blur_snapshot_bounds` delegate to `blur_snapshot_bounds_for_rect(..., clip.outer_rect, style)` (preserving the existing `blur_snapshot_bounds` signature used by tests).
   - Update `surviving_surface_blur_rects` (`effects.rs:567-590`) to accept `style: BlurVisualStyle` and compute:
     ```rust
     let Some(bounds) =
         blur_snapshot_bounds_for_rect(target_w, target_h, frame.blur_reference, region.bounds, style)
     else {
         return None;
     };
     ```
     Intersect each `rect` in `region.rects` with `region.bounds` and `bounds` (`let Some(rect) = rect.intersection(region.bounds).and_then(|r| r.intersection(bounds)) else { continue; };`) so every surviving rect stays clipped to both `region.bounds` and the valid padded/clamped snapshot extent `bounds` passed to `blur_source_transform(bounds, rect)`.
   - Pass `style` from `prepare_surface_blur` (`effects.rs:605`) and from the unit test (`effects.rs:894`).

2. **Fix `Normal`-transform blur orientation (`3-#17`, `src/render/amdgpu/effects.rs`):**
   - Move `OutputPresentationTransform` import from `#[cfg(test)] mod tests` (`effects.rs:813`) to the file-top `crate::transform::{..., OutputPresentationTransform}` import (`effects.rs:17`) so there is no unused/duplicate import warning.
   - In `prepare_blur_common` (`effects.rs:442-456`):
     Normalize `input` into top-down orientation (`v = 0` = logical top, `v = 1` = logical bottom) during the copy pass, and run the separable H/V blur passes without flipping:
     ```rust
     let (tex_c1_y, tex_c2_y) = match frame.presentation_transform {
         OutputPresentationTransform::FlipY => {
             (copy_rect.height as f32 / th as f32, copy_rect.y as f32 / th as f32)
         }
         OutputPresentationTransform::Normal => (
             -(copy_rect.height as f32) / th as f32,
             (copy_rect.y + copy_rect.height) as f32 / th as f32,
         ),
     };
     let copy_quad_ubo = QuadVertexUniforms {
         transform_c0: [2.0, 0.0, 0.0, 0.0],
         transform_c1: [0.0, 2.0, 0.0, 0.0],
         transform_c2: [-1.0, -1.0, 0.0, 0.0],
         tex_c0: [copy_rect.width as f32 / tw as f32, 0.0, 0.0, 0.0],
         tex_c1: [0.0, tex_c1_y, 0.0, 0.0],
         tex_c2: [copy_rect.x as f32 / tw as f32, tex_c2_y, 0.0, 0.0],
         item_size: [copy_rect.width as f32, copy_rect.height as f32, 0.0, 0.0],
     };
     let copy_quad_ubo_va = upload_quad_ubo_with_va(ctx, &copy_quad_ubo, ubo_bos, "blur copy quad")?;

     let blur_proj = output_projection(bw as f32, bh as f32, OutputPresentationTransform::FlipY);
     let pass_quad_ubo =
         make_quad_uniforms(0.0, 0.0, bw as f32, bh as f32, blur_proj, Mat3::identity());
     ```

3. **Legal non-bpp-aligned SHM strides (`3-#18`, `src/render/amdgpu/resources.rs`):**
   - In `checked_rows` (`resources.rs:955`): change `if stride < row_bytes || stride % bpp != 0` to `if stride < row_bytes`.
   - Update the existing unit test assertion at `resources.rs:1489` (which previously expected `checked_rows(4, 4, 18, 4, 100)` to fail) to assert `Ok((4, 4, 16))`, plus verify `checked_rows(4, 4, 18, 4, 71) == Err(RendererError::UploadFailed)` and `checked_rows(4, 4, 18, 4, 72) == Ok((4, 4, 16))`.

4. **Odd-dimension NV12/P010 dma-buf imports (`4-#15e`, `src/render/amdgpu/resources.rs`):**
   - In `import_yuv_dmabuf_texture` (`resources.rs:490-496`):
     ```rust
     if source.width <= 0 || source.height <= 0 {
         return Err(RendererError::UnsupportedFormat);
     }
     let w = source.width as u32;
     let h = source.height as u32;
     if w > GFX11_MAX_DIM || h > GFX11_MAX_DIM {
         return Err(RendererError::UnsupportedFormat);
     }
     let cw = w.div_ceil(2);
     let ch = h.div_ceil(2);
     ```
   - Update test helper `make_test_linear_yuv_dmabuf` (`resources.rs:1287-1312`) to allow odd `width`/`height` and compute `let cw = width.div_ceil(2); let ch = height.div_ceil(2);`.
   - Update `resources_reject_unaligned_dmabuf_nonlinear_and_foreign_device` (`resources.rs:1699-1717`): remove the `(63, 64, ...)` and `(64, 63, ...)` rejection cases (keeping wrong plane count `(64, 64, 1 plane)` and unaligned chroma offset/stride checks), and add live odd-dimension NV12 & P010 import tests (using `alloc_exportable_gtt_bo` / `make_test_linear_yuv_dmabuf` with e.g. `63×65`, verifying `Ok` and `texture.surface.width == 63`, `texture.surface.height == 65`, `texture.yuv_size == [63.0, 65.0]`).

5. **Update cross-backend blur comparison test for AMDGPU's fixed `3-#16` & `3-#17` (`src/render/amdgpu/compare_tests.rs:2504-2583`):**
   - Because Vulkan's matching `3-#16` and `3-#17` fixes land in `M2b` (next milestone), `live_compare_vulkan_window_and_surface_blur_backdrops` currently compares AMDGPU pixel-for-pixel against Vulkan's unfixed `Normal` blur and unpadded `SurfaceBlurBackdrop`.
   - Update lines 2504–2527:
     - For `FlipY`, keep the exact `assert_pixels_close("WindowBlurBackdrop 2-pass blur_ref FlipY", &amd_flipy, &vk_flipy, 3)`.
     - For `Normal`, assert that `amd_normal` matches `amd_flipy` vertically flipped row-by-row (`row y` of `amd_normal` matches `row (12 - 1 - y)` of `amd_flipy` within tolerance `<= 1`), with a comment noting Vulkan's `Normal` blur is fixed in `M2b` (matching the existing convention at `compare_tests.rs:3678`).
   - Update lines 2539–2582 (`SurfaceBlurBackdrop`):
     - Do **not** compare `amd_surface` pixel-for-pixel against `vk_surface` yet (even interior pixels like `x = 1` sample `x = 7` via the `3.23 * radius` Gaussian tap, differing by ~18 from unpadded Vulkan; note in a comment that full Vulkan parity resumes in `M2b` once Vulkan pads `SurfaceBlurBackdrop`).
     - Keep `assert_eq!(pixel(&amd_surface, 8, 2, 0), &[255, 0, 0, 255])` (gap preserved), `assert_ne!(pixel(&amd_surface, 8, 0, 0), &[255, 0, 0, 255])` (left rect blurred), and verify the padded right edge pulls `x = 7`'s `[0, 0, 255, 255]` stripe into `x = 6` significantly more than unpadded Vulkan: `assert!(pixel(&amd_surface, 8, 6, 0)[2] > pixel(&vk_surface, 8, 6, 0)[2], ...)` (for both opaque and translucent alpha).

### Tests
- `render::amdgpu::effects::tests::effects_mask_uniforms_and_blur_bounds_match_spec` (updated with `style` arg, plus explicit assertion that `surviving_surface_blur_rects` pads `region.bounds` by blur radius and clamps to `blur_reference` & target bounds).
- `render::amdgpu::resources::tests::resources_checked_rows_accepts_non_bpp_aligned_stride` (or updated assertion in existing `resources` tests covering non-bpp-aligned SHM stride + live `import_shm` with stride `width * 4 + 2`).
- `render::amdgpu::resources::tests::odd_dimension_yuv_dmabuf_imports_cleanly` (live Navi 31 NV12 + P010 `63×65` import).
- `render::amdgpu::compare_tests::live_compare_vulkan_window_and_surface_blur_backdrops` (verifies `Normal` blur vertical symmetry vs `FlipY` and padded `SurfaceBlurBackdrop` right-edge bleed).

### Done when
```bash
cargo fmt -- --check
cargo test --bin tema -- render::amdgpu::effects:: render::amdgpu::resources:: render::amdgpu::compare_tests::live_compare_vulkan_window_and_surface_blur_backdrops
```

**Commit:** `Fix AMDGPU blur padding/orientation, non-bpp SHM strides, and odd YUV dimensions`
