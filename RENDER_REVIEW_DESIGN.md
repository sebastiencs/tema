# Rendering Pipeline Review — Design Doc

## Context & Why a Design Doc (Not One Huge Plan)

The eight reports in `RENDER_REVIEW/` (written against `wip` at `4f2f61f` and re-verified against `wip` at `f28f49e`, after merging `review-fixes-v2` and PR #2 `amdgpu-renderer`) identify **~104 still-open findings** across frame submission, scene planning, Vulkan, OpenGL ES/GBM, scheduling/cursor, color/HDR, animations, and KMS discovery — plus **cross-cutting parity findings that also apply to the new AMDGPU backend**. (One finding, `4-#14` GBM linear modifier allocation, is already fixed by PR #2; four KMS findings `8-#1`, `8-#2`, `8-#3`, `8-#10` are partially fixed by recent hotplug/startup commits with specific remaining gaps.)

Putting ~104 fixes into one monolithic plan would fail for three reasons:
1. **Latent-bug masking:** Turning partial damage tracking back on (`1-#1`, `2-#1`, `2-#5`) before fixing the masked renderer clear/occlusion bugs (`4-#2`, `4-#11`) and scene/animation damage bugs (`2-#4`, `1-#6`, `2-#3`, `7-#12`) immediately turns hidden bugs into visible corruption across all three renderers.
2. **Stale contracts:** Several areas touch shared contracts (the renderer trait, explicit sync waiting, DRM pipeline submission state, and the frame clock). Drafting phase-level details upfront for later areas before earlier milestones compile would force guesswork against code that has not been written yet.
3. **Reviewability & blast radius:** Keeping each milestone to one cohesive capability (~3–6 phases, one plan drafted just before that milestone starts) keeps cold reviews thorough and every merged milestone independently verified.

Accordingly, this design doc settles the cross-cutting architecture, contracts, decisions, and milestone order once. Each milestone gets its own plan drafted from the compiled codebase right before it starts.

---

## Goals

- Eliminate every compositor crash, abort, stack overflow, infinite loop, GPU use-after-free, fd leak, main-thread hang, and 49.7-day timebase freeze in the rendering, scheduling, and KMS subsystems.
- Make partial damage tracking genuinely active and visually artifact-free across all three renderer backends (OpenGL ES, Vulkan, AMDGPU), including with borders, rounding, shadows, blur, translucency, animations, hardware cursors, and multiple outputs.
- Make KMS submission, flip tracking, cursor plane recovery, explicit sync, and frame scheduling resilient to transient commit errors, slow/wedged fences, power transitions, device loss, and VT switches.
- Complete KMS discovery, per-format modifier handling, multi-CRTC VT restore, and runtime hotplug edge cases (including 0-connector startup GPUs and shared planes).
- Make color management, HDR signalling, tone mapping, and non-surface element conversion accurate across all three renderers and across VT/config transitions.
- Fix animation pose lag, multi-GPU snapshot lifetimes, timing accuracy, and visual glitches.
- Remove severe per-frame CPU/GPU allocation and upload churn (especially SHM re-upload, per-quad UBOs, and per-frame blur targets) across all three renderers.

## Non-Goals

- **No structural split of the monolithic DRM module** in this initiative. Splitting it into half a dozen submodules is a large behavior-preserving refactor that should live in its own dedicated refactor milestone, separate from behavioral fixes.
- **No 90°/180°/270° rotated output rendering (`panel orientation` transforms):** Output presentation currently only supports `Normal` and `FlipY`, and output management rejects non-zero transforms. Implementing full rotated-output rendering (swapped logical/physical dimensions, rotated damage/scissors/cursors/input/capture, scanout gating) is a separate multi-milestone feature; M5a only reads/logs the connector `panel orientation` metadata without claiming rotated rendering.
- **No protocol additions** beyond fixing compliance gaps in existing protocols (explicit sync direct scanout, per-output frame callbacks, presentation feedback, buffer releases, lock-surface cursors).
- **No capture pipeline redesign** (the `RENDER_REVIEW` explicitly excluded the capture subsystem except for its immediate post-render readback/blur bounds).
- **No changes to `AMDGPU_USERQ` kernel enablement** or new GFX hardware generations.

---

## Architecture & Cross-Cutting Contracts

The rendering stack splits into six interacting layers, each with explicit contracts that the milestones establish and preserve:

```text
  Wayland Surfaces & Animations  ──►  Scene Builder & Render Planner
                                             │
                                  (Frame plan + damage + sync)
                                             ▼
                                   Renderer Backends (3)
                              [ OpenGL ES | Vulkan | AMDGPU ]
                                             │
                                  (Scanout buffer + render fence)
                                             ▼
                    Output Scheduler ◄──► Output Pipeline & KMS Commit ◄──► KMS Discovery / Hotplug
```

### 1. Timebase, Input Bounds & Explicit Sync
- **Wrapping millisecond clock:** All Wayland, cursor, capture, and presentation millisecond timestamps derive from one shared monotonic clock helper wrapping modulo $2^{32}$, matching the Wayland wire specification (never saturating at `u32::MAX`).
- **Bounded client tree depth & arithmetic:** Surface subsurface/popup nesting depth is bounded at protocol attachment and traversal time (preventing stack-overflow crashes), and logical-size derivation uses overflow-safe arithmetic.
- **Bounded CPU fence waits:** Any main-thread wait on a client or GPU sync-file / fence has a finite timeout (never `poll(-1)` or `u64::MAX`), and Vulkan targets retire asynchronously rather than calling unbounded `vkDeviceWaitIdle` in `Drop`. A timed-out or broken wait returns a recoverable error rather than freezing the compositor.
- **Signaled-only explicit-sync readiness:** Explicit-sync commit-queue readiness waits for actual fence signaling (never `WAIT_AVAILABLE`), matching implicit-sync readiness so an unsignaled client cannot stall the compositor GPU queue or trigger flip watchdogs. Forced commits (after acquire timeout) may still carry an unsignaled acquire into GPU-side `wait_acquire` or direct-scanout `IN_FENCE_FD`, so downstream explicit-sync paths remain necessary and intact.

### 2. Uniform Renderer Backend Contract (GLES, Vulkan, AMDGPU)
All three backends implement the same observable rendering semantics:
- **Damage & Clear Contract:**
  - Clearing the target unscissored is allowed **only** when the damage region actually covers the entire target bounds (never merely when its bounding box equals the target bounds).
  - When `preserve_contents` is false, the effective draw damage covers the full target bounds so untouched regions are never left cleared to background color.
  - Elements whose visible damage region is empty are skipped (never expanded to full element bounds), and clipped draws intersect against the full damage region rather than a single bounding box.
- **Color & Effect Contract:**
  - Non-surface elements (cursors, closing snapshots, lock blank, background clear) go through the same sRGB-to-output color transform as normal surfaces when rendering to non-sRGB or HDR outputs.
  - Shader-variant identity checks compare full transfer-function parameters (e.g. power exponent, black level), not only discriminant IDs, across GLES, Vulkan, and AMDGPU's shader compiler.
  - HDR tone mapping decouples the linear encoding span from the display's actual peak luminance ceiling across CPU math, GLSL, and AMDGPU's Wave32 ICtCp shader compiler.
  - Effect colors (borders, shadows, dim overlays) stay in floating point into the renderer rather than quantizing to 8-bit before linear blending.
  - Blur scratch targets match the active render pass format (including FP16 in linear-blend HDR and 10-bit), clamp snapshot bounds to the intersection of target and reference bounds, pad surface-blur snapshots by blur radius, respect presentation transform orientation, skip allocation and execution when disjoint from frame damage across all three backends, and never run wasted blur passes in the HDR direct pass (since visible effect pixels route to the linear-blend pass).
  - PQ decoding clamps its denominator away from zero/negative values across CPU math and GLSL (AMDGPU's shader compiler already clamps it).
- **SHM, Sync, Multi-GPU Drop & Device-Loss Contract:**
  - Legal `wl_shm` strides (not necessarily multiples of `bytes_per_pixel`) are accepted by all three backends.
  - Odd-dimension NV12/P010 chroma plane sizing is handled uniformly across GLES and AMDGPU (matching Vulkan).
  - GLES binds/samples external-only dma-bufs via `TEXTURE_EXTERNAL_OES` and `samplerExternalOES` shader variants rather than forcing `TEXTURE_2D` (per D14), and binds the owning EGL context when dropping GL resources (per D15).
  - SHM textures are cached by buffer identity/commit generation with damage-aware partial upload across all three backends; Vulkan stages SHM uploads into a per-renderer pending upload queue recorded at the start of the next `render` command buffer (flushed synchronously for `capture_transparent` / readback, superseded on back-to-back updates, and discarded cleanly if dropped before `render`, per D18).
  - Dma-buf textures use a bounded-LRU strong cache plus explicit buffer-destroy invalidation on `Renderer` (with GLES binding its owning context before eviction, per D17).
  - Explicit-sync surfaces signal that their acquire sync is already handled so Vulkan and AMDGPU skip redundant implicit `DMA_BUF_SYNC_READ` kernel ioctls.
  - `wait_fence` has uniform CPU-blocking semantics (with bounded timeout) across all three backends.
  - **Terminal `RendererError::DeviceLost` contract (per D13):**
    - *Renderer side:* Vulkan latches `device_lost` on `VK_ERROR_DEVICE_LOST` or persistent fence wait failure; AMDGPU latches `device_lost` on terminal CS/USERQ loss (`ECANCELED`, `ENODEV`, or persistent queue timeout); GLES maps `EGL_CONTEXT_LOST` to `RendererError::DeviceLost`. Each backend releases its own internal `pending_frames` cleanly without blocking on dead fences.
    - *DRM / Udev side:* When `render_output` returns `RendererError::DeviceLost`, DRM halts retries on that backend and delegates removal to `Udev`'s existing backend-removal path (keeping any remaining GPUs active, and requesting graceful session exit only if no active outputs remain).

### 3. KMS Submission, Flip Tracking & Cursor Recovery
- **Render failure aborts submission:** A failed render pass returns an error; the compositor never commits a stale/partial framebuffer, never runs capture on it, never resolves buffer releases for it, and preserves `force_full_redraw`.
- **Submission-tagged flip ownership:** Every KMS atomic commit carries a monotonic submission token via a local tagged atomic-commit wrapper calling the kernel atomic ioctl with `user_data` (per D12); page-flip events match by `(crtc, submission_token)`.
- **Non-destructive watchdog & rollback:** A flip watchdog timeout does not prematurely drop kernel-owned framebuffers, cursor slot references, or deferred buffer releases while the kernel may still be scanning them out; it triggers recovery/quiesce safely without issuing `RMFB` on live scanout buffers.
- **Recoverable hardware cursor:** Transient atomic commit failures never permanently destroy the output's cursor plane slots; cursor plane allocation is preserved across backoff and recreated lazily if lost.
- **Leak-free property blobs & staged modesets:** Every temporary KMS property blob (`FB_DAMAGE_CLIPS`, gamma LUT, HDR metadata) is owned with guaranteed cleanup on error paths. Re-staging a mode preserves still-live retired buffers until the new modeset commits, and failed modesets roll back cleanly.

### 4. Scheduler, Frame Clock & Client Lifecycle
- **No-damage throttling:** `NoPresent` frames do not fire `wl_callback.done` immediately in a tight loop; callbacks wait for the next output vblank cadence (or frame clock advance), eliminating 100% CPU client spin loops.
- **Decaying commit-cost budget:** The scheduler's submit budget measures actual render+commit CPU/GPU submission cost with decay, rather than taking a monotonic max of vblank slack (`present - submitted_at`), keeping `WaitUntil` scheduling effective and avoiding +1 frame latency.
- **Safe timers & error backoff:** One-shot timerfd expirations clamp past-due deadlines to a 1 ns floor (never `Duration::ZERO`, which disarms timerfd; must land before or with the budget fix). Failed atomic commits back off exponentially instead of retrying immediately.
- **Refcounted output-independent buffer release & per-output callbacks:** Buffer releases and explicit-sync release points are owned by refcounted release tokens held by any active output's on-screen/in-flight/displayed frame. When a surface replaces or destroys a buffer (even on a hidden workspace, off-output, or VT-away), dropping the surface's reference resolves release immediately if no output holds a token, and otherwise resolves automatically when the last output finishes scanning out that buffer — eliminating both hidden-client deadlocks and multi-output premature releases. Frame callbacks are taken at plan time and scoped to the surface's primary/presented output.
- **Lock-screen cursor:** Protected/locked sessions render the compositor's default cursor over mapped lock surfaces unless the session-lock client explicitly hides it with `wl_pointer.set_cursor(serial, None)` or installs its own cursor; desktop client cursors never leak, and no cursor is drawn when abandoned/red-screened or without lock-surface pointer focus.

### 5. Damage Tracking, Multi-Output Scene Planning & Direct Scanout
- **Unaccumulated damage history:** Per-output damage history records each frame's *own* new damage, not the already age-accumulated damage, so buffer-age accumulation shrinks back down after a full frame.
- **Cursor-invariant scene diff & prior-frame effect diff:** Hardware-cursor movement never pollutes the composited scene list used for restack diffing. The output pipeline retains prior-frame effect descriptors (bounds + visual parameters) and diffs old vs. new effects on every frame, adding `old_bounds ∪ new_bounds` to damage whenever an effect is added, removed, or changes color, alpha, radius, or blur region.
- **Feedback-free scoped effect & blur damage:** Borders, rounding, and shadows expand damage locally and preserve contents rather than forcing `preserve_contents = false` full-output redraws. Because all three renderers sample blur backdrops from the same target framebuffer they composite onto, blur backdrop expansion runs **after** buffer-age accumulation and iterates to a **fixed point** across overlapping blur elements: any damage intersecting a blur element expands backdrop-repaint damage to that blur's full padded backdrop bounds (and occlusion never culls backdrop items inside an active blur's padded bounds), so partial redraws never re-blur previously composited foreground+blur pixels; when damage is disjoint from a blur element, blur execution is skipped and contents are preserved.
- **Complete animation damage:** Alpha-only animation changes damage the active posed bounds (not logical bounds), and pose-change damage covers attached popups and subsurfaces outside the frame rect.
- **Per-output surface damage & deferred feedback:** Surface damage is tracked per output, and presentation feedbacks are taken only after culling and texture import succeed.
- **Occlusion-aware direct scanout & fullscreen layering:** By default (configurable via `config.toml`), any mapped fullscreen window on an output suppresses `Top`-layer surfaces (e.g. bars) while `Overlay`-layer surfaces remain above (per D9); fully occluded items beneath an opaque item (such as `Background`/`Bottom` wallpapers) are culled before scanout eligibility, while direct-scanout eligibility separately requires opacity. Explicit-sync `TimelinePoint` acquires are converted to a `SyncFile` for `IN_FENCE_FD`, and KMS framebuffers are cached per dma-buf with rejection backoff.

### 6. KMS Discovery, Color Lifecycle & Animations
- **Safe, multi-CRTC KMS enumeration & restore:** Enumeration never panics on unknown kernel fourccs, bit-63 format modifiers, or ioctl errors. Each scanout format uses its own plane modifier list. Planes are claimed globally per CRTC. Startup verifies inherited CRTC modes and cleans unused CRTCs/overlays. GPUs with zero monitors at startup stay open for later hotplug. Hotplug and resume compare full mode timings (distinguishing interlaced/doublescan modes), and VT restore handles conflicting CRTC routes atomically without leaving zombie outputs.
- **Complete KMS color property lifecycle:** HDR infoframe blobs invalidate on payload change; VT restore re-programs HDR, gamma, and CTM; startup normalizes SDR signalling; exit resets color/VRR/`max bpc` properties reliably while pause-time resets are best-effort (ignoring `EACCES` without blocking `DevicePauseQuiesced` when logind has already revoked master); runtime SDR→HDR enable reallocates staged 10-bit scanout buffers and validates with `TEST_ONLY` (per D16), falling back cleanly to SDR on `EINVAL`; HDR requires ≥10-bit scanout.
- **Low-latency, device-scoped animations:** Interactive move/resize (`Warp`) goals apply before the frame is built (zero extra-frame lag); closing snapshots are scoped to their DRM device and purged on backend removal; orphaned animations advance/prune cleanly; progress samples at scheduler `target_present`; workspace `fade` applies no horizontal slide; animation speed is bounded.

---

## Decisions & Trade-Offs

| ID | Decision | Alternatives Rejected | Why |
|---|---|---|---|
| **D1** | **Design Doc + per-milestone plans (17 ordered milestones, each ~3–5 phases)** | Single monolithic 40+ phase plan or oversized 7–10 phase milestones | Prevents stale upfront phase specs across ~104 findings, keeps every plan comfortably within 3–6 phases, and enforces strict bug-unmasking order. |
| **D2** | **Keep the DRM monolith in place for these fixes** | Splitting `drm.rs` (~17k LOC) into submodules first | Respects the hard refactor boundary without stalling critical crash/damage/HDR fixes behind a huge structural refactor; a standalone cleanup refactor can follow later if wanted. |
| **D3** | **Fix all masked damage bugs before re-enabling partial damage:** renderer clear/occlusion bugs in M2a/M2b/M2c, and scene/animation damage bugs (`2-#4`, `1-#6`, `2-#3`, `7-#12`) in early phases of M4a *before* enabling `1-#1`/`2-#1`/`2-#5` | Turning on partial damage immediately in M1, or leaving `7-#12` in M7 | All six bugs are currently hidden only because every frame repaints the whole output; fixing them beforehand prevents visual regressions and stale animation trails. |
| **D4** | **Include `amdgpu` in every shared renderer fix (M2a, M6a, M8a, M8b)** | Fixing only GLES and Vulkan (the two backends present when `RENDER_REVIEW` was written) | PR #2 is now in `wip`; auditing it revealed shared bugs/churn (`4-#2`, `4-#11`, `3-#14`, `3-#16`, `3-#17`, `3-#18`, `4-#15e`, `4-#9` direct-pass effects, `6-#1`/`6-#6`/`6-#11`/`6-#13`, `2-#2`/`3-#2`/`3-#13`) that are clean to fix uniformly alongside GLES/Vulkan. |
| **D5** | **Fix per-format plane modifiers (`8-#5`, M5a) before gating HDR on 10-bit (`6-#9`, M6b)** | Gating HDR on 10-bit immediately | On drivers with format-specific modifiers, 10-bit allocation fails until `8-#5` fixes modifier selection; ordering M5a before M6b ensures HDR keeps working on 10-bit hardware. |
| **D6** | **Keep `CursorPlaneHotspot` enabled and write `HOTSPOT_X`/`HOTSPOT_Y` (M5a)** | Unconditionally disabling `CursorPlaneHotspot` cap | Writing the hotspot properties fixes virtualized KMS drivers (`virtio-gpu`, `vmwgfx`, `qxl`) properly while keeping hardware cursor support there. |
| **D7** | **Translate pointer hit-testing by workspace transition offset for the incoming workspace (`7-#14`, Option B1, M7)** | Keeping untranslated logical picking (Option A), or letting outgoing sliding windows remain clickable (Option B2) | User chose Option B1: `logical_pointer_for_surface`/`visual_pointer_for_surface` and split handles already support visual-space transforms, so tracking the incoming workspace visually during swipes is small (~1 phase in M7) while keeping sliding-out windows non-interactive. |
| **D8** | **SHM caching via buffer-identity/commit key + partial upload on `Renderer` trait (M8a)** | Caching only inside each backend by raw pointer | Pointer reuse after `munmap`/`mmap` or in-place client buffer edits would serve stale pixels; keying by buffer identity + commit generation with surface damage rects is both safe and enables partial uploads. |
| **D9** | **Configurable fullscreen vs `Top`-layer bar policy, defaulting to suppressing `Top`-layer behind fullscreen (`2-#6`, M4b)** | Hardcoding `Top`-layer always hidden or always visible above fullscreen | User requested a `config.toml` option defaulting to suppressing `Top`-layer bars behind fullscreen windows (`Overlay` always stays above), so direct scanout works out-of-the-box with `waybar` while users who want persistent bars over fullscreen can opt in. |
| **D10** | **Explicit-sync commit-queue waits for signaled fences (`5-#12a`, M1)** | Keeping `WAIT_AVAILABLE` for client-to-compositor GPU pipelining | Trades cross-process GPU pipelining (matching existing implicit-sync commit-queue behavior) to guarantee one slow/stalled client can never block the compositor's GPU queue or trigger flip watchdog timeouts; forced commits still use GPU `wait_acquire` / `IN_FENCE_FD`. |
| **D11** | **Defer full 90°/180°/270° rotated output rendering (`8-#12` `panel orientation`) out of scope** | Trying to bolt output rotation into M5a KMS discovery | Output rotation touches scene bounds, damage, cursors, input picking, capture, and all three renderers — it deserves its own design doc if ever needed. |
| **D12** | **Local tagged atomic-commit wrapper calling the atomic ioctl with `user_data` (M3a)** | Patching the forked `drm-rs` / `drm-ffi` git dependencies | `drm-ffi` hardcodes `user_data: 0` and `AtomicModeReq` fields are private; a tiny local wrapper avoids touching external git forks while giving exact `(crtc, submission_token)` flip matching. |
| **D13** | **Handle `RendererError::DeviceLost` via existing `Udev` backend removal (M3a)** | In-place renderer rebuild + fallback API switching on the live DRM device | In-place rebuild would require re-importing scanout/retired/staged/cursor buffers, purging caches, and refreshing dmabuf feedback on a wedged GPU; removing the failed DRM backend cleanly keeps other GPUs alive and exits gracefully if none remain. |
| **D14** | **GLES supports `TEXTURE_EXTERNAL_OES` + `samplerExternalOES` shader variants (`4-#4`, M2c)** | Dropping external-only modifier advertisement in GLES | Keeps external-only dma-buf modifiers (YUV/compressed surfaces on drivers that require OES external sampling) working cleanly across identity, color-managed, and YUV shader paths. |
| **D15** | **Bind owning EGL context (or defer deletion on it) in GL resource `Drop` (`4-#15l`, M2d)** | Relying on caller-side context binding on every drop | Eliminates multi-GPU GL name corruption when textures/FBOs are dropped while another GPU's context is current. |
| **D16** | **Runtime SDR→HDR reload reallocates staged 10-bit scanout buffers (`6-#9`, M6b)** | Refusing runtime HDR enable on outputs initialized in 8-bit SDR | Lets users toggle HDR on via config reload without restarting the compositor, with `TEST_ONLY` validation and clean `EINVAL` fallback to SDR (`6-#8`). |
| **D17** | **Bounded-LRU strong dma-buf cache + explicit buffer-destroy invalidation on `Renderer` (M8a)** | Unbounded strong cache or `Weak` cache requiring per-import full scans | Eliminates `Weak` cache churn and per-import O(N) scans while guaranteeing destroyed client buffers release GPU memory, fds, and `EGLImage`s promptly. |
| **D18** | **Vulkan deferred SHM upload via per-renderer staging queue flushed in `render` (`3-#4`, M8a)** | Blocking per-surface `vkQueueSubmit` inside `import_shm` | Eliminates main-thread GPU stalls during SHM uploads while cleanly handling `capture_transparent`, back-to-back updates, `NoPresent`, and direct scanout. |
| **D19** | **Accept per-scissor-rect draw calls (`3-#13`) as mitigated by `DamageRegion` rect-count cap (M8a)** | Instanced scissor-rect batching | Once `DamageRegion` coalesces/caps rect count (e.g. ≤ 8–16 rects), per-scissor draw-call overhead is negligible compared to UBO/blur/SHM churn. |

---

## Resolved User Decisions

All four product/UX questions have been settled by the user:

1. **Fullscreen vs `Top`-layer bars (`2-#6`, D9):** Configurable in `config.toml`, defaulting to suppressing `Top`-layer bars behind fullscreen windows (`Overlay` stays above) so direct scanout works with `waybar` active.
2. **Workspace transition pointer picking (`7-#14`, D7):** **Option B1** — translate pointer hit-testing (and split-resize handles) by the output's workspace transition offset for the incoming workspace; outgoing sliding workspaces do not participate in input.
3. **Session-lock cursor (`2-#11a` / `5-#11`, M3c):** **Option B** — render the compositor's default cursor over mapped lock surfaces unless the lock client explicitly calls `wl_pointer.set_cursor(serial, None)` or sets its own cursor; desktop client cursors never leak, and no cursor renders when abandoned/red-screened or without lock-surface focus.
4. **DRM module split (D2):** **Option B** — keep deferred out of this initiative and run as a standalone behavior-preserving refactor milestone afterward.

## Milestone Independence & Parallel Waves

Where dependencies allow, independent milestones may execute concurrently in separate git worktrees and merge back into `render-review` one at a time with full verification after each merge:
- **Wave 1 (after M3c):** `M4a` and `M6a` are independent (`M4a` touches scene/damage planning and output pipeline; `M6a` touches EDID/color math, shaders, and renderer color/effect encoding).
- **Wave 2 (after Wave 1):** `M4b` (depends on `M4a`, `M3a`) and `M5a` (depends on `M1`, `M3a`) are independent.
- **Wave 3 (after Wave 2):** `M5b` (depends on `M5a`) and `M6b` (depends on `M5a`, `M6a`) and `M7` (depends on `M3b`, `M4a`, `M6a`) are mutually independent (`M5b` || `M6b`, or `M6b` || `M7`).
- **Wave 4 (after Wave 3):** `M8a` -> `M8b` (with parallel per-backend phases for GLES, Vulkan, and AMDGPU inside each plan where file Edit lists are disjoint).

---

## Milestones (In Order)

Each milestone is sized to one cohesive **3–5 phase** plan, drafted from the compiled codebase right before it starts. Every finding from `RENDER_REVIEW/1..8` is accounted for below.

### M1 — Critical Crash, Hang, Timebase & Enumeration Safety
- **Delivers:** Zero client-triggerable or kernel-data panics/aborts/stack-overflows/infinite loops in logical-size derivation, subsurface/popup nesting depth, `compose_output` missing-bounds handling, GBM plane handles/device lifetime, and KMS format/property enumeration; bounded CPU sync-file waits (no permanent main-thread hang); signaled-only explicit-sync commit-queue readiness (per D10); wrapping 32-bit millisecond clock across all 5 saturating sites (DRM, cursor, surface, display, capture); self-recovering `DrmReader`; multi-GPU-safe closing snapshot device filtering and backend-removal purge.
- **Covers:** `2-#9`, `2-#10` (subsurface/popup recursion depth bound), `2-#11b`, `4-#15a/b`, `5-#4`, `5-#12a/b`, `5-#16c/d`, `1-#10`, `7-#2`, `8-#6`, `8-#7`.
- **Depends on:** Nothing (branches directly from `wip` @ `f28f49e`).
- **Leaves out:** Renderer-specific UAFs/validation/leaks (M2a–d), KMS flip/watchdog/scheduler recovery (M3a–c), damage tracking (M4a).

### M2a — Shared Renderer Damage/Clear Semantics, `DeviceLost` Trait & AMDGPU Correctness
- **Delivers:** Shared damage/clear-scissor and empty-damage occlusion helpers applied identically across all three backends (unblocking M4a); `RendererError::DeviceLost` trait contract and AMDGPU terminal-loss detection + clean `pending_frames` release; AMDGPU parity fixes for legal non-bpp-aligned SHM strides, padded `SurfaceBlurBackdrop`, `Normal`-transform blur orientation, odd-dimension NV12/P010, and skipping wasted effect elements in the HDR direct pass.
- **Covers:** `4-#2` (shared + all 3), `4-#11` (shared + all 3), `3-#14` (trait + AMDGPU), `3-#16` (AMDGPU), `3-#17` (AMDGPU), `3-#18` (AMDGPU), `4-#15e` (AMDGPU), `4-#9` (AMDGPU direct-pass effect skip).
- **Depends on:** M1 (bounded `wait_sync_file_cpu`).
- **Leaves out:** Vulkan-specific UAF/validation/blur fixes (M2b), GLES-specific bugs (M2c/d), and per-frame GPU pooling/SHM caching (M8a/b).

### M2b — Vulkan Correctness, Async Target Retirement, Validation & Format-Aware Blur
- **Delivers:** Zero Vulkan linear-blend/FP16 UAFs (`blend_pass` parked in explicit pending frame; safe `BlendImage` lifetime across multi-output sizes; layout updated only after `queue_submit`); bounded Vulkan fence waits and asynchronous target retirement (no unbounded `vkDeviceWaitIdle` in `Drop`); `RendererError::DeviceLost` latch + `pending_frames` release; format-aware blur targets + `TRANSFER_SRC` on `BlendImage`, pre-allocation blur damage gating, padded surface blur, `Normal`-transform blur orientation, and skipped effect elements in the HDR direct pass; dma-buf and sync-file fd leak fixes; Vulkan validation compliance (disjoint dedicated alloc, non-disjoint YUV `COLOR` aspect, SHM extent/format property checks, `SAMPLED_IMAGE_FILTER_LINEAR` check); growable descriptor pools; and legal non-bpp-aligned SHM strides.
- **Covers:** `3-#1`, `3-#2`, `3-#3`, `3-#5`, `3-#6`, `3-#7`, `3-#8`, `3-#9`, `3-#10`, `3-#11`, `3-#12`, `3-#14` (Vulkan), `3-#15`, `3-#16` (Vulkan), `3-#17` (Vulkan), `3-#18` (Vulkan), `4-#9` (Vulkan pre-allocation blur damage gating + HDR direct-pass effect skip).
- **Depends on:** M2a (`RendererError::DeviceLost` + shared damage/clear helper).
- **Leaves out:** Vulkan per-frame UBO/blur/pool/SHM performance optimizations (M8a/b).

### M2c — OpenGL ES Rendering, External Textures, Blur & SHM/YUV Correctness
- **Delivers:** Identity textures drawn reliably after variant-shader textures in the same batch; zero `gl::GetError()` assertion aborts and bounded error draining; proper `TEXTURE_EXTERNAL_OES` binding and `samplerExternalOES` shader variants (per D14); clamped, padded, format-aware, damage-gated GLES blur (including `Normal` orientation and HDR direct-pass effect skip); legal non-bpp-aligned SHM strides, odd-dimension NV12/P010, luma leak fix on chroma failure, non-spamming `LinearBlendTarget` failure, and FP16 `LINEAR` filter.
- **Covers:** `4-#1`, `4-#3`, `4-#4`, `4-#8`, `4-#9` (GLES correctness: damage check, HDR FP16, direct-pass effect skip), `4-#15c/d/e/f/g/h`, `3-#16` (GLES), `3-#18` (GLES).
- **Depends on:** M2a (shared damage/clear helper).
- **Leaves out:** GLES EGL sync/startup/context/drop hygiene (M2d) and blur texture/FBO pooling (M8b).

### M2d — OpenGL ES Sync, Startup Resilience, Targets & Multi-GPU Context Hygiene
- **Delivers:** Leak-free EGL fence creation, CPU-blocking `wait_fence` via bounded `wait_sync_file_cpu`, timeline `wait_acquire` fallback, and panic-free `last_error()`; fallible GLES init preserving `Auto` fallback to Vulkan (`UNPACK_ROW_LENGTH_EXT`, readback format checks); `OffscreenColorTarget` and `device_id` fixes; `bind()` error propagation mapping `EGL_CONTEXT_LOST` to `RendererError::DeviceLost`; owning-context-safe GL resource `Drop` (per D15); and dead-code cleanups.
- **Covers:** `4-#5`, `4-#6`, `4-#7`, `4-#12`, `4-#13`, `4-#15i/j/k/l/n`, `5-#12c`, `3-#14` (GLES `EGL_CONTEXT_LOST`).
- **Depends on:** M1 (bounded `wait_sync_file_cpu`) and M2c.
- **Leaves out:** GLES blur texture/FBO pooling and SHM caching (M8a/b).

### M3a — KMS Submission, Flip Matching, Cursor Plane Recovery & Blob Safety
- **Delivers:** Failed renders never commit stale buffers or clear `force_full_redraw`, and `RendererError::DeviceLost` halts retries and triggers clean `Udev` backend removal (per D13); submission-tagged flip completion matching via a local tagged atomic-commit wrapper (per D12); non-destructive flip watchdog and quiesce that never `RMFB` live scanout buffers or lose `displayed_cursor_slot`; recoverable hardware cursor slots across commit failures/backoff; leak-free `FB_DAMAGE_CLIPS` and gamma property blobs; safe mode re-staging and rollback on failed modeset.
- **Covers:** `1-#2`, `1-#3`, `1-#4`, `1-#7`, `1-#9`, `1-#11`, `3-#14` (DRM-side `DeviceLost` handling), `5-#3`, `5-#6`, `5-#12d`, `5-#15`.
- **Depends on:** M1 (`DrmReader` recovery) and M2a (`RendererError::DeviceLost`).
- **Leaves out:** Frame clock, scheduler cadence/backoff (M3b), and buffer release / frame callbacks (M3c).

### M3b — Frame Scheduler, Clock Budget, Timers & Animated Cursor Rescheduling
- **Delivers:** Eliminated `NoPresent` client callback spin loops; exponential backoff on failing atomic commits; 1 ns timerfd floor (no zero-duration disarm — implemented before/with the budget fix); decaying true commit-cost budget (restoring `WaitUntil` scheduling and removing +1 frame latency); non-wedging `RenderAttempted{started:false}` and power-toggle handling; continuous animated software cursors on static screens; responsive VRR cadence; and minor scheduler/cursor cleanups.
- **Covers:** `5-#1`, `5-#2`, `5-#5`, `5-#8`, `5-#9`, `5-#10`, `5-#14`, `5-#16a/b/e/f/g`.
- **Depends on:** M3a (submission/discard semantics).
- **Leaves out:** Buffer release lifecycle, per-output frame callbacks, and lock cursor (M3c); animation `target_present` sampling (M7).

### M3c — Output-Independent Buffer Release, Per-Output Frame Callbacks & Lock Cursor
- **Delivers:** Refcounted output-independent buffer and explicit-sync release lifecycle (eliminating hidden-workspace/off-output/VT-away deadlocks and multi-output premature releases); output-scoped plan-time frame callbacks (preventing double-rate firing across multiple outputs); and lock-screen cursor rendering during locked sessions (compositor default cursor over mapped lock surfaces unless hidden via `wl_pointer.set_cursor(serial, None)` or replaced by the lock client's own cursor).
- **Covers:** `5-#7`, `5-#11` / `2-#11a`, `5-#13`.
- **Depends on:** M3a + M3b.
- **Leaves out:** Damage tracking re-enablement (M4a).

### M4a — Scene Correctness, Animation Damage & Partial Damage Tracking
- **Delivers:** All remaining masked scene/animation damage bugs fixed first (`force_full_redraw` submission tracking, opacity-aware occlusion, per-output surface damage and deferred presentation feedback, full posed animation damage including popups/subsurfaces, inward opaque rounding & consistent subsurface rounding), followed by active partial damage tracking end-to-end (unaccumulated damage history, hardware-cursor-invariant scene diff, prior-frame effect diffing, and fixed-point feedback-free scoped effect/blur damage with preserved contents).
- **Covers:** `1-#6`, `2-#3`, `2-#4`, `7-#12`, `2-#11d/e`, `1-#1`, `2-#1`, `2-#5`.
- **Depends on:** M2a + M2b + M2c (`4-#2`, `4-#11`, and pre-allocation blur damage gating fixed across all 3 renderers) and M3a–c (stable pipeline & buffer releases).
- **Leaves out:** Direct scanout culling/caching (M4b), KMS discovery/hotplug gaps (M5a/b), HDR/color (M6a/b).

### M4b — Occlusion-Aware Direct Scanout, Fullscreen Layering & Framebuffer Caching
- **Delivers:** Direct scanout working reliably when fullscreen windows cover wallpapers or `Top`-layer bars (per D9), with hidden-window closing-snapshot filtering, `AcquireSync::TimelinePoint` -> `SyncFile` `IN_FENCE_FD` export for `wp_linux_drm_syncobj` clients, cached KMS framebuffers per `DmaBufId`, rejection backoff, `allow_in_fence_fd` gating, and removal of per-submit `Plane.formats` deep cloning.
- **Covers:** `2-#6`, `2-#7`, `2-#11c`, `1-#8`.
- **Depends on:** M4a (scene/damage invariants) and M3a (cursor recovery).
- **Leaves out:** KMS discovery/modeset/hotplug gaps (M5a/b).

### M5a — KMS Per-Format Modifiers, Shared Planes, Cursor Hotspots & Mode Fidelity
- **Delivers:** Per-format primary-plane modifier lookup (unblocking 10-bit/HDR scanout); global plane claiming across CRTCs and CRTC-scoped plane detach; `HOTSPOT_X`/`HOTSPOT_Y` cursor plane programming (per D6); interlaced/doublescan mode filtering; skipping `non-desktop` connectors; reading/logging `panel orientation` metadata (per D11); `SIZE_HINTS` handling; and clean startup/exit VRR/`max bpc` resets (best-effort on pause).
- **Covers:** `8-#5`, `8-#8`, `8-#9`, `8-#11`, `8-#12` (connector/hotspot/VRR parts).
- **Depends on:** M1 (`8-#6`, `8-#7`) and M3a (commit/modeset rollback).
- **Leaves out:** Multi-CRTC VT restore, 0-connector startup GPUs, and hotplug timing/link-status completeness (M5b).

### M5b — KMS 0-Connector Startup GPUs, Multi-CRTC VT Restore & Hotplug Completeness
- **Delivers:** 0-connector startup GPUs kept alive in `awaiting_monitor` for late hotplug; startup verification of inherited CRTC modes and cleanup of unused CRTCs/overlays; atomic multi-CRTC VT restore and non-fatal handling of transient restore `TEST_ONLY` failures (no zombie `DrmOutput` or session exit); full-timing mode matching on hotplug/resume; and `link-status == BAD` retrain handling.
- **Covers:** `8-#1` (remaining gaps), `8-#2` (remaining gaps), `8-#3` (remaining gap), `8-#4`, `8-#10` (remaining gap), `8-#12` (`link-status` part).
- **Depends on:** M5a (global plane claiming & mode fidelity).
- **Leaves out:** Color/HDR property programming and shaders (M6a/b).

### M6a — Color Math, Shaders & Non-Surface/Effect Rendering Across All 3 Backends
- **Delivers:** Spec-compliant EDID CTA-861 HDR luminance parsing (`0` -> `None`), peak-aware HDR tone mapping (across CPU, GLSL, and AMDGPU Wave32 ISA) and scaled-nit gate, NaN-free PQ decode in CPU math and GLSL (matching AMDGPU's existing clamp), tri-state `ColorTransform::between()` (unblocking HDR video direct scanout), wide-gamut primary support, accurate sRGB-to-output conversion for cursors/closing snapshots/lock blank/background across GLES, Vulkan, and AMDGPU (plus full color/alpha/YUV/effect-color fidelity in closing captures), parameter-exact TF shader-variant keys across all three backends, and unquantized f32 effect colors.
- **Covers:** `2-#8`, `6-#1`, `6-#5`, `6-#6` (+AMDGPU), `6-#7`, `6-#10`, `6-#11` (+AMDGPU), `6-#12`, `6-#13` (+AMDGPU), `6-#14`.
- **Depends on:** M2a–d (renderer pipelines).
- **Leaves out:** KMS HDR/gamma/CTM property programming and 10-bit gating (M6b).

### M6b — KMS Color/HDR Property Lifecycle & 10-Bit Scanout Gating
- **Delivers:** HDR infoframe blob invalidation on payload change; full VT restore of HDR, gamma, and CTM; SDR startup normalization and exit reset (plus best-effort pause-time reset ignoring `EACCES`) of HDR/gamma/CTM properties; runtime SDR→HDR staged 10-bit scanout buffer reallocation with `TEST_ONLY` validation and `EINVAL` fallback to SDR (per D16); and ≥10-bit scanout gating for HDR with `max bpc` programming.
- **Covers:** `1-#5`, `6-#2`, `6-#3`, `6-#4`, `6-#8`, `6-#9`, `8-#12` (color-property reset parts).
- **Depends on:** M5a (`8-#5` per-format 10-bit modifiers) and M6a (color math/rendering).
- **Leaves out:** Animation timing & behavior fixes (M7) and GPU allocation pooling (M8a/b).

### M7 — Animation Timing, Pose Fidelity & Lifecycle Polish
- **Delivers:** Zero-frame-lag interactive move/resize (`Warp`), scheduler `target_present` animation sampling, pruning of off-output/orphaned animations and snapshots, per-output global kick wakeups, in-flight pose and output-local closing captures, clean floating resize retargeting mid-animation, offset-preserving interrupted workspace transitions, non-sliding `fade` workspace style, bounded animation `speed`, idle `KickOutput` fast path and pure-translation opacity preservation, skipped/early-ended invisible closing captures, and visual-space incoming-workspace pointer picking during workspace transitions (`7-#14`, Option B1 per D7).
- **Covers:** `7-#1`, `7-#3`–`7-#11`, `7-#13`, `7-#14`, `2-#11f`.
- **Depends on:** M3b (`FrameClock` `target_present`), M4a (partial damage + `7-#12`), M6a (closing snapshot color fidelity).
- **Leaves out:** GPU resource pooling and SHM texture caching (M8a/b).

### M8a — Cached Damage-Aware SHM Upload, Dma-Buf Cache, Explicit-Sync Skip & Scene Hot-Path Reductions
- **Delivers:** Cached, damage-aware partial SHM texture uploads across GLES, Vulkan (deferred staging flushed in `render`, per D18), and AMDGPU; bounded-LRU strong dma-buf texture cache with explicit destroy invalidation (per D17); skipped implicit `DMA_BUF_SYNC_READ` export on explicit-sync surfaces; cached seat0 cursor & lock-blank textures (and lock-blank damage only on transition), commit-cached surface opaque regions, and bounded/coalesced `DamageRegion` rect count (mitigating per-scissor draw calls per D19).
- **Covers:** `2-#2`, `2-#10` (non-recursion CPU hot-path items including lock-blank damage), `3-#4`, `3-#13` (explicit-sync skip + dmabuf cache scan, Vulkan & AMDGPU), `4-#10`.
- **Depends on:** M2a–d (backend correctness) and M4a (partial damage).
- **Leaves out:** Per-frame UBO/blur/descriptor/IB GPU resource pooling (M8b).

### M8b — Per-Frame GPU Resource Pooling Across Vulkan, AMDGPU & GLES
- **Delivers:** Pooled/ring-buffered per-frame UBOs instead of per-quad allocations, cached/pooled blur scratch targets per `(format, extent)` instead of 3 allocations per blur per frame, pooled Vulkan descriptor pools & sync objects, cached per-output/sized AMDGPU `blend_target` & IB ring, and elimination of per-batch element/damage cloning in GLES.
- **Covers:** `3-#13` (UBO/blur/pool/sync pooling, Vulkan & AMDGPU), `3-#2` (AMDGPU multi-output `blend_target` resize thrash), `4-#9` (GLES blur pooling), `4-#15m`.
- **Depends on:** M8a (clean texture/sync fast path).
- **Leaves out:** Nothing remaining from `RENDER_REVIEW/`.
