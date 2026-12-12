# Direct AMDGPU (GFX1100) Renderer Backend — Design Document

## 1. Goals and Non-Goals

### Goals
- Add a third compositor rendering backend (`renderer = "amdgpu"`) behind `tema`'s existing `Renderer` boundary that talks directly to the Linux `amdgpu` kernel driver without Vulkan, Mesa/RADV, EGL, or OpenGL ES.
- Target **AMD Navi 31 / GFX1100 (RDNA 3)** specifically, embracing hardware specialization rather than building a multi-generation abstraction.
- Use the **hardware 3D graphics pipeline** via PM4 Type-3 command buffers (merged NGG primitive/vertex shader, pixel shader, hardware attribute ring, hardware rasterizer, linear color targets, hardware blending, and hardware window scissors for damage).
- Submit work through **`DRM_IOCTL_AMDGPU_USERQ`** (RDNA 3 user-mode queues with direct userspace ring writes and MMIO doorbells) as the primary transport, with automatic fallback to **`DRM_IOCTL_AMDGPU_CS`** when the running kernel has user queues disabled (e.g., default `amdgpu.user_queue=-1`).
- Compile all compositor shaders using a **pure-Rust GFX1100 (RDNA 3, Wave32) shader compiler and ISA encoder** with zero runtime or build-time dependency on LLVM, `shaderc`, or SPIR-V (using `llvm-mc` strictly as a test-time disassembly oracle).
- Reach full functional and visual parity with `VulkanRenderer` and `GlesRenderer` across `tema`'s `Renderer` contract (linear `dma-buf` import/render, SHM/RGBA uploads, offscreen targets, readback, explicit/implicit sync, all visual effects, YUV `NV12`/`P010`, full color management, and linear FP16 blending), verified pixel-for-pixel against Vulkan via the backend comparison suite.

### Non-Goals
- **Not a bare-metal OS driver:** The Linux `amdgpu` kernel driver continues to manage PCIe BARs, firmware loading, GPU VM page tables, KMS/DCN display scanout, `dma-buf` PRIME sharing, and `drm_syncobj` scheduling.
- **No non-GFX1100 hardware support:** Non-GFX1100 AMD chips (including other RDNA 3 variants such as GFX1101/1102/1103), Intel, and NVIDIA GPUs are explicitly rejected at renderer initialization when `renderer = "amdgpu"` is selected.
- **Not enabled in `renderer = "auto"`:** `auto` continues to try OpenGL then Vulkan. The AMDGPU backend is strictly opt-in via `renderer = "amdgpu"`.
- **No tiled/DCC modifiers initially:** Initial milestones advertise and accept `DRM_FORMAT_MOD_LINEAR` only. GFX11 64 KiB / 256 KiB tiled and DCC modifiers are deferred to a dedicated later milestone once linear parity is proven.
- **No general-purpose graphics API:** The backend only implements the shaders, pipeline states, and resource lifetimes needed by `tema`'s compositor recipes.

---

## 2. Architecture

The backend sits cleanly behind `tema`'s existing `Renderer`, `Texture`, `RenderTarget`, and `OffscreenTarget` trait boundaries alongside the OpenGL and Vulkan backends. It is structured into five layered subsystems with strict separation of responsibilities:

```text
  tema compositor (DRM / KMS / Wayland / GBM)
                       │
                       ▼  Renderer trait + config (`renderer = "amdgpu"`)
  ┌─────────────────────────────────────────────────────────────────────┐
  │ 5. Compositor Frontend & Draw Planner                               │
  │    - Implements Renderer, Texture, RenderTarget, OffscreenTarget    │
  │    - Translates OutputFrameRecipe / RenderFrame -> 3D draw passes   │
  │    - Manages blur scratch targets, FP16 linear-blend pass, readback │
  │    - Owns shader pipeline cache & DmaBufId weak texture cache       │
  └──────────────────────────┬──────────────────────────┬───────────────┘
                             │                          │
                             ▼                          ▼
  ┌────────────────────────────────────┐  ┌─────────────────────────────┐
  │ 3. GFX1100 3D Pipeline & PM4 Layer │  │ 4. Pure-Rust GFX1100 Shader │
  │    - PM4 Type-3 packet builder     │  │    Compiler & ISA Encoder   │
  │    - GFX1100 context/SH/uconfig    │  │    - Structured Wave32 IR   │
  │      3D state emission (NGG + PS)  │  │    - SGPR/VGPR regalloc     │
  │    - GFX11 attribute ring BO       │  │    - RDNA 3 binary encoder  │
  │    - Linear image/sampler & color  │  │    - Waitcnt & hazard pass  │
  │      target descriptor builders    │  │    - Compositor shader      │
  │    - GFX11 cache flush/inv barriers│  │      generators             │
  └──────────────────────────┬─────────┘  └─────────────────────────────┘
                             │
                             ▼
  ┌─────────────────────────────────────────────────────────────────────┐
  │ 2. Queue Transport Layer (QueueSubmitter contract)                  │
  │    - Primary: AMDGPU_USERQ (GFX11 ring BO, <=4 KiB GTT wptr BO,     │
  │      rptr/shadow/CSA/doorbell BOs, USERQ_WAIT -> FENCE_WAIT_MULTI,  │
  │      RELEASE_MEM + PROTECTED_FENCE_SIGNAL, USERQ_SIGNAL)            │
  │    - Fallback: AMDGPU_CS (CTX + IB + BO list + SYNCOBJ_IN/OUT)      │
  │    - Async VM timeline synchronization, PendingFrame retirement     │
  └──────────────────────────┬──────────────────────────────────────────┘
                             │
                             ▼
  ┌─────────────────────────────────────────────────────────────────────┐
  │ 1. AMDGPU Device, Memory, VA, and Sync Layer (Rc-shared)            │
  │    - Private reopened render-node fd (isolated 48-bit GPU VM)       │
  │    - GFX1100 IP discovery version check (11.0.0) & capability probe │
  │    - Raw Linux DRM/AMDGPU ioctl wrappers (zero libdrm_amdgpu dep)   │
  │    - Refcounted GEM handle table + 48-bit GPU VA allocator          │
  │      (with dedicated sub-1 TiB zone for 32-bit-base HW rings)       │
  │    - Async GPUVM page-table timeline tracking                       │
  │    - PRIME dma-buf import & drm_syncobj <-> sync_file bridge        │
  └─────────────────────────────────────────────────────────────────────┘
```

### Public API & Integration Contracts

1. **Compositor Configuration, Formats, and GBM Linear Scanout**
   - `GraphicsApi` gains an `AmdGpu` variant; `RendererSelection` gains an `AmdGpu` variant parsed from `renderer = "amdgpu"` in configuration.
   - The renderer factory routes `RendererSelection::AmdGpu` to the AMDGPU backend. `RendererSelection::Auto` remains OpenGL → Vulkan.
   - **Format Advertising (matching `tema`'s format tables):**
     - `sample_formats` advertises `DRM_FORMAT_MOD_LINEAR` for `tema`'s client formats: `ARGB8888`, `XRGB8888`, `ARGB2101010`, `XRGB2101010`, `ABGR2101010`, `XBGR2101010`, `ABGR16161616F`, `XBGR16161616F` (and adds two-plane linear `NV12` and `P010` in M5).
     - `render_formats` advertises `DRM_FORMAT_MOD_LINEAR` exclusively for `tema`'s output formats: `ARGB8888`, `XRGB8888`, `XRGB2101010`, `XBGR2101010`. FP16 (`ABGR16161616F`) is used strictly as an internal linear-blend intermediate target, not advertised as an output format. `R8G8B8A8` pixel byte order is used only for `upload_rgba`.
     - `explicit_sync` is `true`; `accepts_shm_format` uses the default set (8-bit, 10-bit, FP16), matching Vulkan.
   - **GBM Linear Scanout Allocation Contract:** `tema`'s existing GBM allocator currently bypasses modifier-based creation when given `[Modifier::LINEAR]` and calls plain `gbm_bo_create` without `UseFlags::LINEAR`, which causes Mesa GBM on Navi 31 to allocate tiled scanout BOs that a linear-only renderer must reject. When a caller explicitly requests `[Modifier::LINEAR]`, GBM scanout allocation must pass the linear modifier (or `UseFlags::LINEAR`) so scanout buffers actually come back linear.

2. **Private DRM File Description, Device Identity, and Memory/VA Ownership (Layer 1)**
   - **Isolated GPU VM:** The backend never shares `GbmDevice`'s DRM file description for GPU allocations, GEM handles, or VA mappings. At init it resolves the render node matching `GbmDevice` and opens a fresh, independent DRM file description, obtaining a private 48-bit `amdgpu_vm` address space, GEM handle table, and `drm_syncobj` table free from collisions with Mesa's GBM allocator.
   - **Shared Resource Ownership:** Layer 1 device/memory/VA state is reference-counted and held by every `Texture` and `RenderTarget` so resources can safely outlive the renderer without requiring a current context on drop (`Texture::requires_device_context_on_drop()` is `false`).
   - **Strict GFX1100 Validation:** At init, the backend first checks `DRM_IOCTL_VERSION` to verify the kernel driver name is `"amdgpu"` before issuing any driver-private `AMDGPU` ioctls (preventing private ioctl number collisions on Intel or NVIDIA DRM nodes). It then queries hardware IP information for `AMDGPU_HW_IP_GFX` and requires exact IP discovery version `11.0.0` (distinguishing GFX1100 / Navi 31 from GFX1102 and GFX1103, which share the same family ID), plus at least one usable GFX submission path: either `AMDGPU_HW_IP_GFX` set in `userq_ip_mask` **or** non-zero kernel `available_rings` (so kernel-queue-disabled `amdgpu.user_queue=2` boots are supported). Any other GPU fails init cleanly.
   - **GEM Handle Refcounting & Multi-Plane Deduplication:** `DRM_IOCTL_PRIME_FD_TO_HANDLE` returns the same GEM handle within a `drm_file` when multiple plane fds reference the same underlying kernel `dma_buf` (such as single-BO `NV12`/`P010` or re-imported buffers). Layer 1 deduplicates disjoint vs. shared planes by kernel file identity and reference-counts GEM handles and their GPU VA mappings so unmap and `GEM_CLOSE` occur only when the last reference drops.
   - **Memory Residency Contract (`VM_ALWAYS_VALID`):** All renderer-owned internal GPU BOs (command buffers, uniform/descriptor rings, compiled shader BOs, attribute ring, offscreen/blur/staging/SHM targets, and USERQ ring/shadow/CSA/rptr/wptr BOs — everything except the doorbell BO, which is not GPU-VM-mapped) are created with `AMDGPU_GEM_CREATE_VM_ALWAYS_VALID`. Under `AMDGPU_CS`, the kernel automatically validates and keeps all per-VM `VM_ALWAYS_VALID` BOs resident and page-table-updated; only imported PRIME `dma-buf` BOs (which cannot be `VM_ALWAYS_VALID`) must be passed in the `AMDGPU_CS` BO list.
   - **VA Space Partitioning:** The 48-bit GPU VA allocator reserves a dedicated sub-1 TiB zone for hardware structures whose base register is 32-bit shifted (notably the GFX11 attribute ring), and enforces hardware alignment (32-byte IB start and size alignment, 256-byte surface/shader alignment, 4 KiB page alignment for BOs).
   - **Asynchronous GPUVM Page-Table Synchronization:** On `AMDGPU_USERQ`, `AMDGPU_GEM_VA` page-table updates execute asynchronously on SDMA. Layer 1 maintains a dedicated VM timeline `drm_syncobj` updated on every `AMDGPU_VA_OP_MAP` (`vm_timeline_syncobj_out` / `vm_timeline_point`). Before calling `AMDGPU_USERQ_OP_CREATE` on newly mapped queue-backing BOs (`ring`, `rptr`, `wptr`, `shadow`, `csa`), the backend performs a CPU timeline wait (`DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT`) on the latest VM timeline point because `amdgpu_userq_create` maps the queue into MES/CP without waiting on pending SDMA page-table updates. Subsequent USERQ submissions wait on the latest VM timeline point via `AMDGPU_USERQ_WAIT`, and BO teardown waits for in-flight GPU work before unmapping or freeing BOs. Under `AMDGPU_CS`, the kernel synchronizes VM page-table updates automatically, so `AMDGPU_CS` ignores the VM timeline syncobj.
   - **Device Ownership Guard & Texture Cache:** Every `Texture`, `OutputTarget`, and `OffscreenTarget` stores the renderer's `RenderDeviceId`. Matching `GlesRenderer` and `VulkanRenderer`, drawing a foreign or cross-device `Texture` logs an error and skips that element rather than aborting the frame. Passing a foreign or cross-device `RenderTarget` to `render()` or `readback()` fails closed with `RendererError::RenderFailed` or `RendererError::ReadbackFailed` so VAs from another isolated GPU VM are never dereferenced. `import_dmabuf` maintains a weak cache keyed by `DmaBufId` so repeated imports of a live buffer return the existing `Texture` handle without re-importing.

3. **Queue Transport & Explicit/Implicit Sync Contract (Layer 2)**
   - A `QueueSubmitter` abstraction accepts a recorded PM4 Indirect Buffer (GPU VA aligned to 32 bytes and byte length padded to a 32-byte / 8-dword multiple), lists of foreign read-only BO handles (sampled client `dma-buf`s) and foreign write BO handles (external output target), wait `drm_syncobj` handles (binary waits plus the optional VM timeline point for USERQ), and completion mode (exportable `sync_file` vs. blocking CPU wait).
   - **Primary Transport — `AMDGPU_USERQ`:** Selected whenever `AMDGPU_HW_IP_GFX` is set in `userq_ip_mask`:
     - Queries `AMDGPU_INFO_UQ_FW_AREAS` for GFX11 shadow and CSA buffer sizes/alignments, allocates and GPU-maps ring, `rptr`, dedicated `<= 4 KiB` GTT `wptr` (enforced by the kernel's GART-bound WPTR size limit), shadow, CSA, and doorbell BOs, waits on the CPU for the VM timeline syncobj to flush those initial page-table updates, and then creates the queue via `AMDGPU_USERQ_OP_CREATE`.
     - Before submitting a frame, calls `AMDGPU_USERQ_WAIT` using the kernel's two-call protocol (count then fetch) over all binary wait syncobjs, the VM timeline syncobj point, and foreign BO implicit fences. Because Linux `amdgpu_userq_wait_ioctl` queries `DMA_RESV_USAGE_READ` (KERNEL + WRITE + READ fences) on `bo_read_handles` and `DMA_RESV_USAGE_WRITE` (KERNEL + WRITE fences) on `bo_write_handles`, BOs being **written** (the output target) are passed in `USERQ_WAIT.bo_read_handles` (waiting on all prior readers, writers, and kernel ops), while BOs being **read** (sampled foreign `dma-buf`s, when not already covered via exported `DMA_BUF_SYNC_READ` wait syncobjs) are passed in `USERQ_WAIT.bo_write_handles` (waiting only on prior writers and kernel ops). Foreign non-userq fences complete inside the wait ioctl; returned 64-bit `(va, value)` userq fences are emitted into the ring as **64-bit preemptable multi-fence waits** (`PKT3_FENCE_WAIT_MULTI`, chunked up to 32 fences per packet on dGPU) ahead of the frame's indirect buffer.
     - Emits `INDIRECT_BUFFER`, a full GFX11 cache flush/invalidate (`RELEASE_MEM`), and **`PROTECTED_FENCE_SIGNAL`** so CP firmware advances the kernel-owned read-only `seq64` slot and raises the EOP interrupt.
     - Updates `wptr` with a write barrier, rings the mapped MMIO doorbell, and calls `AMDGPU_USERQ_SIGNAL` (using the 48-byte binary-syncobj ABI from `/usr/include/drm/amdgpu_drm.h`, forward-compatible across Linux 7.3 and 7.4+ via DRM ioctl zero-extension) with the completion `drm_syncobj`, `bo_read_handles = sampled foreign dma-buf BOs` (attaching `DMA_RESV_USAGE_READ`), and `bo_write_handles = output target BO` (attaching `DMA_RESV_USAGE_WRITE`).
   - **Fallback Transport — `AMDGPU_CS`:** Selected automatically when `AMDGPU_HW_IP_GFX` is absent from `userq_ip_mask` (e.g. default `amdgpu.user_queue=-1`). Allocates an `AMDGPU_CTX` and submits the identical PM4 IB via `DRM_IOCTL_AMDGPU_CS` with IB, foreign BO-list, binary `SYNCOBJ_IN`, and binary `SYNCOBJ_OUT` chunks (skipping the VM timeline syncobj since `amdgpu_cs` synchronizes VM updates in-kernel).
   - **Explicit & Implicit Sync Bridge:**
     - `wait_acquire` exports any `AcquireSync` (`SyncFile` or `TimelinePoint`) to a portable `sync_file` and imports it into a temporary `drm_syncobj` on the renderer's own `drm_file`; if sync-file export or import fails (e.g. an unmaterialized timeline point), it falls back to bounded CPU waiting matching Vulkan. Both `render()` and `capture_transparent()` drain and wait on all pending acquires.
     - Before drawing sampled foreign `dma-buf`s, the renderer exports each plane's implicit read fence (`DMA_BUF_SYNC_READ`) into the submission's wait syncobj set (falling back to CPU poll if the kernel returns `ENOTTY`/`EINVAL`).
     - In `ExplicitInFence` mode, the completion `drm_syncobj` is exported as a `sync_file` (`RenderCompletion::explicit`), attached as an implicit `DMA_BUF_SYNC_READ` fence onto every sampled foreign `dma-buf` plane, and attached as an implicit `DMA_BUF_SYNC_WRITE` fence onto external output targets (covering both transports uniformly when external `dma-buf` consumers inspect implicit fences).
   - **In-Flight Lifetimes & Teardown Order:** Every active submission is tracked in a `PendingFrame` that retains all referenced textures, target BOs/VAs, uniform/IB ring slices, and syncobjs until its fence signals, ensuring dropping a `Texture`, `OutputTarget`, or `OffscreenTarget` mid-frame never frees live GPU memory. Renderer drop drains all in-flight frames, destroys user queues (`AMDGPU_USERQ_OP_FREE`) first so kernel `userq_va_mapped` tracking and doorbell pins are released, and then unmaps and releases GPU BOs and resources.

4. **GFX1100 3D Pipeline, Memory Placement, and Copy Contract (Layer 3)**
   - **Merged NGG ES-GS Geometry Stage & Attribute Ring:** GFX1100 has no legacy vertex shader stage; geometry runs in Wave32 merged NGG ES-GS (program entry bound to the ES-GS PC register, user-data SGPRs starting after hardware system SGPRs). Every compositor quad is generated procedurally from vertex ID + per-draw uniforms (`DRAW_INDEX_AUTO`), needing no vertex buffer BOs. Because GFX1100 removed hardware `exp param*` exports, Layer 3 allocates a dedicated **attribute ring BO** in the sub-1 TiB VA zone and programs the hardware attribute ring base/size registers; NGG GS writes per-vertex varyings to the attribute ring via buffer stores and PS reads them via LDS parameter loads and barycentric interpolation for exact parity with Vulkan.
   - **Per-Frame Uniform & Descriptor Arena:** Each draw claims an aligned slice from a CPU-writable GTT ring buffer and binds its 64-bit GPU VA via GS and PS user-data SGPRs. Shaders load uniform structs and inline image/sampler descriptors via scalar memory loads.
   - **Linear Surface Alignment & Format Mapping:**
     - Both color targets and sampled textures use linear addressing (`DRM_FORMAT_MOD_LINEAR`).
     - On GFX1100, linear color targets have no separate pitch register (stride is encoded via linear-general mode and mip-0 width/pitch fields) and enforce 256-byte base-address and linear pitch alignment. Client sampled textures enforce GFX11 linear image descriptor base/pitch alignment. Both paths validate plane counts, offsets, strides, and bounds on import and reject unsupported layouts cleanly.
     - Image descriptors encode channel swizzles per DRM fourcc, forcing alpha to `1.0` for `X*` opaque formats (`Texture::samples_as_opaque()` stays `false`, matching Vulkan).
   - **Memory Placement & GPU Copies (Readback, Uploads, Snapshots):**
     - Imported scanout `OutputTarget` `dma-buf`s may reside in non-CPU-accessible VRAM. `readback` therefore runs a 3D fullscreen copy pass into a **cacheable** CPU-mappable GTT linear staging target (without `USWC`, avoiding slow uncached CPU reads): it samples `ARGB8888`/`XRGB8888` with a pass-through alpha swizzle (preserving raw `BGRA` byte 3, matching `VulkanRenderer` for pixel-comparison tests) and converts 10-bit targets (`XRGB2101010`/`XBGR2101010`) to top-left `ARGB8888` bytes with forced `A = 255`, waits for completion, and copies rows into `dst`.
     - `ShmImage` and `upload_rgba` write into CPU-mappable `USWC` linear GTT BOs (repacked/aligned to hardware linear pitch on upload).
     - Offscreen targets, blur ping-pong scratch targets (format-aware so they match both 8/10-bit targets and the FP16 linear-blend intermediate), and `capture_transparent` targets live in GPU-local linear BOs; blur backdrop snapshots and `capture_transparent` texture snapshots use 3D fullscreen copy passes separated by explicit GFX11 CB-flush and GL2/GL1/GL0 cache-invalidation barriers.
   - **Damage & Blending:** Damage regions clip rendering via hardware window/generic scissors. Clears emit damage-clipped solid-color 3D draws (no DCC/CMASK metadata required). Hardware color blending handles premultiplied source-over and opaque overwrite.

5. **Pure-Rust GFX1100 Shader Compiler Contract (Layer 4)**
   - Compiles compositor shaders expressed in an internal typed Wave32 IR into raw GFX1100 machine code and hardware pipeline metadata (SGPR/VGPR counts, program resource flags, input/export masks).
   - **Core Math & Control Flow:** Supports scalar/vector float and integer ALU, zero-guarded `pow` (preventing `0^p` NaNs from `exp2(p * log2(0))`), `log`, `sqrt`, accurate reciprocal/division, trigonometric ops (accounting for RDNA's turns-based `sin`/`cos` scaling or CPU-precomputed direction vectors), and structured `if/else` lowered via a 32-bit `EXEC` mask stack.
   - **GFX1100 Hardware Correctness Rules:**
     - **PS `discard`:** Enables pixel kill in hardware shader control and ensures an early-out when all lanes are discarded still executes a `done`-marked empty `MRT0` export before `s_endpgm` (never leaving the PS/CB export unit hanging).
     - **Sampling after `discard`:** All single-mip compositor textures are sampled with explicit LOD 0 (`image_sample_lz`) so discarding before sampling never relies on helper-lane derivatives.
     - **Automatic Synchronization & Hazards:** Inserts exact hardware wait-count instructions (`vmcnt`, `lgkmcnt`, `expcnt`, `vscnt`) and RDNA 3 instruction hazard padding automatically.
   - **On-Demand Specialization:** Compositor shader builders emit only the active math branches for each effect or admitted `TexturePipelineKey` (11 transfer functions, 3×4 color matrix, 3 alpha modes, YUV `NV12`/`P010`, perceptual tonemapping) and cache compiled shader blobs by pipeline key and export format.
   - **Test Oracle:** Unit tests verify every encoded instruction class and compiled compositor shader by disassembling output through `llvm-mc --disassemble -triple=amdgcn-amd-amdpal -mcpu=gfx1100`.

---

## 3. Decisions and Trade-Offs

| Decision | Chosen Approach | Alternatives Rejected & Why |
|---|---|---|
| **Rendering Pipeline** | Hardware 3D pipeline (NGG ES-GS + attribute ring + PS + CB + PA scissor) | **Compute-only compositor:** Simpler state setup, but skips driving the real hardware 3D graphics/rasterizer/blend pipeline directly. |
| **Varying Passing on GFX1100** | Hardware attribute ring BO (sub-1 TiB VA) + NGG buffer stores + PS LDS barycentric interpolation | **Legacy `exp param*`:** Removed in GFX1100 hardware. **Screen-space PS recomputation:** Works for flat quads, but diverges from Vulkan's vertex-interpolated coordinates under transforms and is less general for the 3D pipeline goal. |
| **Queue Transport** | `AMDGPU_USERQ` primary + `AMDGPU_CS` fallback behind a `QueueSubmitter` abstraction | **Strict `USERQ`-only:** Blocked on live hardware tests whenever booted without `amdgpu.user_queue=1` (live probe confirmed `-ENOTSUPP` under default `user_queue=-1`). Sharing the identical PM4 IB stream across both transports unlocks immediate hardware testing while keeping `USERQ` first-class. |
| **Kernel Interface** | Direct Linux `ioctl` wrappers in Rust from `/usr/include/drm/amdgpu_drm.h` | **Linking `libdrm_amdgpu`:** Adds a C FFI dependency for ~10 small ioctls and still does not provide ergonomic `AMDGPU_USERQ` coverage. |
| **DRM File Description** | Re-open a fresh render-node fd per renderer instance | **Reusing `GbmDevice`'s fd:** Mesa's `libgbm` manages GPU VAs and GEM handles on that fd; sharing it risks VA collisions and premature handle closes. |
| **Shader Compilation** | Pure-Rust GFX1100 Wave32 IR, linear-scan regalloc, and binary ISA encoder | **Build-time `clang`/`llvm-mc`:** Introduces an external compiler dependency and skips the self-contained ISA compiler goal. **Hand-coded register lists:** Unmaintainable for all 11 color transfer functions and tonemapping. |
| **Buffer Modifiers** | `DRM_FORMAT_MOD_LINEAR` in M1–M5; tiled/DCC deferred to M6 | **Tiled + DCC from day 1:** Multiplies bring-up complexity across both client import and CB rendering; Wayland modifier feedback cleanly negotiates linear while proving the full 3D/shader/sync stack first. |
| **Readback & Copies** | 3D fullscreen copy passes to/from GTT staging and internal linear targets | **CPU mapping scanout VRAM directly:** Fails when scanout BOs are non-CPU-accessible VRAM and performs poorly over uncached WC reads; adding an SDMA queue solely for copies adds extra kernel/MQD surface before 3D works. |
| **Config Selection** | Opt-in `renderer = "amdgpu"`; `renderer = "auto"` stays OpenGL → Vulkan | **Adding to `auto`:** Premature while experimental and GFX1100-only; opt-in avoids any regression risk. |

---

## 4. Resolved Policy Decisions (Autonomous Defaults)

The following policy questions are settled using the recommended defaults:

1. **Unaligned foreign linear `dma-buf`s:** Reject any `DRM_FORMAT_MOD_LINEAR` texture or target whose stride or offset violates GFX1100 hardware linear alignment with `RendererError::UnsupportedFormat` (strict negotiation; no silent staging copy).
2. **`llvm-mc` in `cargo test`:** ISA disassembly oracle tests run whenever `llvm-mc` is present in `PATH` (verified available on this host as LLVM 22.1.8) and skip gracefully with a diagnostic if absent.
3. **GFX1100 strictness:** Reject all non-`11.0.0` GPUs (including other RDNA 3 variants like GFX1101/1102/1103) at initialization, matching the Navi 31 (`0x744c`, IP version `11.0.0`) hardware verification target.

---

## 5. Milestones

Each milestone is sized to one cohesive 3–6 phase plan and ends with automated unit and (where hardware-applicable) live Navi 31 tests green.

### M1 — AMDGPU Device, Memory/VA Manager, Sync Bridge, and Queue Transport (`USERQ` + `CS`)
- **Delivers:** Private render-node open and strict GFX1100 (`11.0.0`) hardware verification supporting both kernel-queue and userq-only (`amdgpu.user_queue=2`) boots; raw Rust ioctl layer for GEM allocation/mapping, GPU VM mapping with async VM timeline tracking, PRIME import, `drm_syncobj` ↔ `sync_file` bridging, `AMDGPU_USERQ` (+ wait/signal), and `AMDGPU_CS`; refcounted GEM handle table and partitioned 48-bit GPU VA allocator (with a sub-1 TiB zone); PM4 Type-3 packet builder (respecting 32-byte GFX IB alignment); and the `QueueSubmitter` abstraction (`USERQ` ring with dedicated `<= 4 KiB` GTT write-pointer BO, 64-bit preemptable memory waits, protected fence signaling, and MMIO doorbell; plus `CS` fallback). Verified with unit tests for both transports and live Navi 31 hardware roundtrip tests (command execution, GPU memory writeback, explicit `sync_file` wait/signal, and frame retirement under `CS` immediately and under `USERQ` when booted with `amdgpu.user_queue=1`).
- **Depends on:** None.
- **Leaves out:** Shader compiler, 3D pipeline state, image/target descriptors, `Renderer` trait implementation, compositor config/factory wiring.

### M2 — Pure-Rust GFX1100 (RDNA 3) Shader IR, Register Allocator, and ISA Encoder
- **Delivers:** Self-contained pure-Rust GFX1100 Wave32 shader compiler: typed structured IR covering scalar/vector ALU, zero-guarded `pow`/`log`/`sqrt`/division/trig math, structured `if/else`, pixel `discard` with guaranteed final empty color export, uniform/descriptor loads, explicit LOD-0 texture sampling, NGG geometry allocation and attribute-ring exports, and pixel shader attribute interpolation and color export; linear-scan SGPR/VGPR allocator respecting merged ES-GS and PS hardware ABI conventions; automatic wait-count and RDNA 3 hazard insertion; and binary instruction encoder emitting hardware-ready shader blobs and pipeline metadata. Verified with exhaustive unit tests disassembling every instruction class and sample shader through `llvm-mc` for GFX1100.
- **Depends on:** None (scheduled after M1).
- **Leaves out:** Compositor-specific shader programs, GPU execution, 3D pipeline state.

### M3a — GFX1100 3D Pipeline Bring-Up and Minimal Hardware Rendering
- **Delivers:** Full GFX1100 PM4 3D pipeline state emission (context initialization, attribute ring allocation and programming, merged NGG ES-GS + PS binding, linear color target setup, viewport and damage scissors, hardware premultiplied/opaque blending, and CB-to-texture/host cache flush-and-invalidate barriers); linear image and sampler descriptor builders; procedural quad NGG geometry shader plus minimal solid-clear and textured-quad pixel shaders compiled via M2; and a GPU 3D copy-to-GTT readback path. Verified live on Navi 31 with hardware rendering tests producing exact expected pixels for clears, solid quads, textured quads, hardware blending, and scissor clipping.
- **Depends on:** M1, M2.
- **Leaves out:** Full `Renderer` trait coverage across all formats, GBM linear scanout fix, explicit/implicit Wayland sync integration, visual effects, YUV, color management, config/factory wiring.

### M3b — Linear `AmdGpuRenderer` Integration, All RGB/10-bit/FP16 Formats, and Sync Parity
- **Delivers:** `GraphicsApi::AmdGpu` plus full `Renderer`, `Texture`, `RenderTarget`, and `OffscreenTarget` implementations for linear surfaces across `tema`'s client formats (`ARGB8888`, `XRGB8888`, 10-bit RGB/BGR, FP16) and output formats (`ARGB8888`, `XRGB8888`, `XRGB2101010`, `XBGR2101010`), including `DmaBuf` import with multi-plane deduplication and `DmaBufId` weak caching, `ShmImage`/`upload_rgba` uploads, offscreen targets, 10-bit-to-`ARGB8888` opaque-alpha readback, explicit/implicit `dma-buf` read/write fence tracking and acquire waits, safe in-flight target/texture lifetimes, and the `GbmDevice` linear scanout allocation fix so `[Modifier::LINEAR]` produces real linear scanout BOs. Unimplemented M4/M5 capabilities (`capture_transparent`, visual effects, YUV, color transforms) return explicit `RendererError::NotImplemented`. Verified live on Navi 31 by pixel-comparing against `VulkanRenderer` across clears, textured quads, transforms, blending, damage preservation, sync, and readback.
- **Depends on:** M3a.
- **Leaves out:** Visual effects (rounded clips, borders, shadows, blur), `capture_transparent`, YUV, color management, linear FP16 blending, `config.toml` / factory wiring.

### M4 — Compositor Visual Effects & Compositor Integration
- **Delivers:** Pure-Rust GFX1100 shader programs for superellipse rounded-rectangle coverage (all five `TextureMask` modes), angled-gradient window borders, superellipse drop shadows, dim overlays, and multi-pass separable backdrop blur (using format-aware scratch ping-pong linear targets with cache barriers and blur-reference padding); `capture_transparent`; and opt-in compositor wiring (`RendererSelection::AmdGpu`, `renderer = "amdgpu"` in configuration, factory hookup keeping `auto` as OpenGL → Vulkan). Verified live on Navi 31 via pixel comparison against Vulkan across all effects and ready to drive a live Wayland desktop session on `renderer = "amdgpu"`.
- **Depends on:** M3b.
- **Leaves out:** YUV (`NV12`/`P010`), color management (11 transfer functions, color matrices, alpha modes, tonemapping), linear FP16 blend intermediate.

### M5 — YUV Sampling, Full Color Management Pipeline, and Linear FP16 Blending
- **Delivers:** Two-plane linear YUV import (`NV12` and `P010`) with chroma siting and YUV-to-RGB matrix conversion; on-demand specialized shader compilation and caching for all admitted color-pipeline keys (11 transfer functions, 3×4 matrices, all 3 alpha modes, and perceptual tonemapping); and the FP16 linear-blend intermediate pass reusing `tema`'s existing blend-region splitting, retargeting, and linear-to-output encoding logic (including format-aware blur inside the linear-blend pass). Verified against the complete Vulkan color-management, HDR, YUV, and linear-blend pixel-comparison suite on Navi 31.
- **Depends on:** M4.
- **Leaves out:** GFX11 tiled and DCC modifiers.

### M6 — GFX11 Tiled & DCC Modifier Support (Optional Phase 2)
- **Delivers:** Decode AMD GFX11 64 KiB and 256 KiB tiled modifiers (with and without DCC) into image and color-target swizzle/DCC descriptors, validate plane layouts and BO metadata, and advertise tiled modifiers in `RendererCapabilities` for full-bandwidth client sampling and composited scanout.
- **Depends on:** M5 (or M4).
- **Leaves out:** Non-GFX1100 ASIC generations.
