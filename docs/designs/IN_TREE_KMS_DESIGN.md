# In-Tree DRM/KMS & Fourcc Layer (`src/kms/`) Design

## Goals
- Replace the external `drm` (custom `sebastiencs/drm-rs` fork), `drm-ffi`, and `drm-fourcc` crates with a lean, in-tree `kms` module in `tema`.
- Eliminate `bindgen v0.57.0` and `clang-sys` from `tema`'s build graph (currently pulled in solely by `drm-fourcc`'s `build_bindings` feature).
- Provide a cleaner, `tema`-native API: flat `NonZeroU32` handle IDs, a single zero-cost `KmsFd<'_>` entry point (no two-trait `Device` split), plain data structs (no `PlanarBuffer` trait ceremony), and built-in `Ord` / `Eq` / `Hash` on handles for `BTreeMap`/`BTreeSet`.
- Preserve 100% of existing DRM/KMS, atomic modeset/page-flip, syncobj, DRM lease, color-management (CTM/LUT/HDR), and capture behavior.

## Non-Goals
- Refactoring `tema`'s DRM state machine, scheduling, or modeset/page-flip logic inside `src/drm.rs` beyond mechanical API migration.
- Adding new KMS features (e.g. DRM color pipelines, writeback connectors) in this effort — those become trivial follow-ups once `src/kms/` lands.
- Supporting non-Linux platforms or legacy pre-atomic KMS ioctls (`set_crtc`, `page_flip`, `set_cursor`, `receive_events`).
- Replacing `src/render/amdgpu/ioctl.rs` (AMDGPU-specific CS/BO ioctls stay untouched).

---

## Architecture & Public API

`src/kms/` is a self-contained module talking directly to Linux DRM/KMS kernel `ioctl`s via `libc::ioctl` / `nix::ioctl_*` (no `libdrm` C dependency). It has four clean layers:

```
┌──────────────────────────────────────────────────────────┐
│  Callers: src/drm.rs, src/sync.rs, src/gbm/,             │
│           src/render/**, src/capture*, src/wayland_...   │
└───────────────────────────┬──────────────────────────────┘
                            │
┌───────────────────────────▼──────────────────────────────┐
│  src/kms/ (Safe Public API)                              │
│  • IDs & Fourcc: CrtcId, PlaneId, ConnectorId, ...       │
│                  KmsObject, DrmFourcc, Mode, Flags       │
│  • Entry point:  KmsFd<'_> (zero-cost BorrowedFd wrap)   │
│  • Requests:     AtomicReq, FbParams                     │
│  • Events:       parse_event (3-way raw byte decoder)    │
└───────────────────────────┬──────────────────────────────┘
                            │
┌───────────────────────────▼──────────────────────────────┐
│  src/kms/abi (Internal Linux UAPI #[repr(C)] + ioctls)   │
│  • Exact kernel structs & DRM_IOCTL_* numbers            │
│  • Verified by size_of / offset_of ABI unit tests        │
└──────────────────────────────────────────────────────────┘
```

### Public Contracts

1. **Flat `NonZeroU32` Resource IDs** (all `Copy + Clone + Debug + PartialEq + Eq + PartialOrd + Ord + Hash`):
   - `CrtcId`, `PlaneId`, `ConnectorId`, `EncoderId`, `FbId`, `PropId`, `BlobId`, `SyncobjId`, `GemHandle`.
   - Each provides `new(u32) -> Option<Self>`, `from_non_zero(NonZeroU32) -> Self`, `raw(self) -> u32`, and `as_non_zero(self) -> NonZeroU32`.
   - `KmsObject`: enum `Crtc(CrtcId) | Plane(PlaneId) | Connector(ConnectorId)` with `From<CrtcId>`, `From<PlaneId>`, `From<ConnectorId>` and `(obj_id, obj_type)` mapping for `OBJ_GETPROPERTIES` and `ATOMIC`.

2. **Pixel Formats (`DrmFourcc`)**:
   - `#[repr(u32)]` enum deriving `Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash`, covering the 16 formats `tema` uses (`Argb8888`, `Xrgb8888`, `Abgr8888`, `Rgba8888`, `Argb2101010`, `Xrgb2101010`, `Abgr2101010`, `Xbgr2101010`, `Abgr16161616f`, `Xbgr16161616f`, `Nv12`, `P010`, `R8`, `R16`, `Gr88`, `Gr1616`), defined via `const fn fourcc(a, b, c, d) -> u32`.
   - Implements `TryFrom<u32>` and `as_u32(self) -> u32`.

3. **Display Modes, Info Structs & Flags**:
   - `Mode`: `Copy, Clone, Debug, PartialEq, Eq` wrapper around `#[repr(C)]` `ModeInfo` (`drm_mode_modeinfo`, deriving `Default`) with `Mode::from_raw(ModeInfo) -> Self` (eliminating `unsafe transmute` in tests) and accessors (`raw`, `clock`, `size`, `hsync`, `vsync`, `hskew`, `vscan`, `vrefresh`, `flags`, `mode_type`, `name`, `as_raw_bytes`).
   - Bitflags: `ModeFlags`, `ModeTypeFlags`, `AtomicCommitFlags`, `FbCmd2Flags`, `SyncobjWaitFlags`, `SyncobjHandleFlags`.
   - Plain data info structs: `DriverInfo`, `ResourceHandles`, `ConnectorInfo` (`state: ConnectorState`, `connector_type_name`, `interface_id`, `modes: Vec<Mode>`, `encoders: Vec<EncoderId>`, `size: Option<(u32, u32)>`), `EncoderInfo` (`possible_crtcs: u32`), `CrtcInfo` (`mode: Option<Mode>`), `PlaneInfo` (`formats: Vec<u32>`, `possible_crtcs: u32`, `crtc: Option<CrtcId>`, `fb: Option<FbId>`), `PlaneType`, `PropertyInfo` & `PropertyValueType` (`Enum(Vec<EnumValue>)`, `Range(u64, u64)`, `SignedRange(i64, i64)`, `Bitmask(Vec<EnumValue>)`, `Blob`, `Object(u32)`, `Unknown(u32)`).
   - UAPI blob/damage/color structs exported cleanly: `ColorCtm`, `ColorLut`, `ModeRect`, `FormatModifierBlobHeader`, `FormatModifierEntry`.

4. **Atomic Request Builder (`AtomicReq`)**:
   - `AtomicReq::set(obj: impl Into<KmsObject>, prop: PropId, value: impl Into<AtomicValue>)` where `AtomicValue(u64)` implements `From<u64>`, `From<i64>` (two's-complement cast for signed properties such as `-1` `IN_FENCE_FD` and negative cursor hotspots), `From<bool>`, `From<Option<FbId>>`, `From<Option<CrtcId>>`, and `From<Option<BlobId>>` (`None` → `0`).
   - Preserves **last-write-wins deduplication** for duplicate `(obj, prop)` entries (matching `TaggedAtomicModeReq`).
   - Exposes read-only inspection accessors (`objects()`, `count_props_per_object()`, `props()`, `values()`) for `src/drm.rs` unit tests.

5. **Single Entry Point (`KmsFd<'a>`)**:
   - Zero-cost wrapper around `BorrowedFd<'a>` (`KmsFd::new<F: AsFd + ?Sized>(fd: &'a F) -> KmsFd<'a>`, plus `DrmFd::kms(&self) -> KmsFd<'_>`). Works on any DRM primary or render node FD without trait imports.
   - **Capabilities & driver:** `set_client_cap`, `get_driver_cap`, `get_driver`.
   - **KMS discovery:** `resources`, `planes`, `connector(id, force_probe)`, `encoder(id)`, `crtc(id)`, `plane(id)`.
   - **Properties & blobs:** `properties(obj: impl Into<KmsObject>)`, `property(id)`, `property_blob(id)`, `create_blob(&[u8])`, `create_blob_typed<T: KmsBlobElement>(&T)`, `create_blob_slice<T: KmsBlobElement>(&[T])` (where sealed marker trait `KmsBlobElement` is implemented only for `ModeInfo`, `ColorCtm`, `ColorLut`, and `ModeRect`), `destroy_blob(id)`.
   - **Framebuffers, GEM & Dumb buffers:** `add_framebuffer(&FbParams)`, `destroy_framebuffer(id)`, `prime_fd_to_handle(fd)`, `prime_handle_to_fd(handle, flags)`, `gem_close(handle)`, plus test/helper dumb-buffer methods (`create_dumb`, `map_dumb`, `destroy_dumb`).
   - **Atomic & Leases:** `atomic_commit(&AtomicReq, flags, user_data)` (preserving `tema`'s tagged `user_data` token for `PAGE_FLIP_EVENT`) and `create_lease(&[u32], flags) -> io::Result<OwnedFd>`.
   - **Syncobj:** `create_syncobj(signaled)`, `destroy_syncobj(id)`, `fd_to_syncobj(fd) -> io::Result<SyncobjId>` (`flags = 0`, allocates new handle), `syncobj_import_sync_file(id: SyncobjId, fd) -> io::Result<()>` (`IMPORT_SYNC_FILE` onto an existing handle, replacing the raw ioctl workaround in `src/render/vulkan/mod.rs`), `syncobj_to_fd(id, flags)`, `syncobj_timeline_signal(&[SyncobjId], &[u64])`, `syncobj_timeline_wait(&[SyncobjId], &[u64], timeout_nsec, flags)`, `syncobj_timeline_transfer(dst, dst_point, src, src_point, flags)`, `syncobj_eventfd(id, point, eventfd, flags)`.
   - **Event decoding:** `parse_event(bytes: &[u8]) -> Result<Option<(DrmEvent, usize)>, EventParseError>` distinguishing incomplete buffer (`Ok(None)`), malformed/truncated event (`Err(EventParseError { event_type, length })`), and parsed event with consumed byte length (`DrmEvent::FlipComplete { sequence, tv_sec, tv_usec, crtc_id, user_data }` or `DrmEvent::Ignored { event_type }`).

6. **Error Handling:**
   - All ioctl methods return `std::io::Result<T>` and preserve all kernel errnos verbatim (including `EINTR`, `ETIME`, `EPERM`, `EINVAL`, `EAGAIN`, `EBUSY`, `EACCES`, `ENOENT`) — specifically, `atomic_commit` and `syncobj_timeline_wait` do **not** swallow `EINTR` or remap `ETIME`, so `src/drm.rs::is_transient_modeset_commit_error` and `src/sync.rs` timeout handling stay identical. Two-pass count-then-fill discovery ioctls (`resources`, `planes`, `connector`, `properties`) retry only on kernel buffer-growth races (when returned count exceeds allocated slice).

---

## Decisions & Trade-offs

| Decision | Choice | Alternative Rejected & Why |
|---|---|---|
| **Handle representation** | Flat `NonZeroU32` newtypes (`CrtcId`, `PlaneId`, ...) with `Ord` | `drm-rs`-style nested `crtc::Handle` + `ResourceHandle` trait: verbose imports, required a custom fork just to add `Ord` and expose `CrtcListFilter.0`. |
| **Entry point** | Concrete `KmsFd<'_>` wrapping `BorrowedFd<'_>` | `trait KmsDevice`: forces every caller (renderers, `sync.rs`, `wp_linux_drm_syncobj_*`) to import a trait just to call a syncobj ioctl. |
| **Framebuffer creation** | Plain `FbParams` struct (`add_framebuffer`) | `PlanarBuffer` trait: `src/gbm/gbm.rs` currently has dead `Buffer`/`PlanarBuffer` trait impls only exercised by one unit test, while `src/drm.rs` already bypasses it with `drm_ffi::mode::add_fb2`. |
| **Ioctl mechanism** | Direct Linux `DRM_IOCTL_*` via `nix::ioctl_*` / `libc::ioctl` | Linking `libdrm` C library: adds C FFI/packaging dependency for thin ioctl wrappers we don't need. |
| **Fourcc enum** | Explicit 16-variant `#[repr(u32)]` `DrmFourcc` in `src/kms/` | Generating from `/usr/include/libdrm/drm_fourcc.h` via `bindgen`: reintroduces `bindgen` + `clang-sys` (the exact build-time dependency we want to drop). Adding a new fourcc is a 1-line `fourcc(...)` constant. |
| **Transition bridge** | Small temporary `From`/`Into` bridge in M2, deleted in M3 | Big-bang single-milestone swap across 30 files: harder to review cleanly and violates the hard refactor boundary around the 24k-LOC `src/drm.rs`. |

---

## Open Questions

None — all API style (`Option 1`: flat `NonZeroU32` IDs + `KmsFd<'_>` + plain structs) and milestone structure (`Option A`: 3 milestones) decisions are settled.

---

## Milestones

Each milestone is sized for one cohesive 3–5 phase plan with clean, fast cold reviews. Milestones run in order (M1 → M2 → M3).

### Milestone 1 — Greenfield `src/kms/` Module & Kernel ABI Tests
- **Delivers:** Complete, compiled, and ABI-tested `src/kms/` module covering all UAPI structs, ioctl numbers, flat `NonZeroU32` IDs, `DrmFourcc`, `Mode`, flags, `KmsFd<'_>` methods (caps, KMS discovery, properties/blobs, FB2/GEM/dumb buffers, tagged atomic commit, leases, syncobj), and raw event decoding.
- **Depends on:** Nothing.
- **Leaves out:** Any edits to existing callers (`src/drm.rs`, `src/sync.rs`, `src/gbm/`, `src/render/`, `Cargo.toml`).

### Milestone 2 — Migrate Non-`src/drm.rs` Callers & `src/drm.rs` Boundary Adapters
- **Delivers:** All 29 files outside `src/drm.rs` (`src/sync.rs`, `src/state.rs`, `src/gbm/gbm.rs`, `src/buffer_content.rs`, `src/capture*.rs`, `src/render/**`, `src/wayland_objects/*`) migrated to `crate::kms::*`; dead `drm::buffer::{Buffer, PlanarBuffer}` impls removed from `src/gbm/gbm.rs`; unused `drm::control::Device` import removed from `wp_linux_drm_syncobj_timeline_v1.rs`; raw `IMPORT_SYNC_FILE` ioctl in `src/render/vulkan/mod.rs` replaced with `KmsFd::syncobj_import_sync_file`. In `src/drm.rs`, only mechanical boundary adaptations are made (`Format.drm` and format-table helpers switch to `crate::kms::DrmFourcc`, `DrmFd::kms(&self)` is added, and temporary conversions bridge `Mode` and `SyncobjId` at `src/drm.rs`'s call boundaries).
- **Depends on:** Milestone 1 (compiled and verified `src/kms/`).
- **Leaves out:** `src/drm.rs`'s internal KMS discovery, atomic commit, modeset/page-flip, property/blob, lease, and event-parsing code, and `Cargo.toml` dependency removal.

### Milestone 3 — Migrate `src/drm.rs` & Remove `drm` / `drm-ffi` / `drm-fourcc`
- **Delivers:** `src/drm.rs` migrated completely to `crate::kms::*`; temporary M2 conversion bridges deleted; `drm`, `drm-ffi`, and `drm-fourcc` removed from `Cargo.toml` (eliminating `drm-sys`, `bindgen v0.57.0`, and `clang-sys` from `Cargo.lock`); full unit test suite and live hardware verification (modeset, page flips, CTM/Night Light, VRR, DPMS, syncobj, DRM leases, VT switch).
- **Depends on:** Milestone 2.
- **Leaves out:** New KMS features or behavioral changes to `src/drm.rs`.
