# Milestone 1 Plan: AMDGPU Device, Memory/VA Manager, Sync Bridge, and Queue Transport (`USERQ` + `CS`)

## Summary

Implement the foundational Linux `amdgpu` Layer 1 (private render-node open, strict GFX1100 `11.0.0` verification, raw Linux DRM/AMDGPU ioctl wrappers, partitioned 48-bit GPU VA allocator, refcounted GEM/BO & PRIME memory manager with async VM timeline syncobj tracking) and Layer 2 (PM4 Type-3 packet builder, `drm_syncobj` ↔ `sync_file` sync bridge, and `QueueSubmitter` supporting `AMDGPU_USERQ` primary + `AMDGPU_CS` fallback with `PendingFrame` retirement), verified by unit tests and live Navi 31 hardware execution tests.

## Prerequisites

- Base commit: `amdgpu-renderer` branch with `AMDGPU_RENDERER_DESIGN.md` committed.
- Host headers: `/usr/include/drm/drm.h` and `/usr/include/drm/amdgpu_drm.h`.
- Live hardware tests require `/dev/dri/renderD128` on Navi 31 (`0x1002:0x744c`, IP `11.0.0`); hardware tests skip gracefully if no GFX1100 render node is accessible.

## Read First

- `AMDGPU_RENDERER_DESIGN.md` (Sections 1, 2.2, 2.3, 3, 4, 5 M1)
- `src/drm/node.rs` (`open_matching_render_node` at lines 178–208)
- `src/render/mod.rs`, `src/sync.rs` (`wait_sync_file_cpu`)
- `/usr/include/drm/amdgpu_drm.h` and `/usr/include/drm/drm.h`

## What It Is, and What It Is Not

**What works when M1 is done:**
- Reopening a fresh, isolated DRM render-node file description from any DRM fd and verifying driver name `"amdgpu"`, GFX IP discovery version `11.0.0`, and availability of either GFX userq or kernel GFX ring.
- Allocating GPU BOs (`Vram`, `GttWriteCombined`, `GttCacheable`, `GttUncached`, `VramUncached`, `Doorbell`) with `AMDGPU_GEM_CREATE_VM_ALWAYS_VALID` (except `Doorbell`), CPU-mapping them, importing PRIME `dma-buf` fds (mapping full BO size via `lseek` with GEM handle refcounting), mapping/unmapping 48-bit GPU VAs (with a dedicated sub-1 TiB zone), and tracking async VM timeline syncobj points.
- Building GFX11 PM4 Type-3 command buffers (padded to 32-byte / 8-dword alignment) and bridging `drm_syncobj` ↔ `sync_file`.
- Submitting PM4 IBs through `QueueSubmitter` (`UserqSubmitter` when `userq_ip_mask` includes `AMDGPU_HW_IP_GFX`, `CsSubmitter` fallback otherwise), retiring `PendingFrame`s, and passing live Navi 31 hardware roundtrip tests (`WRITE_DATA` + `RELEASE_MEM` GPU memory writeback, `sync_file` wait/signal chaining, and foreign PRIME BO submission).

**Out of scope (deferred to later milestones):**
- GFX1100 shader compiler and ISA encoder (M2).
- 3D pipeline state, 3D-only PM4 helpers (`SET_CONTEXT_REG`/`SET_SH_REG`/`SET_UCONFIG_REG`/`CONTEXT_CONTROL`/`NUM_INSTANCES`/`DRAW_INDEX_AUTO`/`ACQUIRE_MEM`), attribute ring, linear `SQ_IMG_RSRC`/`CB_COLOR0` descriptors (M3a).
- `Renderer` / `Texture` / `RenderTarget` implementations and `GraphicsApi::AmdGpu` (M3b).
- `config.toml` (`renderer = "amdgpu"`) and `factory.rs` wiring (M4).

## Decisions This Plan Relies On

| ID | Summary |
|---|---|
| D1 | Reopen private render-node fd via `crate::drm::node::open_matching_render_node` for isolated `amdgpu_vm` and GEM handle namespace. |
| D2 | Verify `DRM_IOCTL_VERSION` driver name `"amdgpu"` before any driver-private `AMDGPU` ioctl; enforce `AMDGPU_HW_IP_GFX` `ip_discovery_version == 0x0b0000` (`11.0.0`); accept `(userq_ip_mask & (1 << 0)) != 0 \|\| available_rings != 0`. |
| D3 | Direct Rust ioctl wrappers (zero `libdrm_amdgpu` FFI dependency); 48-byte `drm_amdgpu_userq_signal` ABI from `/usr/include/drm/amdgpu_drm.h`. |
| D4 | All renderer-owned internal GPU BOs (except `Doorbell`) use `AMDGPU_GEM_CREATE_VM_ALWAYS_VALID`; only imported foreign PRIME BOs go in `AMDGPU_CS` `AMDGPU_CHUNK_ID_BO_HANDLES` (`AmdGpuBoListIn`). |
| D5 | `AMDGPU_USERQ` primary + `AMDGPU_CS` fallback behind `QueueSubmitter`; CPU wait on VM timeline before `AMDGPU_USERQ_OP_CREATE`; `AMDGPU_USERQ_OP_FREE` before releasing queue-backing BOs; `PKT3_FENCE_WAIT_MULTI` (`0xD1`, chunked up to 32 fences on dGPU) + `PKT3_RELEASE_MEM` + `PKT3_PROTECTED_FENCE_SIGNAL` (`0xD0`); inverted `USERQ_WAIT` `dma_resv` BO-handle polarity (`bo_read_handles = foreign_write_bos`, `bo_write_handles = foreign_read_bos`). |
| D6 | Dedicated sub-1 TiB VA zone (`[max(va_off, 0x1000_0000), min(va_max, 0x100_0000_0000))`) for 32-bit-shifted base registers; main zone `[0x100_0000_0000, va_max)`. |

## Versions

No new external crates are added. Uses existing `libc`, `nix`, `log`, `static_assertions`.

## Phase Dependency Graph

M1 phases execute sequentially in the M1 worktree (`1.1 -> 1.2 -> 1.3 -> 1.4`) while running in parallel with M2 (`M2_PLAN.md`) in a separate worktree:

```text
Phase 1.1 (ioctl + device open)
   │
   ▼
Phase 1.2 (VA allocator + refcounted GEM/BO memory + VM timeline)
   │
   ▼
Phase 1.3 (PM4 builder + drm_syncobj bridge)
   │
   ▼
Phase 1.4 (QueueSubmitter: USERQ + CS + PendingFrame + live HW roundtrip tests)
```

---

## Phase 1.1 — Raw DRM/AMDGPU Ioctls & GFX1100 Device Open

**Goal:** Define exact Linux DRM and AMDGPU uAPI structs/ioctl request codes and implement `AmdGpuDevice::open_from_drm` with strict `"amdgpu"` + GFX1100 (`11.0.0`) validation.

**Edit:**
- `src/render/mod.rs` (add `pub(crate) mod amdgpu;`)
- `src/render/amdgpu/mod.rs` (create)
- `src/render/amdgpu/ioctl.rs` (create)
- `src/render/amdgpu/device.rs` (create)

**Contracts:**

In `src/render/amdgpu/ioctl.rs`, define exact `#[repr(C)]` structs matching `/usr/include/drm/drm.h` and `/usr/include/drm/amdgpu_drm.h` (verified against host `cc`), with `static_assertions::const_assert_eq!` on every struct size and exact `DRM_IOW` vs `DRM_IOWR` directions:

| Type | Exact Size (bytes) | Ioctl Nr & Direction |
|---|---:|---|
| `DrmVersion` | 64 | `DRM_IOWR(0x00, DrmVersion)` |
| `DrmGemClose` | 8 | `DRM_IOW(0x09, DrmGemClose)` |
| `DrmPrimeHandle` | 12 | `DRM_IOWR(0x2E, DrmPrimeHandle)` |
| `DrmSyncobjCreate` | 8 | `DRM_IOWR(0xBF, DrmSyncobjCreate)` |
| `DrmSyncobjDestroy` | 8 | `DRM_IOWR(0xC0, DrmSyncobjDestroy)` |
| `DrmSyncobjHandle` | 24 | `DRM_IOWR(0xC1, ..)` (handle→fd) / `DRM_IOWR(0xC2, ..)` (fd→handle) |
| `DrmSyncobjWait` | 40 | `DRM_IOWR(0xC3, DrmSyncobjWait)` |
| `DrmSyncobjArray` | 16 | `DRM_IOWR(0xC4, ..)` (reset) / `DRM_IOWR(0xC5, ..)` (signal) |
| `DrmSyncobjTimelineWait` | 48 | `DRM_IOWR(0xCA, DrmSyncobjTimelineWait)` |
| `AmdGpuGemCreate` (union of `In`=32B, `Out`=8B) | 32 | `DRM_IOWR(0x40, AmdGpuGemCreate)` |
| `AmdGpuGemMmap` (union of `In`=8B, `Out`=8B) | 8 | `DRM_IOWR(0x41, AmdGpuGemMmap)` |
| `AmdGpuCtx` (union of `In`=16B, `Out`=16B union `{alloc: 8B, state: 16B, pstate: 8B}`) | 16 | `DRM_IOWR(0x42, AmdGpuCtx)` |
| `AmdGpuBoListIn` | 24 | (chunk payload for `AMDGPU_CHUNK_ID_BO_HANDLES`, `length_dw = 6`) |
| `AmdGpuBoListEntry` | 8 | (array element pointed to by `AmdGpuBoListIn.bo_info_ptr`) |
| `AmdGpuCsChunk` | 16 | (chunk descriptor pointed to by `AmdGpuCsIn.chunks` array of `u64` ptrs) |
| `AmdGpuCs` (union of `In`=24B, `Out`=8B) | 24 | `DRM_IOWR(0x44, AmdGpuCs)` |
| `AmdGpuCsChunkIb` | 32 | (chunk payload for `AMDGPU_CHUNK_ID_IB`, `length_dw = 8`) |
| `AmdGpuCsChunkSem` | 4 | (chunk payload for `AMDGPU_CHUNK_ID_SYNCOBJ_IN`/`OUT`) |
| `AmdGpuInfo` | 32 | **`DRM_IOW(0x45, AmdGpuInfo)`** |
| `AmdGpuInfoDevice` | 440 | (output buffer for `AMDGPU_INFO_DEV_INFO = 0x16`) |
| `AmdGpuInfoHwIp` | 40 | (output buffer for `AMDGPU_INFO_HW_IP_INFO = 0x02`, includes 4B trailing pad) |
| `AmdGpuInfoUqMetadataGfx` | 16 | (output buffer for `AMDGPU_INFO_UQ_FW_AREAS = 0x24`) |
| `AmdGpuGemVa` | 64 | **`DRM_IOW(0x48, AmdGpuGemVa)`** |
| `AmdGpuUserq` (union of `In`=72B, `Out`=8B) | 72 | `DRM_IOWR(0x56, AmdGpuUserq)` |
| `AmdGpuUserqMqdGfx11` | 16 | (pointed to by `AmdGpuUserqIn.mqd`, `mqd_size = 16`) |
| `AmdGpuUserqSignal` | 48 | `DRM_IOWR(0x57, AmdGpuUserqSignal)` |
| `AmdGpuUserqFenceInfo` | 16 | (array element in `AmdGpuUserqWait.out_fences`) |
| `AmdGpuUserqWait` | 72 | `DRM_IOWR(0x58, AmdGpuUserqWait)` |

Ioctl request-code helpers (Linux x86_64 `_IOC` encoding):
```rust
const DRM_IOCTL_BASE: u64 = b'd' as u64;
const fn drm_ioc(dir: u64, nr: u64, size: usize) -> libc::c_ulong {
    ((dir << 30) | ((size as u64) << 16) | (DRM_IOCTL_BASE << 8) | nr) as libc::c_ulong
}
const fn drm_iow<T>(nr: u64) -> libc::c_ulong { drm_ioc(1, nr, core::mem::size_of::<T>()) }
const fn drm_iowr<T>(nr: u64) -> libc::c_ulong { drm_ioc(3, nr, core::mem::size_of::<T>()) }
```

Constants in `ioctl.rs`:
```rust
pub const AMDGPU_FAMILY_GC_11_0_0: u32 = 145;
pub const GFX1100_IP_DISCOVERY_VERSION: u32 = 0x000b_0000;
pub const AMDGPU_HW_IP_GFX: u32 = 0;

pub const AMDGPU_GEM_DOMAIN_GTT: u64 = 0x2;
pub const AMDGPU_GEM_DOMAIN_VRAM: u64 = 0x4;
pub const AMDGPU_GEM_DOMAIN_DOORBELL: u64 = 0x40;

pub const AMDGPU_GEM_CREATE_CPU_ACCESS_REQUIRED: u64 = 1 << 0;
pub const AMDGPU_GEM_CREATE_NO_CPU_ACCESS: u64 = 1 << 1;
pub const AMDGPU_GEM_CREATE_CPU_GTT_USWC: u64 = 1 << 2;
pub const AMDGPU_GEM_CREATE_VRAM_CLEARED: u64 = 1 << 3;
pub const AMDGPU_GEM_CREATE_VM_ALWAYS_VALID: u64 = 1 << 6;
pub const AMDGPU_GEM_CREATE_UNCACHED: u64 = 1 << 14;

pub const AMDGPU_VA_OP_MAP: u32 = 1;
pub const AMDGPU_VA_OP_UNMAP: u32 = 2;
pub const AMDGPU_VM_PAGE_READABLE: u32 = 1 << 1;
pub const AMDGPU_VM_PAGE_WRITEABLE: u32 = 1 << 2;
pub const AMDGPU_VM_PAGE_EXECUTABLE: u32 = 1 << 3;
pub const AMDGPU_VM_MTYPE_DEFAULT: u32 = 0 << 5;
pub const AMDGPU_VM_MTYPE_UC: u32 = 4 << 5;

pub const AMDGPU_INFO_HW_IP_INFO: u32 = 0x02;
pub const AMDGPU_INFO_DEV_INFO: u32 = 0x16;
pub const AMDGPU_INFO_UQ_FW_AREAS: u32 = 0x24;

pub const AMDGPU_CTX_OP_ALLOC_CTX: u32 = 1;
pub const AMDGPU_CTX_OP_FREE_CTX: u32 = 2;

pub const AMDGPU_USERQ_OP_CREATE: u32 = 1;
pub const AMDGPU_USERQ_OP_FREE: u32 = 2;
pub const AMDGPU_USERQ_CREATE_FLAGS_QUEUE_PRIORITY_NORMAL_LOW: u32 = 0;

pub const AMDGPU_CHUNK_ID_IB: u32 = 0x01;
pub const AMDGPU_CHUNK_ID_SYNCOBJ_IN: u32 = 0x04;
pub const AMDGPU_CHUNK_ID_SYNCOBJ_OUT: u32 = 0x05;
pub const AMDGPU_CHUNK_ID_BO_HANDLES: u32 = 0x06;

pub const DRM_SYNCOBJ_CREATE_SIGNALED: u32 = 1 << 0;
pub const DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_IMPORT_SYNC_FILE: u32 = 1 << 0;
pub const DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_EXPORT_SYNC_FILE: u32 = 1 << 0;
pub const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL: u32 = 1 << 0;
pub const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT: u32 = 1 << 1;
```

In `src/render/amdgpu/device.rs`:
```rust
#[derive(Clone, Debug)]
pub struct Gfx11DeviceInfo {
    pub device_id: u32,
    pub family: u32,
    pub ip_discovery_version: u32,
    pub num_shader_engines: u32,
    pub num_shader_arrays_per_engine: u32,
    pub cu_active_number: u32,
    pub num_rb_pipes: u32,
    pub virtual_address_offset: u64,
    pub virtual_address_max: u64,
    pub virtual_address_alignment: u32,
    pub gart_page_size: u32,
    pub ib_start_alignment: u32,
    pub ib_size_alignment: u32,
    pub available_gfx_rings: u32,
    pub userq_ip_mask: u32,
    pub userq_num_slots: u32,
}

pub struct AmdGpuDevice {
    fd: OwnedFd,
    device_id: RenderDeviceId,
    info: Gfx11DeviceInfo,
}
```
Methods: `open_from_drm(source_fd: RawFd) -> Result<Rc<Self>, String>`, `open_from_path(path: &Path) -> Result<Rc<Self>, String>`, `fd(&self) -> BorrowedFd<'_>`, `raw_fd(&self) -> RawFd`, `device_id(&self) -> RenderDeviceId`, `info(&self) -> &Gfx11DeviceInfo`, `supports_gfx_userq(&self) -> bool`.
Pure helper `validate_gfx1100(driver_name: &str, dev: &AmdGpuInfoDevice, hw_ip: &AmdGpuInfoHwIp) -> Result<Gfx11DeviceInfo, String>` for unit testing without hardware.

**Steps:**
1. Add `pub(crate) mod amdgpu;` to `src/render/mod.rs`.
2. Create `src/render/amdgpu/ioctl.rs` with all verified `#[repr(C)]` structs, `const_assert_eq!` size checks, `EINTR`/`EAGAIN`-retrying `ioctl_raw` (matching `libdrm`'s `drmIoctl`, required because `DRM_IOCTL_AMDGPU_CS` returns `-EAGAIN` when a foreign PRIME BO needs VM re-validation), and Phase 1.1 wrappers (`drm_version_name`, `amdgpu_info_device`, `amdgpu_info_hw_ip`).
3. Create `src/render/amdgpu/device.rs` implementing `validate_gfx1100` and a shared `from_owned_fd(OwnedFd)` helper called by both `open_from_drm` (via `crate::drm::node::open_matching_render_node(source_fd)`) and `open_from_path` (opens path then calls `open_matching_render_node`): verifies `drm_version_name(&fd) == "amdgpu"` BEFORE any driver-private `AMDGPU` ioctl, queries `DEV_INFO` and `HW_IP_INFO(AMDGPU_HW_IP_GFX, 0)`, verifies `dev.family == AMDGPU_FAMILY_GC_11_0_0`, `hw_ip.ip_discovery_version == 0x000b_0000`, `(userq_ip_mask & 1) != 0 || available_rings != 0`, and `virtual_address_max > virtual_address_offset`.
4. Create `src/render/amdgpu/mod.rs` exporting `device` and `ioctl`, plus a `#[cfg(test)]` helper `open_test_navi31() -> Option<Rc<AmdGpuDevice>>` that scans `/dev/dri/renderD*` and opens the first GFX1100 node (returning `None` if absent).

**Tests:**
- `ioctl_struct_sizes_and_offsets_match_linux_uapi` (verifies all 28 struct sizes plus `offset_of!` for `AmdGpuInfoDevice`: `virtual_address_offset == 144`, `high_va_offset == 336`, `shadow_size == 420`, `userq_ip_mask == 436`).
- `validate_gfx1100_rejects_wrong_driver_ip_or_no_queues` (rejects `"i915"`, wrong family, `11.0.2`, `11.0.3`, `10.3.0`, and `userq_ip_mask == 0 && available_rings == 0`; accepts `family == AMDGPU_FAMILY_GC_11_0_0` + `11.0.0` with `userq_ip_mask == 1, available_rings == 0` and with `userq_ip_mask == 0, available_rings == 1`).
- `live_open_navi31_render_node` (skips cleanly if `open_test_navi31()` returns `None`; verifies `family == AMDGPU_FAMILY_GC_11_0_0`, `ip_discovery_version == 0x0b0000`, `ib_start_alignment == 32`, `ib_size_alignment == 32`, `gart_page_size >= 4096`; opens a second device via `AmdGpuDevice::open_from_drm(dev1.raw_fd())` to exercise `open_matching_render_node` live and asserts distinct `RenderDeviceId`s and distinct raw fds).

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema render::amdgpu` passes with 0 warnings.

**Commit:** `Add AMDGPU ioctl wrappers and GFX1100 device open`

---

## Phase 1.2 — Partitioned 48-Bit VA Allocator, Refcounted GEM/BO Memory Manager & VM Timeline

**Goal:** Implement the partitioned 48-bit GPU VA allocator (sub-1 TiB zone + main zone), refcounted GEM handle table, BO allocation/mmap/PRIME-import with strict rollback invariants, and async GPUVM timeline syncobj tracking.

**Edit:**
- `src/render/amdgpu/ioctl.rs` (add wrappers: `gem_create`, `gem_close`, `gem_mmap_offset`, `gem_va`, `prime_fd_to_handle`, `syncobj_create`, `syncobj_destroy`, `syncobj_timeline_wait`, `monotonic_deadline_nsec`)
- `src/render/amdgpu/va.rs` (create)
- `src/render/amdgpu/memory.rs` (create)
- `src/render/amdgpu/device.rs` (add `memory: RefCell<GpuMemory>` inside `AmdGpuDevice`, created in `from_owned_fd`, VM timeline syncobj destroyed on `AmdGpuDevice::drop`)
- `src/render/amdgpu/mod.rs` (export `va`, `memory`)

**Contracts:**

In `src/render/amdgpu/va.rs`:
```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VaZone {
    Low32BitBase,
    Main,
}

#[derive(Debug)]
pub struct VaAllocator { /* sorted non-overlapping coalescing free-lists per zone */ }

impl VaAllocator {
    pub fn new(va_start: u64, va_end: u64, min_align: u64) -> Result<Self, String>;
    pub fn alloc(&mut self, zone: VaZone, size: u64, align: u64) -> Result<u64, String>;
    pub fn free(&mut self, zone: VaZone, addr: u64, size: u64);
}
```
Validation & invariants:
- `LOW_ZONE_START` = checked align-up of `va_start.max(0x1000_0000)` to `min_align`; `va_end_aligned = va_end & !(min_align - 1)`; `ONE_TIB = 1u64 << 40`.
- `VaAllocator::new` rejects `min_align < 4096 || !min_align.is_power_of_two() || va_end_aligned <= LOW_ZONE_START` or `LOW_ZONE_START >= ONE_TIB` when `va_end_aligned > ONE_TIB`.
- If `va_end_aligned > ONE_TIB`: `Low32BitBase = [LOW_ZONE_START, ONE_TIB)`, `Main = [ONE_TIB, va_end_aligned)`.
- If `va_end_aligned <= ONE_TIB`: if `va_end_aligned - LOW_ZONE_START < 2 * min_align`, return `Err`; otherwise split at midpoint aligned to `min_align` (first half `Low32BitBase`, second half `Main`), guaranteeing non-empty intervals.
- `alloc` rejects `size == 0`, `!align.is_power_of_two()`, or arithmetic overflow; rounds `size` up to `min_align` and clamps `align = align.max(min_align)`.
- `free` rounds `size` up to `min_align` and coalesces adjacent intervals.

In `src/render/amdgpu/memory.rs`:
Exact `BoDomain` → `(domains, domain_flags, va_mtype, vm_mapped)` mapping:

| `BoDomain` | `domains` | `domain_flags` | `va_mtype` | VM-mapped? | CPU map allowed? |
|---|---|---|---|---|---|
| `Vram` | `VRAM` | `VM_ALWAYS_VALID \| NO_CPU_ACCESS` | `MTYPE_DEFAULT` | yes | **no** (error if `map_cpu`) |
| `GttWriteCombined` | `GTT` | `VM_ALWAYS_VALID \| CPU_GTT_USWC` | `MTYPE_DEFAULT` | yes | yes |
| `GttCacheable` | `GTT` | `VM_ALWAYS_VALID` (no `USWC`) | `MTYPE_DEFAULT` | yes | yes |
| `GttUncached` | `GTT` | `VM_ALWAYS_VALID \| UNCACHED` | `MTYPE_UC` | yes | yes |
| `VramUncached` | `VRAM` | `VM_ALWAYS_VALID \| NO_CPU_ACCESS \| UNCACHED` | `MTYPE_UC` | yes | **no** |
| `Doorbell` | `DOORBELL` | `0` (NOT `VM_ALWAYS_VALID`) | n/a | **no** | yes |

Methods on `AmdGpuDevice`:
- `alloc_bo(self: &Rc<Self>, domain: BoDomain, zone: VaZone, size: u64, align: u64, map_cpu: bool, executable: bool) -> Result<GpuBo, String>`
  - Rejects `size == 0`; rejects `align != 0 && !align.is_power_of_two()`; rejects `map_cpu == true` for `Vram` / `VramUncached`; computes checked page-rounded `bo_size` using `page_size = (self.info.gart_page_size as u64).max(4096)` and `bo_align = align.max(page_size)` **before** calling `gem_create` (so `Doorbell` is validated identically).
  - Calls `gem_create(bo_size, bo_align, domains, domain_flags)`.
  - If VM-mapped: allocates VA via `VaAllocator::alloc(zone, bo_size, bo_align)`; computes `next_point = self.vm_timeline_point + 1`; calls `gem_va(MAP)` passing `vm_timeline_syncobj_out = self.vm_timeline_syncobj`, `vm_timeline_point = next_point`, flags `READABLE | WRITEABLE | (EXECUTABLE if executable) | va_mtype`.
    - **Rollback invariant:** If `gem_va` fails, free VA and call `gem_close(handle)` — do **NOT** advance `self.vm_timeline_point`! Only set `self.vm_timeline_point = next_point` on `Ok(())`.
  - If `map_cpu`: calls `gem_mmap_offset(handle)` then `libc::mmap(NULL, bo_size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, mmap_offset)`. On failure, unmap VA (if mapped), free VA, close GEM handle, return `Err`.
  - Inserts `HandleEntry { refcount: 1, va, size: bo_size, zone, is_foreign: false }` into `HandleTable`.
- `import_dmabuf_bo(self: &Rc<Self>, fd: BorrowedFd<'_>, min_size: u64) -> Result<GpuBo, String>`
  - Determines full BO byte length via `libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_END)` (rejecting `< 0` or `0`), verifies `min_size <= bo_size` and `bo_size % page_size == 0`, setting `map_size = bo_size` (never rounding past `bo_size`).
  - Calls `DRM_IOCTL_PRIME_FD_TO_HANDLE`.
  - Checks `HandleTable`: if `handle` already exists, verifies `map_size <= entry.size` (if that check fails, return `Err` **without** calling `gem_close(handle)`, because `PRIME_FD_TO_HANDLE` does not refcount GEM handles in the kernel), increments `entry.refcount`, and returns `GpuBo` sharing `(entry.va, entry.size)` without re-mapping!
  - Otherwise allocates VA in `VaZone::Main`, calls `gem_va(MAP, READABLE | WRITEABLE | MTYPE_DEFAULT)` with `vm_timeline_syncobj_out` + `next_point`; on error rolls back VA + `gem_close` without advancing `vm_timeline_point`; on success advances `vm_timeline_point` and inserts `HandleEntry { refcount: 1, va: Some(va), size: map_size, zone: VaZone::Main, is_foreign: true }`.
- `vm_timeline_syncobj(&self) -> u32`, `latest_vm_timeline_point(&self) -> u64`, `wait_vm_timeline_cpu(&self, timeout: Duration) -> Result<(), String>`:
  - If `point == 0`, returns `Ok(())`. Otherwise calls `syncobj_timeline_wait` with `CLOCK_MONOTONIC + timeout` (clamped to `i64::MAX`), `DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT`.
- `GpuBo`:
  - `handle(&self) -> u32`, `va(&self) -> Option<u64>`, `size(&self) -> u64`, `is_foreign(&self) -> bool`
  - `as_slice(&self) -> Option<&[u8]>`, `as_mut_slice(&mut self) -> Option<&mut [u8]>`, `mapped_ptr(&self) -> Option<*mut u8>`
  - `Drop`: `libc::munmap` if mapped; decrement `HandleTable` refcount; ONLY when refcount hits `0`, call `gem_va(UNMAP)` (if `va.is_some()`), free VA in `VaAllocator`, and call `gem_close(handle)`.

**Steps:**
1. Add GEM/PRIME/VA/syncobj-timeline wrappers and `monotonic_deadline_nsec` to `src/render/amdgpu/ioctl.rs`.
2. Create `src/render/amdgpu/va.rs` implementing `VaAllocator`.
3. Create `src/render/amdgpu/memory.rs` implementing `BoDomain`, `GpuMemory`, `HandleTable`, and `GpuBo`.
4. Wire `GpuMemory` into `AmdGpuDevice` (creating `vm_timeline_syncobj` inside `from_owned_fd` so both `open_from_drm` and `open_from_path` initialize it, destroying it in `AmdGpuDevice::drop`).
5. Export `va` and `memory` in `src/render/amdgpu/mod.rs`.

**Tests:**
- `va_allocator_zones_alignment_coalescing_and_validation` (invalid args rejected, sub-1 TiB invariant for `Low32BitBase`, `>= 1 TiB` for `Main`, 256B/64KiB/2MiB alignment, full-capacity alloc/free/realloc coalescing, overflow/OOM errors).
- `live_alloc_domains_and_cpu_map` (on Navi 31: allocate `GttWriteCombined`, `GttCacheable`, `GttUncached`, `Vram`, `VramUncached` across both zones; verify `Vram` with `map_cpu=true` returns `Err`; verify write/read on CPU-mapped BOs; verify `wait_vm_timeline_cpu` succeeds; drop cleanly).
- `live_prime_import_refcounts_duplicate_handle` (on Navi 31: create a linear GBM `DmaBuf` via `GbmDevice`, import its fd twice into one `AmdGpuDevice`, assert identical `handle()` and `va()`, drop first, verify handle remains mapped and `wait_vm_timeline_cpu` succeeds, then drop second).

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema render::amdgpu` passes with 0 warnings.

**Commit:** `Add AMDGPU VA allocator, refcounted BO manager, and VM timeline`

---

## Phase 1.3 — PM4 Type-3 Packet Builder & `drm_syncobj` Sync Bridge

**Goal:** Implement the GFX1100 PM4 Type-3 command buffer builder (for M1's queue/sync/writeback packets, padded to 32-byte / 8-dword alignment) and RAII `SyncObj` wrapper bridging `drm_syncobj` and `sync_file` fds.

**Edit:**
- `src/render/amdgpu/ioctl.rs` (add binary syncobj wrappers: `syncobj_import_sync_file`, `syncobj_export_sync_file`, `syncobj_wait`, `syncobj_reset`, `syncobj_signal`)
- `src/render/amdgpu/pm4.rs` (create)
- `src/render/amdgpu/sync.rs` (create)
- `src/render/amdgpu/mod.rs` (export `pm4`, `sync`)

**Contracts:**

In `src/render/amdgpu/pm4.rs` (only packets actively used by M1; 3D context/draw packets are added cleanly in M3a where they have live callers):
```rust
pub const PKT3_NOP: u8 = 0x10;
pub const PKT3_WRITE_DATA: u8 = 0x37;
pub const PKT3_INDIRECT_BUFFER: u8 = 0x3F;
pub const PKT3_RELEASE_MEM: u8 = 0x49;
pub const PKT3_PROTECTED_FENCE_SIGNAL: u8 = 0xD0; // Mesa sid.h:291, GFX11 USERQ seq64 signal
pub const PKT3_FENCE_WAIT_MULTI: u8 = 0xD1;       // Mesa sid.h:292, GFX11 USERQ multi-fence wait
pub const GFX11_NOP_EMPTY: u32 = 0xFFFF_1000;     // 1-dword Type-3 NOP (count = 0x3FFF, 0 body dwords)

#[inline]
pub const fn pkt3_header(opcode: u8, body_dwords: usize) -> u32 {
    debug_assert!(body_dwords >= 1 && body_dwords <= 0x3FFF);
    (3u32 << 30) | (((body_dwords - 1) as u32 & 0x3FFF) << 16) | ((opcode as u32) << 8)
}
```
Methods on `Pm4Builder` (`dwords: Vec<u32>`):
- `nop(&mut self, body_dwords: usize)` (`body_dwords >= 1`)
- `pad_to_dwords(&mut self, align_dw: usize)` — pads `self.dwords.len()` to a multiple of `align_dw` (for `rem == 1`, pushes `GFX11_NOP_EMPTY`; for `rem >= 2`, calls `self.nop(rem - 1)`).
- `write_data_mem(&mut self, dst_va: u64, data: &[u32])` (`PKT3_WRITE_DATA`, `body = 3 + data.len()`, `dw1 = (5 << 8) | (1 << 20)` = `DST_SEL_MEMORY | WR_CONFIRM`, `dst_va as u32`, `(dst_va >> 32) as u32`, `data...`; no-op if `data.is_empty()`).
- `indirect_buffer(&mut self, ib_va: u64, ib_dwords: u32, valid_bit: bool)` (`PKT3_INDIRECT_BUFFER`, `body = 3`, `ib_va as u32`, `(ib_va >> 32) as u32`, `(ib_dwords & 0xFFFFF) | if valid_bit { 1 << 23 } else { 0 }`).
- `fence_wait_multi(&mut self, fences: &[(u64, u64)])` — chunks into groups of at most `32` fences (`PKT3_FENCE_WAIT_MULTI`, `body = 1 + 4 * chunk.len()`, `dw1 = 1 | (1 << 1) | (4 << 16)` = `S_D10_ENGINE_SEL(1) | S_D10_PREEMPTABLE(1) | S_D10_POLL_INTERVAL(4)`, then per fence `va as u32`, `(va >> 32) as u32`, `val as u32`, `(val >> 32) as u32`).
- `release_mem_fence64(&mut self, dst_va: u64, seq: u64, flush_all_caches: bool)` (`PKT3_RELEASE_MEM`, `body = 7`):
  - `dw1 = 0x14 | (5 << 8) | (1 << 12) | (1 << 13) | (1 << 21) | (1 << 22) | (3 << 25)` (`CACHE_FLUSH_AND_INV_TS_EVENT | EVENT_INDEX(5) | GLM_WB | GLM_INV | GL2_WB | GCR_SEQ | CACHE_POLICY(3)`) `| if flush_all_caches { (1 << 14) | (1 << 15) | (1 << 20) } else { 0 }` (`GLV_INV | GL1_INV | GL2_INV`).
  - `dw2 = 2 << 29` (`DATA_SEL = 2`, 64-bit immediate write; `INT_SEL = 0`).
  - `dw3 = dst_va as u32`, `dw4 = (dst_va >> 32) as u32`, `dw5 = seq as u32`, `dw6 = (seq >> 32) as u32`, `dw7 = 0`.
- `protected_fence_signal(&mut self)` — pushes `[pkt3_header(PKT3_PROTECTED_FENCE_SIGNAL, 1), 0]`.

In `src/render/amdgpu/sync.rs`:
```rust
pub struct SyncObj {
    device: Rc<AmdGpuDevice>,
    handle: u32,
}

impl SyncObj {
    pub fn new(device: &Rc<AmdGpuDevice>, signaled: bool) -> Result<Self, String>;
    pub fn from_sync_file(device: &Rc<AmdGpuDevice>, sync_file: BorrowedFd<'_>) -> Result<Self, String>;
    pub fn handle(&self) -> u32;
    pub fn export_sync_file(&self) -> Result<OwnedFd, String>;
    pub fn is_signaled(&self) -> bool;
    pub fn wait_cpu(&self, timeout: Duration) -> Result<(), String>;
    pub fn signal_cpu(&self) -> Result<(), String>;
    pub fn reset(&self) -> Result<(), String>;
}
```
Delicate `SyncObj` rules (verified against `drm_syncobj.c` and `src/sync.rs`):
- `from_sync_file`: create `let obj = Self::new(device, false)?;` **first** (so `Drop` cleans up `handle` on error!), then call `DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE` with `handle = obj.handle`, `fd = sync_file.as_raw_fd()`, `flags = DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_IMPORT_SYNC_FILE`.
- `is_signaled`: calls `DRM_IOCTL_SYNCOBJ_WAIT` with `timeout_nsec = 0`, `flags = DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL` (NO `WAIT_FOR_SUBMIT`). Returns `true` on `Ok`, `false` on `libc::ETIME` or `libc::EINVAL` (empty/unsignaled syncobj returns `-EINVAL` when `WAIT_FOR_SUBMIT` is unset).
- `wait_cpu(timeout)`: computes `deadline = monotonic_deadline_nsec(timeout)?` (absolute `CLOCK_MONOTONIC` ns clamped to `i64::MAX`), calls `DRM_IOCTL_SYNCOBJ_WAIT` with `flags = DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT`. Maps `ETIME` to a clear timeout error string.
- `Drop`: calls `syncobj_destroy(device.raw_fd(), self.handle)`.

**Steps:**
1. Add binary syncobj wrappers (`import_sync_file`, `export_sync_file`, `wait`, `reset`, `signal`) to `src/render/amdgpu/ioctl.rs`.
2. Create `src/render/amdgpu/pm4.rs` implementing `Pm4Builder`.
3. Create `src/render/amdgpu/sync.rs` implementing `SyncObj`.
4. Export `pm4` and `sync` in `src/render/amdgpu/mod.rs`.

**Tests:**
- `pm4_packet_headers_and_payloads_match_gfx11_spec` (golden dword checks for `nop`, `GFX11_NOP_EMPTY`, `pad_to_dwords(8)` across every remainder `0..8`, `write_data_mem`, `indirect_buffer`, `fence_wait_multi` including 35-fence chunking into 32+3, `release_mem_fence64`, `protected_fence_signal`).
- `live_syncobj_signal_export_import_roundtrip` (on Navi 31: signaled `SyncObj` → `export_sync_file` → `from_sync_file` → `is_signaled()` & `wait_cpu()`; unsignaled `SyncObj` → `is_signaled() == false` → `signal_cpu()` → `is_signaled() == true` → `reset()` → `is_signaled() == false`).

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema render::amdgpu` passes with 0 warnings.

**Commit:** `Add GFX11 PM4 packet builder and drm_syncobj sync bridge`

---

## Phase 1.4 — `QueueSubmitter` (`USERQ` Primary + `CS` Fallback), `PendingFrame`, and Live Hardware Roundtrip Tests

**Goal:** Implement the `QueueSubmitter` layer (`UserqSubmitter` + `CsSubmitter`), `PendingFrame` retirement, and prove live GPU command execution, memory writeback, `sync_file` chaining, and foreign PRIME BO submission on Navi 31.

**Edit:**
- `src/render/amdgpu/ioctl.rs` (add wrappers: `amdgpu_ctx_alloc`, `amdgpu_ctx_free`, `amdgpu_cs`, `amdgpu_info_uq_fw_areas_gfx`, `amdgpu_userq_create`, `amdgpu_userq_free`, `amdgpu_userq_wait`, `amdgpu_userq_signal`)
- `src/render/amdgpu/submit.rs` (create)
- `src/render/amdgpu/mod.rs` (export `submit`)

**Contracts:**

In `src/render/amdgpu/submit.rs`:
```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransportKind {
    Userq,
    Cs,
}

pub struct SubmitRequest<'a> {
    /// 32-byte aligned GPU VA of the PM4 indirect buffer.
    pub ib_va: u64,
    /// Number of dwords in the IB; must satisfy `0 < ib_dwords <= 0xFFFFF` and `ib_dwords % 8 == 0`.
    pub ib_dwords: u32,
    /// Foreign PRIME dma-buf BO handles read by this submission (sampled textures).
    pub foreign_read_bos: &'a [u32],
    /// Foreign PRIME dma-buf BO handles written by this submission (external output target).
    pub foreign_write_bos: &'a [u32],
    /// Binary drm_syncobj handles to wait on before executing this submission.
    pub wait_syncobjs: &'a [u32],
    /// Latest VM timeline point to wait on (used by USERQ; ignored by CS).
    pub vm_timeline_point: u64,
}

pub struct PendingFrame {
    completion: SyncObj,
    resources: Option<Box<dyn Any>>,
}

impl Drop for PendingFrame {
    fn drop(&mut self) {
        if !self.completion.is_signaled() {
            if let Err(err) = self.completion.wait_cpu(Duration::from_secs(2)) {
                log::warn!("PendingFrame dropped while unsignaled and wait failed: {err}");
            }
        }
        self.resources.take();
    }
}

impl PendingFrame {
    pub fn is_signaled(&self) -> bool;
    pub fn wait_cpu(&self, timeout: Duration) -> Result<(), String>;
    pub fn export_sync_file(&self) -> Result<OwnedFd, String>;
    pub fn syncobj_handle(&self) -> u32;
}

pub struct QueueSubmitter { /* enum Userq(UserqSubmitter) | Cs(CsSubmitter) */ }

impl QueueSubmitter {
    pub fn new(device: &Rc<AmdGpuDevice>) -> Result<Self, String>;
    pub fn kind(&self) -> TransportKind;
    pub fn submit(
        &mut self,
        request: &SubmitRequest<'_>,
        retained: Box<dyn Any>,
    ) -> Result<PendingFrame, String>;
}
```
Transport selection policy in `QueueSubmitter::new`:
- If `device.supports_gfx_userq()`: attempt `UserqSubmitter::new(device)`. If it fails and `device.info().available_gfx_rings != 0`, log warning and fall back to `CsSubmitter::new(device)`; otherwise return the error.
- Else: log info that kernel user queues are disabled and initialize `CsSubmitter::new(device)`.

Delicate `UserqSubmitter` contracts:
1. **Init:**
   - Query `AMDGPU_INFO_UQ_FW_AREAS` setting `AmdGpuInfo.query_hw_ip.ip_type = AMDGPU_HW_IP_GFX`, `ip_instance = 0`; validate `shadow_size > 0 && csa_size > 0`.
   - `page_size = device.info().gart_page_size as u64`; if `page_size == 0 || page_size > 4096`, return `Err(...)` (kernel `mes_userqueue.c:71` rejects WPTR BO `> PAGE_SIZE`; returning `Err` allows `QueueSubmitter::new` to fall back cleanly to `CsSubmitter` without aborting).
   - Allocate:
     - `ring_bo`: `BoDomain::GttUncached`, `VaZone::Main`, `size = 65536 + page_size`, `align = page_size`, `map_cpu = true` (first 64 KiB = `16384`-dword ring; `user_fence_va = ring_bo.va() + 65536`, `user_fence_ptr = (ring_bo.mapped_ptr() + 65536) as *mut u64`). Volatile-write `0u64` to `user_fence_ptr`.
     - `wptr_bo`: `BoDomain::GttUncached`, `VaZone::Main`, `size = page_size` (`<= 4096`), `align = page_size`, `map_cpu = true`, `wptr_ptr = wptr_bo.mapped_ptr() as *mut u64`. Volatile-write `0u64` to `wptr_ptr`.
     - `rptr_bo`: `BoDomain::VramUncached`, `VaZone::Main`, `size = page_size`, `align = page_size`, `map_cpu = false`.
     - `shadow_bo`: `BoDomain::Vram`, `VaZone::Main`, `size = shadow_size as u64`, `align = (shadow_alignment as u64).max(page_size)`, `map_cpu = false`.
     - `csa_bo`: `BoDomain::Vram`, `VaZone::Main`, `size = csa_size as u64`, `align = (csa_alignment as u64).max(page_size)`, `map_cpu = false`.
     - `doorbell_bo`: `BoDomain::Doorbell`, `VaZone::Main`, `size = page_size`, `align = page_size`, `map_cpu = true`, `doorbell_ptr = doorbell_bo.mapped_ptr() as *mut u64`.
   - Call `device.wait_vm_timeline_cpu(Duration::from_secs(5))?` **before** `amdgpu_userq_create`.
   - Call `AMDGPU_USERQ_OP_CREATE` (`ip_type = AMDGPU_HW_IP_GFX`, `doorbell_handle`, `doorbell_offset = 0`, `flags = AMDGPU_USERQ_CREATE_FLAGS_QUEUE_PRIORITY_NORMAL_LOW`, `queue_va = ring_bo.va()`, `queue_size = 65536`, `rptr_va = rptr_bo.va()`, `wptr_va = wptr_bo.va()`, `mqd = &AmdGpuUserqMqdGfx11 { shadow_va, csa_va }`, `mqd_size = 16`).
2. **Submit:**
   - Validate `request.ib_va % 32 == 0`, `request.ib_dwords > 0`, `request.ib_dwords <= 0xFFFFF`, `request.ib_dwords % 8 == 0`.
   - Deduplicate `foreign_write_bos` -> `write_bos` and `foreign_read_bos` -> `read_bos` excluding any handle already in `write_bos` (`WRITE` strictly dominates `READ` in both `USERQ_WAIT` and `USERQ_SIGNAL`). Helper passes `0u64` (never a dangling non-null Rust pointer) for any empty slice pointer in ioctl structs.
   - Pre-create completion `SyncObj::new(device, false)?` before touching the ring or doorbell so a syncobj failure never kicks GPU work and drops `retained` resources.
   - Two-call `AMDGPU_USERQ_WAIT` (`waitq_id = self.queue_id`, `bo_read_handles = &write_bos`, `bo_write_handles = &read_bos`, `syncobj_handles = request.wait_syncobjs`, and timeline `[device.vm_timeline_syncobj()]` / `[request.vm_timeline_point]` when `request.vm_timeline_point > 0`):
     - Call 1 with `num_fences = 0, out_fences = 0`.
     - If returned `args.num_fences == 0`: skip Call 2 (`fences = Vec::new()`).
     - Else: allocate `vec![AmdGpuUserqFenceInfo::default(); count]`, run Call 2, then **`fences.truncate(args.num_fences as usize)`** (critical: kernel deduplicates & completes non-userq fences synchronously in Call 2!).
   - Build ring packet slice via `Pm4Builder`:
     - `fence_wait_multi` for `fences` (if non-empty)
     - `indirect_buffer(request.ib_va, request.ib_dwords, true)`
     - Compute `final_next_wptr = self.next_wptr + builder.len() as u64 + 8 + 2` (8 dwords for `RELEASE_MEM`, 2 dwords for `PROTECTED_FENCE_SIGNAL` — so `RELEASE_MEM` writes the exact **`final_next_wptr`** that `wptr_ptr`, doorbell, and `Drop` wait on!).
     - `release_mem_fence64(self.user_fence_va, final_next_wptr, true)`
     - `protected_fence_signal()`
   - Define `const RING_DWORDS: u64 = 16384; const RING_USABLE_DWORDS: u64 = RING_DWORDS - 16;` (margin past the 2-dword `PROTECTED_FENCE_SIGNAL` trailer and prevents `wptr == rptr` full/empty wrap aliasing). Validate `builder.len() as u64 <= RING_USABLE_DWORDS`; spin-wait (with 5 s timeout) until `(self.next_wptr + builder.len() as u64).saturating_sub(read_volatile(user_fence_ptr as *const u64)) <= RING_USABLE_DWORDS`.
   - Copy dwords into ring at `(self.next_wptr + i) & (RING_DWORDS - 1)` using volatile `*mut u32` writes, advance `self.next_wptr = final_next_wptr`.
   - `fence(Ordering::SeqCst)` → `write_volatile(wptr_ptr as *mut u64, final_next_wptr)` → `fence(Ordering::SeqCst)` → `write_volatile(doorbell_ptr as *mut u64, final_next_wptr)`.
   - Call 48-byte `AMDGPU_USERQ_SIGNAL` (`queue_id`, `syncobj_handles = &[completion.handle()]`, `bo_read_handles = &read_bos`, `bo_write_handles = &write_bos`). If `AMDGPU_USERQ_SIGNAL` returns `Err`, perform the same bounded poll (`read_volatile(user_fence_ptr) >= final_next_wptr`, up to 2 s) before returning `Err` so `retained` BOs are never freed while GPU work is active.
3. **Drop:**
   - Bounded poll (up to 2 s) for `read_volatile(user_fence_ptr) >= self.next_wptr`.
   - Call `AMDGPU_USERQ_OP_FREE` with **all `AmdGpuUserqIn` fields zeroed except `op` and `queue_id`** BEFORE Rust drops the queue-backing BOs!

Delicate `CsSubmitter` contracts:
1. **Init:** `amdgpu_ctx_alloc` -> `ctx_id`.
2. **Submit:**
   - Validate `ib_va % 32 == 0`, `0 < ib_dwords <= 0xFFFFF`, `ib_dwords % 8 == 0`.
   - Create completion `SyncObj::new(device, false)?`.
   - Prepare chunks (`chunk_ptrs: Vec<u64>` pointing to each `AmdGpuCsChunk`, double-indirected into `AmdGpuCsIn.chunks`):
     - `AMDGPU_CHUNK_ID_IB` (`length_dw = 8`): `AmdGpuCsChunkIb { _pad: 0, flags: 0, va_start: ib_va, ib_bytes: ib_dwords * 4, ip_type: AMDGPU_HW_IP_GFX, ip_instance: 0, ring: 0 }`.
     - `AMDGPU_CHUNK_ID_BO_HANDLES` (`length_dw = 6`, only when deduplicated foreign BO union is non-empty): `AmdGpuBoListIn { operation: 0, list_handle: 0, bo_number: entries.len() as u32, bo_info_size: 8, bo_info_ptr: entries.as_ptr() as u64 }` where `entries: Vec<AmdGpuBoListEntry>` has `{ bo_handle, bo_priority: 0 }`.
     - `AMDGPU_CHUNK_ID_SYNCOBJ_IN` (`length_dw = wait_sems.len() as u32`, only if non-empty): `&[AmdGpuCsChunkSem]`.
     - `AMDGPU_CHUNK_ID_SYNCOBJ_OUT` (`length_dw = 1`): `&[AmdGpuCsChunkSem { handle: completion.handle() }]`.
   - Call `amdgpu_cs` with `ctx_id`, `bo_list_handle = 0`, `num_chunks`, `chunks = chunk_ptrs.as_ptr() as u64`.
3. **Drop:** `amdgpu_ctx_free(ctx_id)`.

**Steps:**
1. Add CTX, CS, UQ_FW_AREAS, and USERQ ioctl wrappers to `src/render/amdgpu/ioctl.rs`.
2. Create `src/render/amdgpu/submit.rs` implementing `PendingFrame`, `UserqSubmitter`, `CsSubmitter`, and `QueueSubmitter` (plus pure helper functions for ring-packet construction and `USERQ_WAIT`/`USERQ_SIGNAL` BO-polarity mapping so unit tests verify USERQ logic even on default `user_queue=-1` boots).
3. Export `submit` in `src/render/amdgpu/mod.rs`.

**Tests:**
- `userq_ring_wrapping_final_wptr_and_bo_polarity` (verifies ring wrap at 16384 dwords, `RELEASE_MEM` writes exact `final_next_wptr` after `PROTECTED_FENCE_SIGNAL`, `FENCE_WAIT_MULTI` 35-fence chunking, and `USERQ_WAIT` vs `USERQ_SIGNAL` BO polarity).
- `submit_rejects_invalid_ib_bounds_and_alignment` (rejects unaligned `ib_va`, `0` dwords, non-8-multiple dwords, `> 0xFFFFF` dwords).
- `live_gpu_write_data_and_release_mem_roundtrip` (on Navi 31: submits `PKT3_WRITE_DATA` + `PKT3_RELEASE_MEM` writing magic values to a CPU-mapped `GttUncached` BO, waits via exported `sync_file` with `crate::sync::wait_sync_file_cpu`, asserts exact magic values written by GPU).
- `live_gpu_sync_file_chaining` (on Navi 31: job 1 writes `1`, exports `sync_file`, job 2 imports as wait `SyncObj` and writes `2` to same VA; asserts final value is `2` and both `PendingFrame`s are signaled).
- `live_gpu_submit_with_foreign_prime_bo` (on Navi 31: imports two distinct linear GBM `DmaBuf`s via `import_dmabuf_bo` — passing one in `foreign_read_bos` and the other in `foreign_write_bos`, plus an overlapping handle test — submits a `NOP` + `WRITE_DATA` IB, verifies kernel accepts `AMDGPU_CHUNK_ID_BO_HANDLES` / `USERQ` BO lists and GPU completes cleanly!).

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema render::amdgpu` passes with 0 warnings (including all 3 live Navi 31 hardware submission tests!).

**Commit:** `Add AMDGPU USERQ and CS queue submitter with live hardware tests`
