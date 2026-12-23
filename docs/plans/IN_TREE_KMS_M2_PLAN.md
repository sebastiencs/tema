# In-Tree DRM/KMS (`src/kms/`) — Milestone 2 Plan

Milestone 2 migrates all 29 non-`src/drm.rs` files from external `drm` / `drm-ffi` / `drm-fourcc` to `crate::kms::*`, removes the dead `drm::buffer::{Buffer, PlanarBuffer}` impls from `src/gbm/gbm.rs`, replaces the raw `IMPORT_SYNC_FILE` ioctl workaround in `src/render/vulkan/mod.rs` with `KmsFd::syncobj_import_sync_file`, and adds minimal mechanical boundary adapters in `src/drm.rs` (`DrmFd::kms(&self)`, `Format.drm` cutover to `crate::kms::DrmFourcc`, and a temporary `drm_mode_to_kms` bridge). After Milestone 2, zero non-`src/drm.rs` files reference external `drm`, `drm_ffi`, or `drm_fourcc`.

## Prerequisites
- Milestone 1 is merged into branch `kms` (`0dc473f`: `src/kms/{abi,atomic,device,event,mod,syncobj,types}.rs` compiled and verified with 15 passing tests).
- All M2 worktrees MUST be cut from branch `kms` (not `wip`).

## Read First
- `docs/designs/IN_TREE_KMS_DESIGN.md` (§Public Contracts, §Milestones — Milestone 2)
- `src/kms/mod.rs`, `src/kms/types.rs`, `src/kms/device.rs`, `src/kms/syncobj.rs` (on branch `kms`)
- Phase-specific files listed in each phase's **Edit** section.

## What It Is, and What It Is Not
- **Is:** Full migration of all 29 non-`src/drm.rs` files to `crate::kms::*`, dead `PlanarBuffer`/`Buffer` cleanup in `src/gbm/gbm.rs`, and minimal mechanical boundary adapters in `src/drm.rs`.
- **Is not:** Migrating `src/drm.rs`'s internal KMS discovery, atomic commit, modeset/page-flip, property/blob, lease, or event-parsing code (Milestone 3); deleting `drm` / `drm-ffi` / `drm-fourcc` from `Cargo.toml` (Milestone 3); or removing `#![allow(dead_code)]` / `#[allow(unused_imports)]` from `src/kms/mod.rs` (Milestone 3).

## Decisions This Plan Relies On
| ID | Summary |
|---|---|
| Design §Public Contracts #1 | Flat `NonZeroU32` IDs (`SyncobjId`, `GemHandle`) replace `drm::control::syncobj::Handle` and raw `u32` handles. |
| Design §Public Contracts #2 | 16-variant `#[repr(u32)] crate::kms::DrmFourcc` replaces `drm::buffer::DrmFourcc` and `drm_fourcc::DrmFourcc`. |
| Design §Public Contracts #3 | `crate::kms::Mode` + `Mode::from_raw(ModeInfo)` replaces `drm::control::Mode` and `unsafe transmute` in `src/state.rs`. |
| Design §Public Contracts #5 | Concrete `KmsFd<'_>` via `DrmFd::kms(&self)` / `KmsFd::new(&fd)` replaces `drm::control::Device` syncobj calls and `drm_ffi` dumb-buffer / PRIME calls. |
| Design §Decisions (Transition bridge) | Temporary `drm_mode_to_kms` + `Connector::{preferred_kms_mode, kms_modes}` bridge in `src/drm.rs` for M2, deleted in M3. |

## Versions
No new dependencies.

---

## Dependency Graph

```
Phase 1 (DrmFd::kms + Syncobj migration — 9 files)
   │
   ▼
Phase 2 (Mode bridge + state.rs & gbm.rs cleanup — 3 files)   Phase 3 (drm_ffi dumb/prime helpers — 2 files)
   │                                                             │
   └──────────────────────────────┬──────────────────────────────┘
                                  ▼
              Phase 4 (DrmFourcc cutover — Format.drm + 25 files)
```

- **Phase 3** has zero file overlap with Phases 1 and 2 and can run in parallel with them from the same `kms` base commit.
- **Phase 1 → Phase 2** are sequential (both edit `src/drm.rs`).
- **Phase 4** runs after Phases 1, 2, and 3 are merged (edits `src/drm.rs`, `src/gbm/gbm.rs`, and render/wayland files touched in Phases 1–3).

| Phase | Files Edited |
|---|---|
| Phase 1 | `src/drm.rs`, `src/sync.rs`, `src/wayland_objects/wp_linux_drm_syncobj_manager_v1.rs`, `src/wayland_objects/wp_linux_drm_syncobj_timeline_v1.rs`, `src/wayland_objects/wl_surface.rs`, `src/render/gles/renderer.rs`, `src/render/vulkan/mod.rs`, `src/render/amdgpu/renderer.rs`, `src/render/amdgpu/compare_tests.rs` |
| Phase 2 | `src/drm.rs`, `src/state.rs`, `src/gbm/gbm.rs` |
| Phase 3 | `src/render/vulkan/compare.rs`, `src/render/amdgpu/resources.rs` |
| Phase 4 | `src/drm.rs`, `src/buffer_content.rs`, `src/capture.rs`, `src/capture_dmabuf.rs`, `src/gbm/gbm.rs`, `src/wayland_objects/wl_surface.rs`, `src/wayland_objects/wp_color_representation_manager_v1.rs`, `src/wayland_objects/zwp_linux_buffer_params_v1.rs`, `src/render/backend.rs`, `src/render/mock.rs`, `src/render/single_pixel.rs`, `src/render/gles/context.rs`, `src/render/gles/import.rs`, `src/render/gles/renderer.rs`, `src/render/gles/smoke.rs`, `src/render/vulkan/compare.rs`, `src/render/vulkan/device.rs`, `src/render/vulkan/format.rs`, `src/render/vulkan/mod.rs`, `src/render/vulkan/texture.rs`, `src/render/amdgpu/compare_tests.rs`, `src/render/amdgpu/descriptors.rs`, `src/render/amdgpu/memory.rs`, `src/render/amdgpu/renderer.rs`, `src/render/amdgpu/resources.rs`, `src/render/amdgpu/submit.rs` |

---

## Phase 1: `DrmFd::kms()` & Syncobj Migration

**Goal:** Add `DrmFd::kms(&self) -> crate::kms::KmsFd<'_>` and migrate `SyncTimeline` and every syncobj caller across all 9 files from `drm::control::Device` / `drm::control::syncobj::Handle` (and Vulkan's raw `IMPORT_SYNC_FILE` ioctl) to `crate::kms::{SyncobjId, SyncobjWaitFlags, SyncobjHandleFlags}` and `KmsFd`.

**Edit:**
- `src/drm.rs`
- `src/sync.rs`
- `src/wayland_objects/wp_linux_drm_syncobj_manager_v1.rs`
- `src/wayland_objects/wp_linux_drm_syncobj_timeline_v1.rs`
- `src/wayland_objects/wl_surface.rs`
- `src/render/gles/renderer.rs`
- `src/render/vulkan/mod.rs`
- `src/render/amdgpu/renderer.rs`
- `src/render/amdgpu/compare_tests.rs`

### Contracts

In `src/drm.rs` (`impl DrmFd`):
```rust
pub fn kms(&self) -> crate::kms::KmsFd<'_> {
    crate::kms::KmsFd::new(self)
}
```

In `src/sync.rs`:
```rust
struct SyncTimelineInner {
    drm: DrmFd,
    handle: crate::kms::SyncobjId,
}

impl SyncTimeline {
    pub fn new(drm: DrmFd, handle: crate::kms::SyncobjId) -> Self { ... }
    pub fn handle(&self) -> crate::kms::SyncobjId { ... }
}

fn export_timeline_point_sync_file(
    drm: &DrmFd,
    handle: crate::kms::SyncobjId,
    point: u64,
) -> std::io::Result<OwnedFd>
```

> **Critical argument-order mapping for `syncobj_timeline_transfer`:**
> - Old `drm-rs`: `drm.syncobj_timeline_transfer(src_handle, dst_handle, src_point, dst_point)`
> - New `KmsFd`: `drm.kms().syncobj_timeline_transfer(dst, dst_point, src, src_point, 0)`
>
> Verify every single call site below uses `(dst, dst_point, src, src_point, 0)`!

### Steps
1. **`src/drm.rs`:**
   - Add `pub fn kms(&self) -> crate::kms::KmsFd<'_> { crate::kms::KmsFd::new(self) }` to `impl DrmFd` (near `from_owned`, around L2844–2855).
   - At L21613–21616 (in tests), replace `drm::control::syncobj::Handle::from(std::num::NonZeroU32::new(1).unwrap())` with `crate::kms::SyncobjId::new(1).unwrap()`.
2. **`src/sync.rs`:**
   - Remove `drm::control::{syncobj, Device},` from imports (L9); import `crate::kms::{SyncobjHandleFlags, SyncobjId, SyncobjWaitFlags}`.
   - Change `SyncTimelineInner.handle`, `SyncTimeline::new`, `SyncTimeline::handle`, and `export_timeline_point_sync_file` from `syncobj::Handle` to `SyncobjId`.
   - Replace `drm::control::Device` calls:
     - L30: `self.drm.kms().destroy_syncobj(self.handle)`
     - L126–133: `timeline.drm().kms().syncobj_timeline_wait(&[timeline.handle()], &[*point], 0, SyncobjWaitFlags::empty())`
     - L175–180: `timeline.drm().kms().syncobj_eventfd(timeline.handle(), *point, eventfd.as_fd(), 0)`
     - L206–208: `timeline.drm().kms().syncobj_timeline_signal(&[timeline.handle()], &[*point])`
     - L331–339 (`export_timeline_point_sync_file`): preserve the existing `(|| { ... })()` cleanup closure and `log::warn!` on `destroy_syncobj` failure, replacing only the inner `drm.` calls with `drm.kms().`:
       - `let tmp = drm.kms().create_syncobj(false)?;`
       - `drm.kms().syncobj_timeline_transfer(tmp, 0, handle, point, 0)?;` *(dst=`tmp`, dst_point=`0`, src=`handle`, src_point=`point`, flags=`0`)*
       - `drm.kms().syncobj_to_fd(tmp, SyncobjHandleFlags::EXPORT_SYNC_FILE)`
       - `drm.kms().destroy_syncobj(tmp)`
3. **`src/wayland_objects/wp_linux_drm_syncobj_manager_v1.rs`:**
   - Remove `use drm::control::Device;` (L3).
   - At L126, replace `drm_fd.fd_to_syncobj(borrowed, false)` with `drm_fd.kms().fd_to_syncobj(borrowed)`.
4. **`src/wayland_objects/wp_linux_drm_syncobj_timeline_v1.rs`:**
   - Delete unused `use drm::control::Device;` (L1).
5. **`src/wayland_objects/wl_surface.rs`:**
   - In test `a_single_pixel_buffer_accepts_explicit_sync_and_signals_its_release` (L10818–10842):
     - Remove `use drm::control::Device as _;` (L10819).
     - Replace `drm.create_syncobj(false)` with `drm.kms().create_syncobj(false)`.
     - Replace `drm.syncobj_timeline_signal(&[acquire_handle], &[2])` with `drm.kms().syncobj_timeline_signal(&[acquire_handle], &[2])`.
     - Replace `drm.syncobj_timeline_wait(&[release_handle], &[point], 0, false, false, true)` with `drm.kms().syncobj_timeline_wait(&[release_handle], &[point], 0, crate::kms::SyncobjWaitFlags::WAIT_AVAILABLE)`.
   - *(Do NOT touch `DrmFourcc` on L417 in this phase — Phase 4 handles all `DrmFourcc`.)*
6. **`src/render/gles/renderer.rs`:**
   - At L8, remove `control::Device as _` from `drm::{buffer::DrmFourcc, control::Device as _}` (keeping `drm::buffer::DrmFourcc` for Phase 4).
   - In `wait_acquire_on_cpu` (L648–650), replace `timeline.drm().syncobj_timeline_wait(&[timeline.handle()], &[*point], deadline, true, true, false)` with `timeline.drm().kms().syncobj_timeline_wait(&[timeline.handle()], &[*point], deadline, crate::kms::SyncobjWaitFlags::WAIT_ALL | crate::kms::SyncobjWaitFlags::WAIT_FOR_SUBMIT)`.
7. **`src/render/vulkan/mod.rs`:**
   - At L20, remove `control::Device` from `drm::{buffer::DrmFourcc, control::Device}` (keeping `drm::buffer::DrmFourcc` for Phase 4).
   - In `wait_acquire_on_cpu` (L528–530), replace `timeline.drm().syncobj_timeline_wait(&[timeline.handle()], &[*point], deadline, true, true, false)` with `timeline.drm().kms().syncobj_timeline_wait(&[timeline.handle()], &[*point], deadline, crate::kms::SyncobjWaitFlags::WAIT_ALL | crate::kms::SyncobjWaitFlags::WAIT_FOR_SUBMIT)`.
   - In the test module:
     - Delete `#[repr(C)] struct DrmSyncobjHandle` + `nix::ioctl_readwrite!(drm_syncobj_fd_to_handle, ...)` (L729–739), `drm::control::Device` (L744), and `fn import_sync_file(...)` (L861–875).
     - In `vulkan_submit_waits_for_a_sync_file_and_a_timeline_point` (L912–918):
       - `let imported = drm.kms().create_syncobj(false).expect("binary syncobj");`
       - `drm.kms().syncobj_import_sync_file(imported, blocked.fd().as_fd()).expect("import the sync file");`
       - `let timeline_handle = drm.kms().create_syncobj(false).expect("timeline syncobj");`
       - `drm.kms().syncobj_timeline_transfer(timeline_handle, 1, imported, 0, 0).expect("move the fence onto a timeline point");` *(dst=`timeline_handle`, dst_point=`1`, src=`imported`, src_point=`0`, flags=`0`)*
       - `drm.kms().destroy_syncobj(imported).ok();`
8. **`src/render/amdgpu/renderer.rs`:**
   - At L11, remove `control::Device as DrmControlDevice` from `use drm::{buffer::DrmFourcc, control::Device as DrmControlDevice};` (keeping `use drm::buffer::DrmFourcc;` for Phase 4).
   - In `wait_acquire_on_cpu` (L1229–1231), replace `timeline.drm().syncobj_timeline_wait(&[timeline.handle()], &[*point], deadline, true, true, false)` with `timeline.drm().kms().syncobj_timeline_wait(&[timeline.handle()], &[*point], deadline, crate::kms::SyncobjWaitFlags::WAIT_ALL | crate::kms::SyncobjWaitFlags::WAIT_FOR_SUBMIT)`.
9. **`src/render/amdgpu/compare_tests.rs`:**
   - At L10, remove `control::Device as DrmControlDevice` (keeping `use drm::buffer::DrmFourcc;` for Phase 4).
   - At L47, remove `syncobj_import_sync_file` from the `super::ioctl` import list (it is no longer used in `compare_tests.rs`; do NOT touch `src/render/amdgpu/ioctl.rs` or `src/render/amdgpu/sync.rs`).
   - At L565–577:
     - `let imported = rig.drm.kms().create_syncobj(false).expect("binary syncobj");`
     - `rig.drm.kms().syncobj_import_sync_file(imported, blocked.fd().as_fd()).expect("import sync file into syncobj");`
     - `let timeline_handle = rig.drm.kms().create_syncobj(false).expect("timeline syncobj");`
     - `rig.drm.kms().syncobj_timeline_transfer(timeline_handle, 1, imported, 0, 0).expect("transfer fence onto timeline point");` *(dst=`timeline_handle`, dst_point=`1`, src=`imported`, src_point=`0`, flags=`0`)*
     - `rig.drm.kms().destroy_syncobj(imported).ok();`

### Tests
- `sync::tests::` (all existing sync tests)
- `wayland_objects::wl_surface::tests::a_single_pixel_buffer_accepts_explicit_sync_and_signals_its_release`
- `render::vulkan::tests::vulkan_submit_waits_for_a_sync_file_and_a_timeline_point`
- `render::amdgpu::compare_tests::` (timeline sync test)

### Done when
```sh
cargo test --bin tema -- sync:: && cargo test --bin tema -- a_single_pixel_buffer_accepts_explicit_sync_and_signals_its_release && cargo test --bin tema -- vulkan_submit_waits_for_a_sync_file_and_a_timeline_point && cargo fmt -- --check
```

**Commit:** `Migrate syncobj callers to KmsFd and SyncobjId`

---

## Phase 2: `Mode` Bridge, `state.rs` Migration & `gbm.rs` Cleanup

**Goal:** Migrate `src/state.rs` and `src/gbm/gbm.rs` from `drm::control::Mode` / `drm::control::ModeFlags` / `drm_ffi::drm_sys::drm_mode_modeinfo` to `crate::kms::{Mode, ModeInfo, ModeFlags}`, delete the dead `drm::buffer::{Buffer, PlanarBuffer}` impls in `src/gbm/gbm.rs`, and add the temporary `drm_mode_to_kms` boundary bridge in `src/drm.rs`.

**Edit:**
- `src/drm.rs`
- `src/state.rs`
- `src/gbm/gbm.rs`

### Contracts

In `src/drm.rs` (temporary M2 bridge, tagged with `// Temporary M2 bridge — removed in M3.`):
```rust
/// Temporary M2 bridge — removed in M3.
pub(crate) fn drm_mode_to_kms(mode: &control::Mode) -> crate::kms::Mode {
    let (hdisplay, vdisplay) = mode.size();
    let (hsync_start, hsync_end, htotal) = mode.hsync();
    let (vsync_start, vsync_end, vtotal) = mode.vsync();
    let mut name = [0 as libc::c_char; 32];
    let src = mode.name().to_bytes_with_nul();
    let copy_len = src.len().min(name.len());
    for (dst, &byte) in name.iter_mut().zip(&src[..copy_len]) {
        *dst = byte as libc::c_char;
    }
    name[31] = 0;
    crate::kms::Mode::from_raw(crate::kms::ModeInfo {
        clock: mode.clock(),
        hdisplay,
        hsync_start,
        hsync_end,
        htotal,
        hskew: mode.hskew(),
        vdisplay,
        vsync_start,
        vsync_end,
        vtotal,
        vscan: mode.vscan(),
        vrefresh: mode.vrefresh(),
        flags: mode.flags().bits(),
        type_: mode.mode_type().bits(),
        name,
    })
}

impl Connector {
    /// Temporary M2 bridge — removed in M3.
    pub(crate) fn preferred_kms_mode(&self) -> Option<crate::kms::Mode> {
        self.preferred_mode.as_ref().map(drm_mode_to_kms)
    }

    /// Temporary M2 bridge — removed in M3.
    pub(crate) fn kms_modes(&self) -> Vec<crate::kms::Mode> {
        self.modes.iter().map(drm_mode_to_kms).collect()
    }
}
```

### Steps
1. **`src/drm.rs`:**
   - Add `drm_mode_to_kms` and `Connector::{preferred_kms_mode, kms_modes}` above.
   - Wrap the 11 internal call sites that pass `&control::Mode` to `OutputMode::from_drm_mode`, `drm_mode_is_supported`, or `GbmDevice::try_create_scanout_bo`:
     - L5105: `OutputMode::from_drm_mode(&drm_mode_to_kms(&drm_mode))`
     - L5298: `OutputMode::from_drm_mode(&drm_mode_to_kms(candidate))`
     - L5340: `OutputMode::from_drm_mode(&drm_mode_to_kms(&mode))`
     - L5622: `OutputMode::from_drm_mode(&drm_mode_to_kms(&mode))`
     - L5666: `.and_then(|mode| OutputMode::from_drm_mode(&drm_mode_to_kms(mode)))`
     - L7766: `OutputMode::from_drm_mode(&drm_mode_to_kms(&drm_mode))`
     - L8098: `gbm.try_create_scanout_bo(&drm_mode_to_kms(mode), fourcc, flags, &modifiers)`
     - L8722: `.filter(|mode| drm_mode_is_supported(&drm_mode_to_kms(mode)))`
     - L8739–8740: `OutputMode::from_drm_mode(&drm_mode_to_kms(a))` / `OutputMode::from_drm_mode(&drm_mode_to_kms(b))`
     - L8757: `.filter(|mode| drm_mode_is_supported(&drm_mode_to_kms(mode)))`
2. **`src/state.rs`:**
   - At L168–173 (`drm_mode_is_supported`): change parameter to `mode: &crate::kms::Mode` and keep the two separate `!flags.contains(crate::kms::ModeFlags::INTERLACE) && !flags.contains(crate::kms::ModeFlags::DBLSCAN)` checks (do NOT combine them into a single `contains(A | B)`, which would require both flags simultaneously).
   - At L182 (`OutputMode::from_drm_mode`): change parameter to `mode: &crate::kms::Mode` (all accessors `size()`, `hsync()`, `vsync()`, `clock()`, `vscan()`, `flags()` are identical).
   - At L474–477: replace `connector.preferred_mode.as_ref().and_then(OutputMode::from_drm_mode)` with `connector.preferred_kms_mode().as_ref().and_then(OutputMode::from_drm_mode)`.
   - At L515: replace `connector.modes.iter().filter_map(OutputMode::from_drm_mode)` with `connector.kms_modes().iter().filter_map(OutputMode::from_drm_mode)`.
   - In test `from_drm_mode_rejects_interlaced_doublescan_and_vscan` (L8941–8964):
     - Replace `drm_ffi::drm_sys::drm_mode_modeinfo` + `unsafe { std::mem::zeroed() }` + `unsafe { std::mem::transmute::<_, drm::control::Mode>(raw) }` with safe `crate::kms::Mode::from_raw(crate::kms::ModeInfo { clock: 148_500, hdisplay: 1920, vdisplay: 1080, htotal: 2200, vtotal: 1125, flags, vscan, ..Default::default() })`.
     - Replace `drm::control::ModeFlags::{INTERLACE, DBLSCAN}.bits()` with `crate::kms::ModeFlags::{INTERLACE, DBLSCAN}.bits()`.
3. **`src/gbm/gbm.rs`:**
   - Change `create_bo` (L163) and `try_create_scanout_bo` (L175) `mode` parameter from `&drm::control::Mode` to `&crate::kms::Mode` *(keep `drm::buffer::DrmFourcc` parameters for Phase 4)*.
   - Delete dead `parse_gbm_plane_handle` and `clamped_plane_count` (L429–439), `impl drm::buffer::Buffer for BufferObject` (L464–487), `impl drm::buffer::PlanarBuffer for BufferObject` (L489–529), unused `use std::num::NonZeroU32;` (L2), and the two dead-helper unit tests `parse_gbm_plane_handle_rejects_zero_and_error_sentinel` & `clamped_plane_count_bounds_invalid_counts` (L597–615).
   - Update `buffer_object_keeps_gbm_device_alive_after_device_drop` (L618–643): remove `use drm::buffer::PlanarBuffer;`, and after `drop(gbm);` exercise live `libgbm` C calls on `bo` before `drop(bo)` (`assert!(bo.plane_count() >= 1); assert_eq!(bo.modifier(), crate::drm::Modifier::LINEAR); let dmabuf = bo.dmabuf().expect("bo still exports dmabuf after GbmDevice drop"); assert!(dmabuf.planes[0].stride > 0); assert_eq!(dmabuf.planes[0].offset, 0);`).

### Tests
- `state::tests::from_drm_mode_rejects_interlaced_doublescan_and_vscan`
- `gbm::gbm::tests::` (all remaining GBM tests, including `buffer_object_keeps_gbm_device_alive_after_device_drop`)

### Done when
```sh
cargo test --bin tema -- from_drm_mode_rejects_interlaced_doublescan_and_vscan && cargo test --bin tema -- gbm:: && cargo fmt -- --check
```

**Commit:** `Migrate Mode in state.rs and gbm.rs and remove dead PlanarBuffer impls`

---

## Phase 3: `drm_ffi` Dumb-Buffer & PRIME Export Helpers *(parallelizable with Phases 1–2)*

**Goal:** Replace all `drm_ffi::mode::dumbbuffer::*` and `drm_ffi::gem::handle_to_fd` calls in `src/render/vulkan/compare.rs` and `src/render/amdgpu/resources.rs` with `crate::kms::KmsFd` methods (`create_dumb`, `map_dumb`, `destroy_dumb`, `prime_handle_to_fd`).

**Edit:**
- `src/render/vulkan/compare.rs`
- `src/render/amdgpu/resources.rs`

### Steps
1. **`src/render/vulkan/compare.rs` (L2100–2225):**
   - Change `dumb_create` return type (L2105) from `Option<(std::os::fd::OwnedFd, drm_ffi::drm_sys::drm_mode_create_dumb)>` to `Option<(std::os::fd::OwnedFd, crate::kms::DumbBufferInfo)>`.
   - At L2133, replace `drm_ffi::mode::dumbbuffer::create(fd.as_fd(), width, height, bpp, 0)` with `crate::kms::KmsFd::new(&fd).create_dumb(width, height, bpp)`.
   - At L2151, remove unused `AsFd`, `FromRawFd`, and `OwnedFd` from `use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};` (keeping `use std::os::fd::AsRawFd;`).
   - At L2165, L2188, L2204, L2216, L2221, replace `drm_ffi::mode::dumbbuffer::destroy(device.as_fd(), created.handle)` with `crate::kms::KmsFd::new(&device).destroy_dumb(created.handle)`.
   - At L2185–2200, replace `drm_ffi::mode::dumbbuffer::map(device.as_fd(), created.handle, 0, 0)` and `mapped.offset as libc::off_t` with `crate::kms::KmsFd::new(&device).map_dumb(created.handle)` returning `offset: u64`, then pass `offset as libc::off_t` to `libc::mmap`.
   - At L2212–2222, replace `drm_ffi::gem::handle_to_fd(device.as_fd(), created.handle, libc::O_CLOEXEC as u32)` + `unsafe { OwnedFd::from_raw_fd(prime.fd) }` with `let fd = match crate::kms::KmsFd::new(&device).prime_handle_to_fd(created.handle, libc::O_CLOEXEC as u32) { Ok(fd) => fd, Err(error) => { ... } };` (preserving `let _ = crate::kms::KmsFd::new(&device).destroy_dumb(created.handle);` right after).
   - *(Do NOT touch `DrmFourcc` imports in this phase — Phase 4 handles all `DrmFourcc`.)*
2. **`src/render/amdgpu/resources.rs` (L1295, L1339–1350):**
   - At L1295, remove unused `FromRawFd` from `use std::os::fd::{BorrowedFd, FromRawFd};` (keeping `use std::os::fd::BorrowedFd;`).
   - At L1339–1350, replace `drm_ffi::gem::handle_to_fd` + `if prime.fd < 0` + `OwnedFd::from_raw_fd(prime.fd)` with:
     ```rust
     let gem = crate::kms::GemHandle::new(handle)
         .ok_or_else(|| "gem_create returned zero handle".to_string())?;
     let borrowed = unsafe { BorrowedFd::borrow_raw(drm_fd) };
     crate::kms::KmsFd::new(&borrowed)
         .prime_handle_to_fd(gem, libc::O_CLOEXEC as u32)
         .map_err(|e| format!("prime_handle_to_fd failed (handle={handle}): {e}"))
     ```
   - *(Do NOT touch `DrmFourcc` imports in this phase — Phase 4 handles all `DrmFourcc`.)*

### Tests
- `render::amdgpu::resources::tests::` (targeted test that calls `alloc_exportable_gtt_bo`)
- `render::vulkan::compare::` (compile check + YUV compare test if available)

### Done when
```sh
cargo test --bin tema -- render::amdgpu::resources::tests:: && cargo fmt -- --check
```

**Commit:** `Migrate dumb-buffer and PRIME export test helpers to KmsFd`

---

## Phase 4: Mechanical `DrmFourcc` Cutover (`Format.drm` + All 25 Files)

**Goal:** Switch `Format.drm` in `src/drm.rs` and all remaining `DrmFourcc` references across the 25 non-`src/drm.rs` files from `drm::buffer::DrmFourcc` / `drm_fourcc::DrmFourcc` to `crate::kms::DrmFourcc`, leaving zero external `drm` / `drm_ffi` / `drm_fourcc` references outside `src/drm.rs`.

**Edit:**
- `src/drm.rs`
- `src/buffer_content.rs`
- `src/capture.rs`
- `src/capture_dmabuf.rs`
- `src/gbm/gbm.rs`
- `src/wayland_objects/wl_surface.rs`
- `src/wayland_objects/wp_color_representation_manager_v1.rs`
- `src/wayland_objects/zwp_linux_buffer_params_v1.rs`
- `src/render/backend.rs`
- `src/render/mock.rs`
- `src/render/single_pixel.rs`
- `src/render/gles/context.rs`
- `src/render/gles/import.rs`
- `src/render/gles/renderer.rs`
- `src/render/gles/smoke.rs`
- `src/render/vulkan/compare.rs`
- `src/render/vulkan/device.rs`
- `src/render/vulkan/format.rs`
- `src/render/vulkan/mod.rs`
- `src/render/vulkan/texture.rs`
- `src/render/amdgpu/compare_tests.rs`
- `src/render/amdgpu/descriptors.rs`
- `src/render/amdgpu/memory.rs`
- `src/render/amdgpu/renderer.rs`
- `src/render/amdgpu/resources.rs`
- `src/render/amdgpu/submit.rs`

### Steps
1. **`src/drm.rs`:**
   - Remove `buffer::DrmFourcc,` from `use drm::{ ... };` (L13) and import `kms::DrmFourcc` in the `use crate::{ ... };` block (L22–36).
   - In `mod format_table_tests` (L306), replace `use drm::buffer::DrmFourcc;` with `use crate::kms::DrmFourcc;`.
2. **All 25 non-`src/drm.rs` files listed in Edit:**
   - Replace every `drm::buffer::DrmFourcc` and `drm_fourcc::DrmFourcc` import and fully qualified path with `crate::kms::DrmFourcc` (or `DrmFourcc` where already imported in scope).
   - Specifically note `src/gbm/gbm.rs:390` uses `drm_fourcc::DrmFourcc::try_from(...)` (the sole `drm_fourcc::` reference in the repo) → `crate::kms::DrmFourcc::try_from(...)`.
   - Specifically note fully qualified occurrences in files that also have an import: `src/render/gles/context.rs:641`, `src/render/gles/renderer.rs:234,253`, `src/render/vulkan/texture.rs:290–291`, plus secondary test-module imports in `src/render/vulkan/format.rs:408` and `src/render/vulkan/mod.rs:570`.
   - Specifically note test-only fully qualified occurrences: `src/capture.rs` (L4088, 4349–4350, 5415, 5594, 6157, 6194, 6913), `src/wayland_objects/wp_color_representation_manager_v1.rs` (L461), `src/wayland_objects/zwp_linux_buffer_params_v1.rs` (L75, 502, 593, 725), `src/render/amdgpu/memory.rs` (L647), `src/render/amdgpu/submit.rs` (L1217, 1224).
3. Verify zero external `drm` / `drm_ffi` / `drm_fourcc` references remain outside `src/drm.rs`.

### Tests
- `drm::format_table_tests::`
- `buffer_content::tests::`
- `capture_dmabuf::tests::`
- `render::vulkan::format::tests::`
- `render::gles::import::tests::`
- Full `cargo test --bin tema` (run by coordinator after merge).

### Done when
```sh
! rg 'drm_ffi|drm_fourcc|drm::buffer|drm::control|drm::Device|use drm\b' src/ --glob '!src/drm.rs' --glob '!src/protocol_generated.rs' && cargo test --bin tema -- format_table_tests && cargo test --bin tema -- buffer_content:: && cargo test --bin tema -- capture_dmabuf:: && cargo fmt -- --check
```

**Commit:** `Migrate DrmFourcc across Format and all non-drm.rs callers to crate::kms::DrmFourcc`
