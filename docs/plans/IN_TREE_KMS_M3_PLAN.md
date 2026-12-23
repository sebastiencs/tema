# In-Tree DRM/KMS (`src/kms/`) — Milestone 3 Plan

Milestone 3 completes the migration of `src/drm.rs` (the sole remaining file referencing external `drm` / `drm-ffi` / `drm-fourcc`), deletes the temporary M2 `Mode` bridge in `src/drm.rs` and `src/state.rs`, removes `drm`, `drm-ffi`, and `drm-fourcc` from `Cargo.toml` (eliminating `drm-sys`, `bindgen v0.57.0`, and `clang-sys` from `Cargo.lock`), and cleans up `#![allow(dead_code)]` / `#[allow(unused_imports)]` in `src/kms/mod.rs`.

## Prerequisites
- Milestones 1 and 2 are merged into branch `kms` (`87e64f1`: zero external `drm` / `drm_ffi` / `drm_fourcc` references remain outside `src/drm.rs`).
- All M3 worktrees MUST be cut from branch `kms` (not `wip`).

## Read First
- `docs/designs/IN_TREE_KMS_DESIGN.md` (§Public Contracts, §Milestones — Milestone 3)
- `src/kms/{mod,abi,types,atomic,event,device}.rs` (on branch `kms`)
- `src/drm.rs`, `src/state.rs`, `Cargo.toml` (on branch `kms`)

## What It Is, and What It Is Not
- **Is:** Mechanical migration of `src/drm.rs` to `crate::kms::*`, removal of M2 temporary bridges, removal of `drm` / `drm-ffi` / `drm-fourcc` from `Cargo.toml`, and `src/kms/` dead-code/warning cleanup.
- **Is not:** Refactoring `src/drm.rs`'s modeset, page-flip, scheduling, or color-management logic, or adding new KMS features.

## Decisions This Plan Relies On
| ID | Summary |
|---|---|
| Design §Public Contracts #1–#6 | Flat `NonZeroU32` IDs, `KmsObject`, `Mode`/`ModeInfo`/`ModeFlags`/`ModeTypeFlags`, `AtomicReq`/`AtomicValue`, `KmsFd<'_>`, `parse_event`, verbatim errno preservation. |
| Design §Non-Goals | Zero behavioral changes to `src/drm.rs` state machine, scheduling, or modeset/page-flip logic. |
| Stored blob IDs as `u64` | Keep `src/drm.rs`'s stored blob IDs (`PropertyBlobGuard.id`, `OutputColorState.*`, `HeldHdrBlob.id`, `Crtc.owned_mode_blob_id`, `PendingCrtc.mode_blob_id`, `StagedMode.mode_blob_id`, `TestedMode.mode_blob_id`) as `u64` (preserving `src/output_management.rs:413`'s `discard_reactivation(state, *output_id, *blob)` untouched) via a private `DrmFd::destroy_blob_u64(&self, id: u64)` helper. |

## Versions
No new dependencies. Removes `drm`, `drm-ffi`, and `drm-fourcc` from `Cargo.toml`.

---

## Dependency Graph

All 5 phases are strictly sequential (Phases 1–4 edit `src/drm.rs`; Phase 5 removes the external crates after zero usages remain):

```
Phase 1 (drm_ffi ioctls, structs, events, blobs, caps & driver — src/drm.rs)
   │
   ▼
Phase 2 (Mode, ModeFlags, ModeTypeFlags, mode blobs & M2 bridge cleanup — src/drm.rs, src/state.rs)
   │
   ▼
Phase 3 (Discovery & handle types cutover, delete drm::Device impls — src/drm.rs)
   │
   ▼
Phase 4 (TaggedAtomicModeReq -> AtomicReq, AtomicCommitFlags, delete `use drm::*` — src/drm.rs)
   │
   ▼
Phase 5 (Remove drm/drm-ffi/drm-fourcc from Cargo.toml & clean src/kms/ warnings)
```

| Phase | Files Edited |
|---|---|
| Phase 1 | `src/drm.rs` |
| Phase 2 | `src/drm.rs`, `src/state.rs` |
| Phase 3 | `src/drm.rs` |
| Phase 4 | `src/drm.rs` |
| Phase 5 | `Cargo.toml`, `Cargo.lock`, `src/kms/mod.rs`, `src/kms/abi.rs`, `src/kms/types.rs`, `src/kms/device.rs`, `src/kms/syncobj.rs`, `src/kms/atomic.rs` |

---

## Phase 1: Migrate Low-Level `drm_ffi` Ioctls, Structs, Event Decoding, Blobs, Caps & Driver

**Goal:** Migrate all low-level `drm_ffi` ioctls/structs (`try_create_lease`, `DrmBuffer::next_event`, `parse_in_formats_blob`, `prime_fd_to_gem_handle`, `close_imported_gem_handles`, `Drm::add_framebuffer`, `ColorLut`, `ColorCtm`, `ModeRect`), all non-mode property blob ioctls, and all client/driver capability & driver-info ioctls in `src/drm.rs` to `crate::kms::*`.

**Edit:**
- `src/drm.rs`

### Contracts

Add private helper on `impl DrmFd`:
```rust
fn destroy_blob_u64(&self, id: u64) {
    if let Some(blob_id) = u32::try_from(id).ok().and_then(crate::kms::BlobId::new) {
        let _ = self.kms().destroy_blob(blob_id);
    }
}
```

Replace `impl From<drm::Driver> for Driver` with:
```rust
impl From<crate::kms::DriverInfo> for Driver {
    fn from(value: crate::kms::DriverInfo) -> Self {
        Self { name: value.name, date: value.date, desc: value.desc }
    }
}
```

### Steps
1. **`DrmFd::try_create_lease` (L2870–2893):**
   - Replace the inline `nix::ioctl_readwrite!` + `drm_ffi::drm_mode_create_lease` block with:
     `self.kms().create_lease(&[], libc::O_CLOEXEC as u32).map(DrmFd::from_owned)`.
2. **`DrmBuffer::next_event` (L9111–9155):**
   - Replace the manual `drm_ffi::drm_event` / `drm_ffi::drm_event_vblank` parsing with `crate::kms::parse_event(&self.data[..self.pos])`:
     - `Ok(None)` → `Ok(None)`
     - `Ok(Some((crate::kms::DrmEvent::FlipComplete { sequence, tv_sec, tv_usec, crtc_id, user_data }, len)))` → `Ok(Some(ParsedDrmEvent::FlipComplete { len, sequence, tv_sec, tv_usec, crtc_id: crtc_id.map_or(0, crate::kms::CrtcId::raw), user_data }))`
     - `Ok(Some((crate::kms::DrmEvent::Ignored { event_type }, len)))` → `Ok(Some(ParsedDrmEvent::Ignored { len, type_: event_type }))`
     - `Err(err)` → log `log::error!("drm reader invalid event header: event_type={} event_len={}", err.event_type, err.length);` and return `Err(())`.
3. **Format-modifier blob structs (L477, L481, L8846, L8861, L8877, L8922, L8926, L8935):**
   - Replace `drm_ffi::drm_format_modifier_blob` with `crate::kms::FormatModifierBlobHeader` and `drm_ffi::drm_format_modifier` with `crate::kms::FormatModifierEntry` in both `build_in_formats_blob` (test helper) and `parse_in_formats_blob`.
4. **GEM import & close helpers (L8953–8996):**
   - In `prime_fd_to_gem_handle(fd: &DrmFd, prime: RawFd) -> std::io::Result<u32>`:
     ```rust
     let prime = unsafe { std::os::fd::BorrowedFd::borrow_raw(prime) };
     fd.kms().prime_fd_to_handle(prime).map(crate::kms::GemHandle::raw)
     ```
   - In `close_imported_gem_handles(fd: &DrmFd, handles: &[u32])`: for each `handle` in `imported_gem_handles_to_close(handles)`, convert `if let Some(gem) = crate::kms::GemHandle::new(handle)` and call `fd.kms().gem_close(gem)`, preserving the `log::warn!` on error.
5. **`Drm::add_framebuffer` (L10, L8201–8248):**
   - Switch `use drm::control::FbCmd2Flags;` (L10) to `crate::kms::FbCmd2Flags` (in the `use crate::kms::{...}` block).
   - Replace `drm_ffi::mode::add_fb2(...)` with:
     ```rust
     let fb_id = match drm.kms().add_framebuffer(&crate::kms::FbParams {
         width: dmabuf.width as u32,
         height: dmabuf.height as u32,
         fourcc: dmabuf.format.drm,
         handles: handles.map(crate::kms::GemHandle::new),
         pitches: strides,
         offsets,
         modifiers: flags.contains(FbCmd2Flags::MODIFIERS).then_some(modifiers),
         flags,
     }) {
         Ok(fb_id) => fb_id,
         Err(error) => {
             close_imported_gem_handles(drm, &imported);
             return Err(error);
         }
     };
     close_imported_gem_handles(drm, &imported);
     Ok(DrmFrameBuffer { drm: drm.clone(), handle: fb_id.as_non_zero().into() })
     ```
     *(The temporary `.as_non_zero().into()` conversion into `control::framebuffer::Handle` is removed in Phase 3 when `DrmFrameBuffer.handle` becomes `FbId`.)*
6. **Color LUT, CTM, Damage Rects & Property Blobs:**
   - Replace `drm_ffi::drm_sys::drm_color_lut` (L4393) with `crate::kms::ColorLut`, and `create_property_blob(&lut)` (L4400) with `self.fd.kms().create_blob_slice(&lut).map(|id| u64::from(id.raw()))`, wrapping the resulting `u64` in `control::property::Value::Blob(blob_id)` at L4405 (unwrapped in Phase 4).
   - Replace `drm_ffi::drm_sys::drm_color_ctm` (L4430) with `crate::kms::ColorCtm`, and `create_property_blob(&raw)` (L4434) with `self.fd.kms().create_blob_typed(&raw).map(|id| u64::from(id.raw()))`, wrapping the resulting `u64` in `control::property::Value::Blob(blob_id)` at L4439 (unwrapped in Phase 4).
   - Replace `drm_ffi::drm_mode_rect` (L6384, L6491, L6494) with `crate::kms::ModeRect`, and `create_property_blob(rects)` (L6405, L6713) with `self.fd.kms().create_blob_slice(rects).map(|id| u64::from(id.raw()))`, wrapping the resulting `u64` in `control::property::Value::Blob(blob_id)` at L6410 and L6714 (unwrapped in Phase 4).
   - Replace the 4 HDR byte-slice `create_property_blob(&bytes)` calls (L4207, L4520, L5479, L7989) with `kms().create_blob(&bytes).map(|id| u64::from(id.raw()))`.
   - Replace all 3 `get_property_blob` calls (`SIZE_HINTS` L8608, `EDID` L8666, `IN_FORMATS` L8839) with `u32::try_from(blob_id).ok().and_then(BlobId::new)` → `drm.kms().property_blob(id)` (returning `None` / `Err(io::Error::new(ErrorKind::InvalidData, ...))` consistently with existing error handling when zero/out-of-range).
   - Add `DrmFd::destroy_blob_u64` and replace all 26 `destroy_property_blob` calls across `src/drm.rs` with `destroy_blob_u64(...)` (all 26 currently ignore errors via `let _ = ...`).
7. **Capabilities, Driver Info & `probe_syncobj_eventfd_support` (L577–590, L3394–3403, L4624–4646, L4682, L7522–7525):**
   - In `probe_syncobj_eventfd_support` (L577–590): replace `drm.create_syncobj(false)` → `drm.kms().create_syncobj(false)`, `drm.syncobj_eventfd(handle, 0, eventfd.as_fd(), false)` → `drm.kms().syncobj_eventfd(handle, 0, eventfd.as_fd(), 0)`, and `drm.destroy_syncobj(handle)` (L583, L588) → `drm.kms().destroy_syncobj(handle)`. *(Keep `FromRawFd` at L5 — still used at L586.)*
   - Replace `impl From<drm::Driver> for Driver` with `impl From<crate::kms::DriverInfo> for Driver`.
   - Replace `drm.set_client_capability(drm::ClientCapability::{UniversalPlanes, Atomic, CursorPlaneHotspot}, true)` with `drm.kms().set_client_cap(ClientCap::{UniversalPlanes, Atomic, CursorPlaneHotspot}, true)`.
   - Replace `get_driver_capability(drm::DriverCapability::{AtomicASyncPageFlip, TimelineSyncObj, CursorHeight, CursorWidth})` with `kms().get_driver_cap(DriverCap::{AtomicAsyncPageFlip, TimelineSyncObj, CursorHeight, CursorWidth})`.
   - Replace `drm.get_driver()` (L4646) with `drm.kms().get_driver()`.

### Tests
- `drm::drm_event_tests::`
- `drm::gem_import_tests::`
- `drm::property_blob_tests::`
- `drm::format_table_tests::`

### Done when
```sh
cargo test --bin tema -- drm_event_tests && cargo test --bin tema -- gem_import_tests && cargo test --bin tema -- property_blob_tests && cargo fmt -- --check
```

**Commit:** `Migrate drm_ffi helpers, event parsing, blobs, and caps in src/drm.rs to KmsFd`

---

## Phase 2: Migrate `Mode`, `ModeFlags`, `ModeTypeFlags`, Mode Blobs & Remove M2 Bridges

**Goal:** Switch all `drm::control::Mode`, `ModeFlags`, and `ModeTypeFlags` usages in `src/drm.rs` to `crate::kms::{Mode, ModeInfo, ModeFlags, ModeTypeFlags}`, delete the temporary M2 `Connector` bridges and `modeinfo_from_mode`, update `src/state.rs:475, 516`, and eliminate all `unsafe { transmute }` mode builders in `src/drm.rs` tests.

**Edit:**
- `src/drm.rs`
- `src/state.rs`

### Steps
1. **`src/drm.rs` `Mode` & `ModeTypeFlags` cutover:**
   - Remove `ModeTypeFlags` from `use drm::control::{ ... };` (L17) and import `crate::kms::{Mode, ModeTypeFlags}` at top-level *(keeping `ModeFlags, ModeInfo` inside `crtc_assignment_tests` per Step 3 so `cargo check --bin tema` has zero unused-import warnings)*.
   - Change `control::Mode` / `drm::control::Mode` to `crate::kms::Mode` in:
     - `DrmOutput::{drm_mode, committed_drm_mode}` (L712, L716)
     - `StagedMode::drm_mode`, `TestedMode::drm_mode`, `same_drm_mode` (L1001, L1013, L1019)
     - `unplugged_outputs` (L2938: `outputs: impl Iterator<Item = (u32, connector::Handle, crate::kms::Mode)>`)
     - `Crtc::current_mode` (L3207)
     - `Connector::{preferred_mode, modes}` (L3299, L3301)
     - `ConnectorInUse::inherits_live_crtc_mode` (L3447)
     - `find_mode`, `stage_mode`, `test_mode` (L5340–5383)
     - `init_drm_output_with_mode`, `create_render_buffers` (L7965, L8126)
     - `preferred_resolution_modes_by_refresh`, `filter_supported_connector_modes` (L8767–8813)
   - Delete `Connector::preferred_kms_mode` and `Connector::kms_modes` (L3359–3366), and `Drm::modeinfo_from_mode` (L5848–5874).
   - Unwrap all 11 `&drm_mode_to_kms(...)` call sites in `src/drm.rs` (passing `&mode` / `mode` directly).
   - Switch all 6 mode-blob creations (L4184–4185, L4836, L5161, L5451–5454, L5671–5674, L7825–7827) from `create_property_blob(&Self::modeinfo_from_mode(mode))` to `kms().create_blob_typed(mode.raw()).map(|id| u64::from(id.raw()))`.
   - Keep `drm_mode_to_kms` as a private helper ONLY at the 2 remaining `drm-rs` discovery sites (`make_crtc` L8469: `info.mode().as_ref().map(drm_mode_to_kms)`, and `make_connector` L8682: `let modes: Vec<Mode> = connector.modes().iter().map(drm_mode_to_kms).collect(); filter_supported_connector_modes(&modes)`) — deleted in Phase 3 when `make_crtc` and `make_connector` switch to `KmsFd`.
2. **`src/state.rs` (L475, L516):**
   - L475: `connector.preferred_mode.as_ref().and_then(OutputMode::from_drm_mode)`
   - L516: `connector.modes.iter().filter_map(OutputMode::from_drm_mode)`
3. **`src/drm.rs` `crtc_assignment_tests` mode builders (L22295, L22533–22538, L22820–22868, L23104–23226):**
   - Remove `ModeTypeFlags` from `use drm::control::{...};` at L22295 and import `crate::kms::{Mode, ModeFlags, ModeInfo, ModeTypeFlags}`.
   - Replace all 6 `drm_ffi::drm_sys::drm_mode_modeinfo` + `unsafe { std::mem::zeroed() }` + `unsafe { std::mem::transmute::<_, drm::control::Mode>(raw) }` builders with safe `Mode::from_raw(ModeInfo { ..., ..ModeInfo::default() })` and `crate::kms::{ModeFlags, ModeTypeFlags}`.

### Tests
- `drm::crtc_assignment_tests::`
- `state::tests::from_drm_mode_rejects_interlaced_doublescan_and_vscan`

### Done when
```sh
! rg 'drm::control::Mode|drm_ffi::drm_sys::drm_mode_modeinfo|modeinfo_from_mode|preferred_kms_mode|kms_modes' src/ && cargo test --bin tema -- crtc_assignment_tests && cargo test --bin tema -- from_drm_mode_rejects_interlaced_doublescan_and_vscan && cargo fmt -- --check
```

**Commit:** `Migrate Mode and mode blobs in src/drm.rs to crate::kms::Mode`

---

## Phase 3: Migrate Discovery, Handle Types & Delete `drm::Device` Impls

**Goal:** Migrate all KMS resource discovery (`resources`, `planes`, `connector`, `encoder`, `crtc`, `plane`, `properties`, `property`), all handle types (`CrtcId`, `PlaneId`, `ConnectorId`, `EncoderId`, `FbId`, `PropId`), `ConnectorState`, `PlaneType`, `ResourceHandles`, and `DrmFrameBuffer::drop` in `src/drm.rs` to `crate::kms::*`, and delete `impl drm::Device for DrmFd` and `impl drm::control::Device for DrmFd`.

**Edit:**
- `src/drm.rs`

### Contracts

Temporary 5-line signature update on `TaggedAtomicModeReq::add_property` (deleted completely in Phase 4):
```rust
fn add_property(
    &mut self,
    handle: impl Into<crate::kms::KmsObject>,
    property: crate::kms::PropId,
    value: control::property::Value<'_>,
) {
    self.add_raw_property(handle.into().id(), property.raw(), value.into());
}
```

### Steps
1. **Handle, state, and resource type cutover in `src/drm.rs`:**
   - Replace `crtc::Handle` → `CrtcId`, `plane::Handle` → `PlaneId`, `connector::Handle` → `ConnectorId`, `encoder::Handle` → `EncoderId`, `framebuffer::Handle` → `FbId`, `property::Handle` → `PropId`, `connector::State` → `ConnectorState`, `PlaneType` → `crate::kms::PlaneType`, `ResourceHandles` → `crate::kms::ResourceHandles` across all structs (`DrmFrameBuffer`, `DrmResources`, `PendingContentType`, `CrtcColorProperties`, `PlaneCommitProps`, `PrimaryPlaneProps`, `PendingCrtcCommit`, `Property`, `Plane`, `Crtc`, `Encoder`, `ConnectorMaxBpc`, `Connector`, `ConnectorLinkStatus`, `ConnectorHdrProperties`, `RestoreModesetTarget`), free functions, and `Drm` methods.
   - Delete dead `Plane::fb_handle(&self)` (L3186–3191, zero callers anywhere in the repo).
   - Update `DrmFrameBuffer::id(&self) -> FbId`, `DrmFrameBuffer::drop` (`self.drm.kms().destroy_framebuffer(self.handle)`), `Drm::add_framebuffer` (remove `.as_non_zero().into()`, store `handle: fb_id` directly), `ExternalScanoutFb::test_dummy` (`FbId::new(1).expect("non-zero")`), and `ConnectorInUse::crtc_id` (`self.crtc.handle.raw()`).
   - Delete `drm_mode_to_kms` (no longer needed once `make_crtc` and `make_connector` use `KmsFd`).
   - In `find_valid_connectors` (L8258–8261), simplify `let plane_id = |handle: plane::Handle| -> u32 { ... };` to `|handle: PlaneId| handle.raw()`.
2. **Discovery & property helpers on `KmsFd`:**
   - `readable_properties<T: Into<KmsObject>>(drm: &DrmFd, object: T) -> Result<BTreeMap<String, (u64, PropertyInfo)>, String>` using `drm.kms().properties(object)` and `drm.kms().property(prop)` (`info.name` is already `String`).
   - `list_resources` (L7518–7593): `drm.kms().resources()` (`.crtcs`, `.encoders`, `.connectors`), `drm.kms().planes()`.
   - `make_crtc` (L8452–8495): `drm.kms().crtc(crtc)` (`info.mode`, `info.id`).
   - `make_encoder` (L8498–8511): `drm.kms().encoder(encoder)` (`info.possible_crtcs` is direct `u32`).
   - `make_plane` (L8513–8640): `drm.kms().plane(plane)`, `PropertyValueType::Enum(values)` (`entry.name.as_str()` matched against `"Primary" | "Cursor" | "Overlay"`), `info.formats`, `info.possible_crtcs`, `info.crtc`, `info.fb`.
   - `make_connector` (L8645–8762): `drm.kms().connector(connector_handle, true)`, `connector.encoders`, `&connector.modes`, `connector.state`, `connector.size`, `format!("{}-{}", connector.interface_name(), connector.interface_id)`, `CrtcId::new(*value as u32)`, `PropertyValueType::Range(min, max)`.
   - `colorspace_enum` & `decode_enum_property_name` (L3270–3292): `info: &PropertyInfo`, `PropertyValueType::Enum(values)`, `entry.name.as_bytes() == name` / `entry.name.clone()`.
   - `connector_hdr_properties` & `connector_link_status` (L8817, L8830): `props: &BTreeMap<String, (u64, PropertyInfo)>`, `info.id`.
3. **Update `TaggedAtomicModeReq::add_property` signature (temporary for Phase 3 → Phase 4):**
   - Update `add_property` to accept `(handle: impl Into<KmsObject>, property: PropId, value: control::property::Value<'_>)`.
   - Update the 13 `Value::Object(Some(...))` / `Value::CRTC(Some(...))` sites (L2047, L2219, L3693, L3699, L3704, L6182, L6191, L6661, L6666, L7058, L7063, L8003, L8008) to pass `fb.as_non_zero()` / `crtc::Handle::from(c.as_non_zero())` *(all 13 are simplified to `Some(fb)` / `Some(c)` in Phase 4)*.
4. **Delete `impl drm::Device for DrmFd {}` and `impl drm::control::Device for DrmFd {}` (L2931–2932)** and prune now-unused imports (`std::num::NonZeroU32` at L4, `connector`, `encoder`, `plane`, `property`, `Device as CT`, `PlaneType`, `ResourceHandles`, `Device`, `ValueType`).
5. **Update handle helpers in `src/drm.rs` tests:**
   - `presentation_timing_tests` (L21684): `FbId::new(...).unwrap()`.
   - `crtc_assignment_tests` (L22291–23560): remove unused `std::num::NonZeroU32` (L22291) and switch handle types/helpers (`crtc_handle -> CrtcId`, `prop -> PropId`, `raw_handle` → `handle.raw()`, `ConnectorState`, `PlaneType`, `ConnectorId`, `PlaneId`, `FbId`).
   - `property_blob_tests` (L24372–24384): remove unused `use std::num::NonZeroU32;` and `use drm::control::property;`, and switch `prop` to `crate::kms::PropId::new(id).unwrap()`.

### Tests
- `drm::crtc_assignment_tests::`
- `drm::presentation_timing_tests::`
- `drm::property_blob_tests::`

### Done when
```sh
cargo test --bin tema -- crtc_assignment_tests && cargo test --bin tema -- presentation_timing_tests && cargo test --bin tema -- property_blob_tests && cargo fmt -- --check
```

**Commit:** `Migrate KMS discovery and handle types in src/drm.rs to crate::kms`

---

## Phase 4: Replace `TaggedAtomicModeReq` & `AtomicCommitFlags` with `crate::kms::AtomicReq`

**Goal:** Delete `TaggedAtomicModeReq` and `DrmFd::atomic_commit_tagged`, replace all `add_property` / `control::property::Value::*` / `control::AtomicCommitFlags` usages in `src/drm.rs` with `crate::kms::{AtomicReq, AtomicCommitFlags}`, and remove every remaining `use drm::*` / `drm_ffi::*` reference from `src/drm.rs`.

**Edit:**
- `src/drm.rs`

### Steps
1. Delete `TaggedAtomicModeReq` (L2767–2826) and `DrmFd::atomic_commit_tagged` (L2895–2915).
2. Remove all remaining `use drm::...` imports from `src/drm.rs` (top-level and inside `crtc_assignment_tests` / `property_blob_tests`) and import `crate::kms::{AtomicCommitFlags, AtomicReq}`.
3. Replace all `TaggedAtomicModeReq` types/constructors with `AtomicReq` and all `.add_property(obj, prop, control::property::Value::...)` calls with `.set(obj, prop, val)`:
   - `Value::UnsignedRange(v)` / `Value::Blob(v)` / `Value::Unknown(v)` → `v` (`u64`)
   - `Value::SignedRange(v)` → `v` (`i64`)
   - `Value::Boolean(b)` → `b` (`bool`)
   - `Value::Object(Some(fb.as_non_zero()))` → `Some(fb)` (`Option<FbId>`); `Value::Object(None)` → `None::<FbId>`
   - `Value::CRTC(Some(crtc::Handle::from(c.as_non_zero())))` → `Some(c)` (`Option<CrtcId>`); `Value::CRTC(None)` → `None::<CrtcId>`
   - In `build_async_flip_request` (L2034–2060): change `damage: Option<control::property::Value<'_>>` to `damage: Option<u64>` (updating its caller `submit_async_flip` to pass `damage_blob_id` as `Option<u64>`).
4. Replace all `control::AtomicCommitFlags` / `drm::control::AtomicCommitFlags` with `AtomicCommitFlags` (including `presentation_timing_tests` and `crtc_assignment_tests`).
5. Replace all 17 `atomic_commit_tagged(flags, req, user_data)` calls with `kms().atomic_commit(&req, flags, user_data)` *(noting argument order swap: `(&req, flags, user_data)`!)*.
6. Update tests:
   - `drm_event_tests::tagged_atomic_mode_req_groups_and_deduplicates_properties_with_user_data`: migrate to `AtomicReq` (`req.set(...)`, `req.objects()`, `req.count_props_per_object()`, `req.props()`, `req.values()`).
   - `crtc_assignment_tests::append_cursor_hotspot_properties_writes_signed_hotspot_and_zero_when_hidden` (L22785–22801): switch direct field reads (`shown.objects`, `shown.count_props_per_object`, `shown.props`, `shown.values`, `signed.values`, `hidden.*`) to `AtomicReq` accessor methods (`.objects()`, `.count_props_per_object()`, `.props()`, `.values()`).
   - `crtc_assignment_tests::req_prop_value(req: &AtomicReq, obj_id: u32, prop_id: u32)`: read `req.objects()`, `req.count_props_per_object()`, `req.props()`, `req.values()`.
7. Verify zero external `drm` / `drm_ffi` / `drm_fourcc` references remain anywhere in `src/`.

### Tests
- `drm::drm_event_tests::`
- `drm::presentation_timing_tests::`
- `drm::crtc_assignment_tests::`
- `drm::property_blob_tests::`

### Done when
```sh
! rg 'drm_ffi|drm_fourcc|drm::buffer|drm::control|drm::Device|drm::ClientCapability|drm::DriverCapability|drm::Driver|use drm\b' src/ --glob '!src/protocol_generated.rs' && cargo test --bin tema -- drm_event_tests && cargo test --bin tema -- presentation_timing_tests && cargo test --bin tema -- crtc_assignment_tests && cargo fmt -- --check
```

**Commit:** `Replace TaggedAtomicModeReq and AtomicCommitFlags with crate::kms::AtomicReq`

---

## Phase 5: Remove `drm` / `drm-ffi` / `drm-fourcc` from `Cargo.toml` & Clean Up `src/kms/` Warnings

**Goal:** Remove `drm`, `drm-ffi`, and `drm-fourcc` from `Cargo.toml` (eliminating `drm-sys`, `bindgen`, and `clang-sys` from `Cargo.lock`), remove blanket `#![allow(dead_code)]` and `#[allow(unused_imports)]` from `src/kms/mod.rs`, and ensure `cargo check --bin tema` and `cargo test --bin tema` pass with 0 warnings.

**Edit:**
- `Cargo.toml`
- `Cargo.lock`
- `src/kms/mod.rs`
- `src/kms/abi.rs`
- `src/kms/types.rs`
- `src/kms/device.rs`
- `src/kms/syncobj.rs`
- `src/kms/atomic.rs`

### Steps
1. **`Cargo.toml`:** Delete lines for `drm`, `drm-ffi`, and `drm-fourcc` (L33, L34, L37).
2. **`src/kms/mod.rs`:** Remove `#![allow(dead_code)]` and `#[allow(unused_imports)]`.
3. **Clean up `dead_code` warnings in `src/kms/`:**
   - **`src/kms/abi.rs`**: Add module-level `#![allow(dead_code)]` (complete kernel UAPI mirror + ABI layout/opcode tests).
   - **`src/kms/types.rs` & `src/kms/device.rs`**: Gate `DumbBufferInfo` (including its import in `src/kms/device.rs:11`) and `KmsFd::{create_dumb, map_dumb, destroy_dumb}` with `#[cfg(test)]` (they are test-only helpers used by `src/render/vulkan/compare.rs`). Add targeted `#[allow(dead_code)]` on `KmsFd::prime_handle_to_fd` (currently only called in `#[cfg(test)]` helpers, part of public `KmsFd` API), complete kernel-mirror info struct fields (`DriverInfo`, `ResourceHandles`, `ConnectorInfo`, `EncoderInfo`, `CrtcInfo`, `PlaneInfo`, `PropertyInfo`, `PropertyValueType`), and documented convenience methods (`from_non_zero`, `as_non_zero`, `Mode::vrefresh`, `Mode::as_raw_bytes`, `Mode::name`) that are part of the public `src/kms/` contract and tested in `kms::tests`.
   - **`src/kms/syncobj.rs`**: Add targeted `#[allow(dead_code)]` on `KmsFd::syncobj_import_sync_file` (currently only called in `#[cfg(test)]` tests, part of public `KmsFd` API).
   - **`src/kms/atomic.rs`**: Add `#[allow(dead_code)]` on `AtomicReq::is_empty` (tested in `kms::atomic::tests`).
4. Run `cargo check --bin tema` (verifying 0 warnings in `src/kms/` and updating `Cargo.lock`), verify `cargo tree` contains none of `drm`, `drm-ffi`, `drm-fourcc`, `drm-sys`, `bindgen`, or `clang-sys`, and run `cargo test --bin tema -- kms::` and `cargo fmt -- --check`.

### Tests
- `kms::` (all 15 unit tests)
- Full `cargo test --bin tema -- --test-threads=8` (run by coordinator after commit)

### Done when
```sh
cargo check --bin tema && ! cargo tree | rg '\b(drm-ffi|drm-fourcc|drm-sys|bindgen|clang-sys)\b|drm v0\.' && cargo test --bin tema -- kms:: && cargo fmt -- --check
```

**Commit:** `Remove external drm, drm-ffi, and drm-fourcc dependencies`
