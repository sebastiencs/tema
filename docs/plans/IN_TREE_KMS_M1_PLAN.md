# In-Tree KMS Module — Milestone 1 Plan (`src/kms/`)

Build the complete, greenfield, kernel-ABI-verified `src/kms/` module specified in `docs/designs/IN_TREE_KMS_DESIGN.md`, with zero changes to existing callers (`src/drm.rs`, `src/sync.rs`, `src/gbm/`, `src/render/**`, `Cargo.toml`). Split into 4 small phases: (1) Linux DRM UAPI structs, constants, ioctl wrappers & ABI layout tests; (2) safe core types (`NonZeroU32` IDs, `DrmFourcc`, `Mode`, bitflags, `AtomicReq`, `FbParams`, `parse_event`); (3) `KmsFd<'_>` KMS discovery, properties, blobs, FB2/GEM/dumb buffers, atomic commit & leases; and (4) `KmsFd<'_>` syncobj ioctls & top-level re-exports.

**Prerequisites:** Clean checkout on `wip` (`HEAD >= c098af3`). No new crates or external dependencies (reuses existing `nix` 0.31 with `ioctl` feature, `libc` 0.2, `bitflags` 2.3 in `Cargo.toml`).

**Read first:**
- `docs/designs/IN_TREE_KMS_DESIGN.md` — full public API contracts, decisions, and milestone boundaries
- `src/drm.rs` — `TaggedAtomicModeReq` (L2767–2811), `DrmFd::try_create_lease` (L2865–2889), `DrmFd::atomic_commit_tagged` (L2891–2909), `DrmBuffer::next_event` (L9060–9103)
- `src/sync.rs` — syncobj wait/signal/eventfd/transfer call patterns (L120–215, L325–345)
- `src/render/vulkan/mod.rs` — `IMPORT_SYNC_FILE` ioctl pattern (L737–739, L861–875)
- `src/main.rs` — top-level `mod` declarations (L170–232; `mod kms;` goes alphabetically between `mod ipc;` at L191 and `mod libinput;` at L192)

---

## What it is, and what it is not

**When done, this works:**
- `crate::kms` compiles cleanly with zero warnings (using `#![allow(dead_code)]` on `src/kms/mod.rs` until M2/M3 migrate callers, removed in M3).
- All 38 Linux DRM UAPI `#[repr(C)]` structs and 32 `DRM_IOCTL_*` opcodes are verified by unit tests (`size_of`, `align_of`, `offset_of!`, and x86_64 ioctl opcode equality).
- All safe public types (`CrtcId`, `PlaneId`, `ConnectorId`, `EncoderId`, `FbId`, `PropId`, `BlobId`, `SyncobjId`, `GemHandle`, `KmsObject`, `DrmFourcc`, `Mode`, `ModeInfo`, bitflags, `AtomicReq`, `AtomicValue`, `FbParams`, `KmsBlobElement`, `DrmEvent`, `EventParseError`, `KmsFd<'_>`) are implemented and unit-tested.

**Out of scope:**
- Migrating any existing caller (`src/drm.rs`, `src/sync.rs`, `src/gbm/gbm.rs`, `src/render/**`, `src/state.rs`, `src/capture*`, `src/wayland_objects/*`) — goes in **M2** and **M3**.
- Removing `drm`, `drm-ffi`, or `drm-fourcc` from `Cargo.toml` — goes in **M3**.
- Touching `config.toml.example`.

---

## Decisions this plan relies on

| ID | Summary |
|---|---|
| Design §1 | Flat `#[repr(transparent)]` `NonZeroU32` resource IDs (`CrtcId`, `PlaneId`, ...) with `Ord` + `KmsObject` enum. |
| Design §2 | Explicit 16-variant `#[repr(u32)]` `DrmFourcc` with `const fn fourcc(a, b, c, d)` (zero `bindgen`). |
| Design §3 | `Mode::from_raw(ModeInfo)` eliminates `unsafe transmute` in tests; plain `DriverInfo`/`ConnectorInfo`/`EncoderInfo`/`CrtcInfo`/`PlaneInfo`/`PropertyInfo` structs. |
| Design §4 | `AtomicReq` with `AtomicValue` (`From<u64>`, `From<i64>`, `From<bool>`, `From<FbId/CrtcId/BlobId>` & `Option<...>`), last-write-wins dedup on `(obj, prop)`, and read-only inspection accessors. |
| Design §5 | Single zero-cost `KmsFd<'_>` entry point; sealed `KmsBlobElement` for `create_blob_typed` & `create_blob_slice`; split `fd_to_syncobj` vs `syncobj_import_sync_file`; 3-way `parse_event`. |
| Design §6 | Verbatim kernel errno preservation (`EINTR`, `ETIME`, `EPERM`, `EINVAL`, `EAGAIN`, `EBUSY`, `EACCES`, `ENOENT`); retry only on two-pass discovery buffer-growth races. |

---

## Versions

No new dependencies.

---

## Dependency Graph

```
Phase 1 (UAPI ABI structs + ioctls + ABI tests)
   │
   ▼
Phase 2 (Safe types: IDs, Fourcc, Mode, Flags, AtomicReq, parse_event)
   │
   ▼
Phase 3 (KmsFd KMS/GEM/Atomic/Lease)
   │
   ▼
Phase 4 (KmsFd Syncobj — extends KmsFd<'a> defined in Phase 3)
```

| Phase | Files Edited / Created |
|---|---|
| Phase 1 | `src/kms/abi.rs` (new), `src/kms/mod.rs` (new), `src/main.rs` |
| Phase 2 | `src/kms/types.rs` (new), `src/kms/atomic.rs` (new), `src/kms/event.rs` (new), `src/kms/mod.rs` |
| Phase 3 | `src/kms/device.rs` (new), `src/kms/mod.rs` |
| Phase 4 | `src/kms/syncobj.rs` (new), `src/kms/mod.rs` |

---

## Phase 1: Linux DRM UAPI Structs, Constants & Ioctl Definitions

**Goal:** Define `src/kms/abi.rs` with all 38 exact `#[repr(C)]` kernel structs, UAPI constants, and 32 `DRM_IOCTL_*` wrappers, verified by exhaustive ABI layout and opcode unit tests.

**Edit:**
- `src/kms/abi.rs` (new)
- `src/kms/mod.rs` (new)
- `src/main.rs`

### Contracts

In `src/kms/mod.rs`:
```rust
#![allow(dead_code)] // Removed in M3 once all callers migrate from drm-rs.

pub(crate) mod abi;
```

In `src/kms/abi.rs` — **Constants:**
```rust
use core::ffi::{c_char, c_int};

pub const DRM_IOCTL_BASE: u8 = b'd';
pub const DRM_DISPLAY_MODE_LEN: usize = 32;
pub const DRM_PROP_NAME_LEN: usize = 32;

// Client capabilities (DRM_IOCTL_SET_CLIENT_CAP)
pub const DRM_CLIENT_CAP_UNIVERSAL_PLANES: u64 = 2;
pub const DRM_CLIENT_CAP_ATOMIC: u64 = 3;
pub const DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT: u64 = 6;

// Driver capabilities (DRM_IOCTL_GET_CAP)
pub const DRM_CAP_CURSOR_WIDTH: u64 = 8;
pub const DRM_CAP_CURSOR_HEIGHT: u64 = 9;
pub const DRM_CAP_SYNCOBJ_TIMELINE: u64 = 20;
pub const DRM_CAP_ATOMIC_ASYNC_PAGE_FLIP: u64 = 21;

// KMS object types
pub const DRM_MODE_OBJECT_CRTC: u32 = 0xcccc_cccc;
pub const DRM_MODE_OBJECT_CONNECTOR: u32 = 0xc0c0_c0c0;
pub const DRM_MODE_OBJECT_PLANE: u32 = 0xeeee_eeee;

// Connector connection states
pub const DRM_MODE_CONNECTED: u32 = 1;
pub const DRM_MODE_DISCONNECTED: u32 = 2;
pub const DRM_MODE_UNKNOWNCONNECTION: u32 = 3;

// Connector types
pub const DRM_MODE_CONNECTOR_UNKNOWN: u32 = 0;
pub const DRM_MODE_CONNECTOR_VGA: u32 = 1;
pub const DRM_MODE_CONNECTOR_DVII: u32 = 2;
pub const DRM_MODE_CONNECTOR_DVID: u32 = 3;
pub const DRM_MODE_CONNECTOR_DVIA: u32 = 4;
pub const DRM_MODE_CONNECTOR_COMPOSITE: u32 = 5;
pub const DRM_MODE_CONNECTOR_SVIDEO: u32 = 6;
pub const DRM_MODE_CONNECTOR_LVDS: u32 = 7;
pub const DRM_MODE_CONNECTOR_COMPONENT: u32 = 8;
pub const DRM_MODE_CONNECTOR_9PINDIN: u32 = 9;
pub const DRM_MODE_CONNECTOR_DISPLAYPORT: u32 = 10;
pub const DRM_MODE_CONNECTOR_HDMIA: u32 = 11;
pub const DRM_MODE_CONNECTOR_HDMIB: u32 = 12;
pub const DRM_MODE_CONNECTOR_TV: u32 = 13;
pub const DRM_MODE_CONNECTOR_EDP: u32 = 14;
pub const DRM_MODE_CONNECTOR_VIRTUAL: u32 = 15;
pub const DRM_MODE_CONNECTOR_DSI: u32 = 16;
pub const DRM_MODE_CONNECTOR_DPI: u32 = 17;
pub const DRM_MODE_CONNECTOR_WRITEBACK: u32 = 18;
pub const DRM_MODE_CONNECTOR_SPI: u32 = 19;
pub const DRM_MODE_CONNECTOR_USB: u32 = 20;

// Property flags
pub const DRM_MODE_PROP_PENDING: u32 = 1 << 0;
pub const DRM_MODE_PROP_RANGE: u32 = 1 << 1;
pub const DRM_MODE_PROP_IMMUTABLE: u32 = 1 << 2;
pub const DRM_MODE_PROP_ENUM: u32 = 1 << 3;
pub const DRM_MODE_PROP_BLOB: u32 = 1 << 4;
pub const DRM_MODE_PROP_BITMASK: u32 = 1 << 5;
pub const DRM_MODE_PROP_LEGACY_TYPE: u32 =
    DRM_MODE_PROP_RANGE | DRM_MODE_PROP_ENUM | DRM_MODE_PROP_BLOB | DRM_MODE_PROP_BITMASK;
pub const DRM_MODE_PROP_EXTENDED_TYPE: u32 = 0x0000_ffc0;
pub const DRM_MODE_PROP_OBJECT: u32 = 1 << 6;
pub const DRM_MODE_PROP_SIGNED_RANGE: u32 = 2 << 6;
pub const DRM_MODE_PROP_ATOMIC: u32 = 0x8000_0000;

// Atomic & page-flip flags
pub const DRM_MODE_PAGE_FLIP_EVENT: u32 = 0x01;
pub const DRM_MODE_PAGE_FLIP_ASYNC: u32 = 0x02;
pub const DRM_MODE_ATOMIC_TEST_ONLY: u32 = 0x0100;
pub const DRM_MODE_ATOMIC_NONBLOCK: u32 = 0x0200;
pub const DRM_MODE_ATOMIC_ALLOW_MODESET: u32 = 0x0400;

// Framebuffer flags
pub const DRM_MODE_FB_INTERLACED: u32 = 1 << 0;
pub const DRM_MODE_FB_MODIFIERS: u32 = 1 << 1;

// Mode type flags
pub const DRM_MODE_TYPE_BUILTIN: u32 = 1 << 0;
pub const DRM_MODE_TYPE_CLOCK_C: u32 = (1 << 1) | DRM_MODE_TYPE_BUILTIN;
pub const DRM_MODE_TYPE_CRTC_C: u32 = (1 << 2) | DRM_MODE_TYPE_BUILTIN;
pub const DRM_MODE_TYPE_PREFERRED: u32 = 1 << 3;
pub const DRM_MODE_TYPE_DEFAULT: u32 = 1 << 4;
pub const DRM_MODE_TYPE_USERDEF: u32 = 1 << 5;
pub const DRM_MODE_TYPE_DRIVER: u32 = 1 << 6;

// Mode timing flags
pub const DRM_MODE_FLAG_PHSYNC: u32 = 1 << 0;
pub const DRM_MODE_FLAG_NHSYNC: u32 = 1 << 1;
pub const DRM_MODE_FLAG_PVSYNC: u32 = 1 << 2;
pub const DRM_MODE_FLAG_NVSYNC: u32 = 1 << 3;
pub const DRM_MODE_FLAG_INTERLACE: u32 = 1 << 4;
pub const DRM_MODE_FLAG_DBLSCAN: u32 = 1 << 5;
pub const DRM_MODE_FLAG_CSYNC: u32 = 1 << 6;
pub const DRM_MODE_FLAG_PCSYNC: u32 = 1 << 7;
pub const DRM_MODE_FLAG_NCSYNC: u32 = 1 << 8;
pub const DRM_MODE_FLAG_HSKEW: u32 = 1 << 9;
pub const DRM_MODE_FLAG_BCAST: u32 = 1 << 10;
pub const DRM_MODE_FLAG_PIXMUX: u32 = 1 << 11;
pub const DRM_MODE_FLAG_DBLCLK: u32 = 1 << 12;
pub const DRM_MODE_FLAG_CLKDIV2: u32 = 1 << 13;

// Syncobj flags
pub const DRM_SYNCOBJ_CREATE_SIGNALED: u32 = 1 << 0;
pub const DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_EXPORT_SYNC_FILE: u32 = 1 << 0;
pub const DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_IMPORT_SYNC_FILE: u32 = 1 << 0;
pub const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL: u32 = 1 << 0;
pub const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT: u32 = 1 << 1;
pub const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE: u32 = 1 << 2;
pub const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_DEADLINE: u32 = 1 << 3;

// Events & PRIME open flags
pub const DRM_EVENT_VBLANK: u32 = 0x01;
pub const DRM_EVENT_FLIP_COMPLETE: u32 = 0x02;
pub const DRM_EVENT_CRTC_SEQUENCE: u32 = 0x03;
pub const DRM_CLOEXEC: u32 = libc::O_CLOEXEC as u32;
pub const DRM_RDWR: u32 = libc::O_RDWR as u32;
```

In `src/kms/abi.rs` — **All 38 `#[repr(C)]` UAPI Structs** (`#[allow(non_camel_case_types)]`):
```rust
// Note: Linux `drm_ioctl()` accepts larger userspace structs on older kernels as long
// as trailing extension fields (`drm_syncobj_handle::point`, `drm_syncobj_timeline_wait::deadline_nsec`)
// are zero-initialized.

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct drm_version {
    pub version_major: c_int,
    pub version_minor: c_int,
    pub version_patchlevel: c_int,
    pub name_len: usize,
    pub name: *mut c_char,
    pub date_len: usize,
    pub date: *mut c_char,
    pub desc_len: usize,
    pub desc: *mut c_char,
}
impl Default for drm_version {
    fn default() -> Self {
        Self {
            version_major: 0,
            version_minor: 0,
            version_patchlevel: 0,
            name_len: 0,
            name: core::ptr::null_mut(),
            date_len: 0,
            date: core::ptr::null_mut(),
            desc_len: 0,
            desc: core::ptr::null_mut(),
        }
    }
}

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_get_cap { pub capability: u64, pub value: u64 }

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_set_client_cap { pub capability: u64, pub value: u64 }

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_gem_close { pub handle: u32, pub pad: u32 }

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_prime_handle { pub handle: u32, pub flags: u32, pub fd: i32 }

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_card_res {
    pub fb_id_ptr: u64,
    pub crtc_id_ptr: u64,
    pub connector_id_ptr: u64,
    pub encoder_id_ptr: u64,
    pub count_fbs: u32,
    pub count_crtcs: u32,
    pub count_connectors: u32,
    pub count_encoders: u32,
    pub min_width: u32,
    pub max_width: u32,
    pub min_height: u32,
    pub max_height: u32,
}

#[repr(C)] #[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct drm_mode_modeinfo {
    pub clock: u32,
    pub hdisplay: u16,
    pub hsync_start: u16,
    pub hsync_end: u16,
    pub htotal: u16,
    pub hskew: u16,
    pub vdisplay: u16,
    pub vsync_start: u16,
    pub vsync_end: u16,
    pub vtotal: u16,
    pub vscan: u16,
    pub vrefresh: u32,
    pub flags: u32,
    pub type_: u32,
    pub name: [c_char; DRM_DISPLAY_MODE_LEN],
}

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_crtc {
    pub set_connectors_ptr: u64,
    pub count_connectors: u32,
    pub crtc_id: u32,
    pub fb_id: u32,
    pub x: u32,
    pub y: u32,
    pub gamma_size: u32,
    pub mode_valid: u32,
    pub mode: drm_mode_modeinfo,
}

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_get_encoder {
    pub encoder_id: u32,
    pub encoder_type: u32,
    pub crtc_id: u32,
    pub possible_crtcs: u32,
    pub possible_clones: u32,
}

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_get_connector {
    pub encoders_ptr: u64,
    pub modes_ptr: u64,
    pub props_ptr: u64,
    pub prop_values_ptr: u64,
    pub count_modes: u32,
    pub count_props: u32,
    pub count_encoders: u32,
    pub encoder_id: u32,
    pub connector_id: u32,
    pub connector_type: u32,
    pub connector_type_id: u32,
    pub connection: u32,
    pub mm_width: u32,
    pub mm_height: u32,
    pub subpixel: u32,
    pub pad: u32,
}

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_get_property {
    pub values_ptr: u64,
    pub enum_blob_ptr: u64,
    pub prop_id: u32,
    pub flags: u32,
    pub name: [c_char; DRM_PROP_NAME_LEN],
    pub count_values: u32,
    pub count_enum_blobs: u32,
}

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_property_enum {
    pub value: u64,
    pub name: [c_char; DRM_PROP_NAME_LEN],
}

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_get_blob { pub blob_id: u32, pub length: u32, pub data: u64 }

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_create_blob { pub data: u64, pub length: u32, pub blob_id: u32 }

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_destroy_blob { pub blob_id: u32 }

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_obj_get_properties {
    pub props_ptr: u64,
    pub prop_values_ptr: u64,
    pub count_props: u32,
    pub obj_id: u32,
    pub obj_type: u32,
}

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_get_plane_res { pub plane_id_ptr: u64, pub count_planes: u32 }

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_get_plane {
    pub plane_id: u32,
    pub crtc_id: u32,
    pub fb_id: u32,
    pub possible_crtcs: u32,
    pub gamma_size: u32,
    pub count_format_types: u32,
    pub format_type_ptr: u64,
}

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_fb_cmd2 {
    pub fb_id: u32,
    pub width: u32,
    pub height: u32,
    pub pixel_format: u32,
    pub flags: u32,
    pub handles: [u32; 4],
    pub pitches: [u32; 4],
    pub offsets: [u32; 4],
    pub modifier: [u64; 4],
}

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_atomic {
    pub flags: u32,
    pub count_objs: u32,
    pub objs_ptr: u64,
    pub count_props_ptr: u64,
    pub props_ptr: u64,
    pub prop_values_ptr: u64,
    pub reserved: u64,
    pub user_data: u64,
}

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_create_lease {
    pub object_ids: u64,
    pub object_count: u32,
    pub flags: u32,
    pub lessee_id: u32,
    pub fd: u32,
}

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_create_dumb {
    pub height: u32,
    pub width: u32,
    pub bpp: u32,
    pub flags: u32,
    pub handle: u32,
    pub pitch: u32,
    pub size: u64,
}

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_map_dumb { pub handle: u32, pub pad: u32, pub offset: u64 }

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_destroy_dumb { pub handle: u32 }

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_syncobj_create { pub handle: u32, pub flags: u32 }

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_syncobj_destroy { pub handle: u32, pub pad: u32 }

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_syncobj_handle {
    pub handle: u32,
    pub flags: u32,
    pub fd: i32,
    pub pad: u32,
    pub point: u64,
}

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_syncobj_timeline_array {
    pub handles: u64,
    pub points: u64,
    pub count_handles: u32,
    pub flags: u32,
}

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_syncobj_timeline_wait {
    pub handles: u64,
    pub points: u64,
    pub timeout_nsec: i64,
    pub count_handles: u32,
    pub flags: u32,
    pub first_signaled: u32,
    pub pad: u32,
    pub deadline_nsec: u64,
}

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_syncobj_transfer {
    pub src_handle: u32,
    pub dst_handle: u32,
    pub src_point: u64,
    pub dst_point: u64,
    pub flags: u32,
    pub pad: u32,
}

#[repr(C)] #[derive(Copy, Clone, Debug, Default)]
pub struct drm_syncobj_eventfd {
    pub handle: u32,
    pub flags: u32,
    pub point: u64,
    pub fd: i32,
    pub pad: u32,
}

#[repr(C)] #[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct drm_color_ctm { pub matrix: [u64; 9] }

#[repr(C)] #[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct drm_color_lut { pub red: u16, pub green: u16, pub blue: u16, pub reserved: u16 }

#[repr(C)] #[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct drm_mode_rect { pub x1: i32, pub y1: i32, pub x2: i32, pub y2: i32 }

#[repr(C)] #[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct drm_format_modifier_blob {
    pub version: u32,
    pub flags: u32,
    pub count_formats: u32,
    pub formats_offset: u32,
    pub count_modifiers: u32,
    pub modifiers_offset: u32,
}

#[repr(C)] #[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct drm_format_modifier {
    pub formats: u64,
    pub offset: u32,
    pub pad: u32,
    pub modifier: u64,
}

#[repr(C)] #[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct drm_event { pub type_: u32, pub length: u32 }

#[repr(C)] #[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct drm_event_vblank {
    pub base: drm_event,
    pub user_data: u64,
    pub tv_sec: u32,
    pub tv_usec: u32,
    pub sequence: u32,
    pub crtc_id: u32,
}
```

In `src/kms/abi.rs` — **All 32 Ioctls & Helper:**
```rust
nix::ioctl_readwrite!(drm_ioctl_version, DRM_IOCTL_BASE, 0x00, drm_version);
nix::ioctl_write_ptr!(drm_ioctl_gem_close, DRM_IOCTL_BASE, 0x09, drm_gem_close);
nix::ioctl_readwrite!(drm_ioctl_get_cap, DRM_IOCTL_BASE, 0x0c, drm_get_cap);
nix::ioctl_write_ptr!(drm_ioctl_set_client_cap, DRM_IOCTL_BASE, 0x0d, drm_set_client_cap);
nix::ioctl_readwrite!(drm_ioctl_prime_handle_to_fd, DRM_IOCTL_BASE, 0x2d, drm_prime_handle);
nix::ioctl_readwrite!(drm_ioctl_prime_fd_to_handle, DRM_IOCTL_BASE, 0x2e, drm_prime_handle);
nix::ioctl_readwrite!(drm_ioctl_mode_get_resources, DRM_IOCTL_BASE, 0xa0, drm_mode_card_res);
nix::ioctl_readwrite!(drm_ioctl_mode_get_crtc, DRM_IOCTL_BASE, 0xa1, drm_mode_crtc);
nix::ioctl_readwrite!(drm_ioctl_mode_get_encoder, DRM_IOCTL_BASE, 0xa6, drm_mode_get_encoder);
nix::ioctl_readwrite!(drm_ioctl_mode_get_connector, DRM_IOCTL_BASE, 0xa7, drm_mode_get_connector);
nix::ioctl_readwrite!(drm_ioctl_mode_get_property, DRM_IOCTL_BASE, 0xaa, drm_mode_get_property);
nix::ioctl_readwrite!(drm_ioctl_mode_get_prop_blob, DRM_IOCTL_BASE, 0xac, drm_mode_get_blob);
nix::ioctl_readwrite!(drm_ioctl_mode_rm_fb, DRM_IOCTL_BASE, 0xaf, u32);
nix::ioctl_readwrite!(drm_ioctl_mode_create_dumb, DRM_IOCTL_BASE, 0xb2, drm_mode_create_dumb);
nix::ioctl_readwrite!(drm_ioctl_mode_map_dumb, DRM_IOCTL_BASE, 0xb3, drm_mode_map_dumb);
nix::ioctl_readwrite!(drm_ioctl_mode_destroy_dumb, DRM_IOCTL_BASE, 0xb4, drm_mode_destroy_dumb);
nix::ioctl_readwrite!(drm_ioctl_mode_get_plane_resources, DRM_IOCTL_BASE, 0xb5, drm_mode_get_plane_res);
nix::ioctl_readwrite!(drm_ioctl_mode_get_plane, DRM_IOCTL_BASE, 0xb6, drm_mode_get_plane);
nix::ioctl_readwrite!(drm_ioctl_mode_add_fb2, DRM_IOCTL_BASE, 0xb8, drm_mode_fb_cmd2);
nix::ioctl_readwrite!(drm_ioctl_mode_obj_get_properties, DRM_IOCTL_BASE, 0xb9, drm_mode_obj_get_properties);
nix::ioctl_readwrite!(drm_ioctl_mode_atomic, DRM_IOCTL_BASE, 0xbc, drm_mode_atomic);
nix::ioctl_readwrite!(drm_ioctl_mode_create_prop_blob, DRM_IOCTL_BASE, 0xbd, drm_mode_create_blob);
nix::ioctl_readwrite!(drm_ioctl_mode_destroy_prop_blob, DRM_IOCTL_BASE, 0xbe, drm_mode_destroy_blob);
nix::ioctl_readwrite!(drm_ioctl_syncobj_create, DRM_IOCTL_BASE, 0xbf, drm_syncobj_create);
nix::ioctl_readwrite!(drm_ioctl_syncobj_destroy, DRM_IOCTL_BASE, 0xc0, drm_syncobj_destroy);
nix::ioctl_readwrite!(drm_ioctl_syncobj_handle_to_fd, DRM_IOCTL_BASE, 0xc1, drm_syncobj_handle);
nix::ioctl_readwrite!(drm_ioctl_syncobj_fd_to_handle, DRM_IOCTL_BASE, 0xc2, drm_syncobj_handle);
nix::ioctl_readwrite!(drm_ioctl_mode_create_lease, DRM_IOCTL_BASE, 0xc6, drm_mode_create_lease);
nix::ioctl_readwrite!(drm_ioctl_syncobj_timeline_wait, DRM_IOCTL_BASE, 0xca, drm_syncobj_timeline_wait);
nix::ioctl_readwrite!(drm_ioctl_syncobj_transfer, DRM_IOCTL_BASE, 0xcc, drm_syncobj_transfer);
nix::ioctl_readwrite!(drm_ioctl_syncobj_timeline_signal, DRM_IOCTL_BASE, 0xcd, drm_syncobj_timeline_array);
nix::ioctl_readwrite!(drm_ioctl_syncobj_eventfd, DRM_IOCTL_BASE, 0xcf, drm_syncobj_eventfd);

pub(crate) fn ioctl_result(res: nix::Result<libc::c_int>) -> std::io::Result<()> {
    res.map(|_| ()).map_err(|errno| std::io::Error::from_raw_os_error(errno as i32))
}
```

### Steps
1. Create `src/kms/abi.rs` with all constants, all 38 structs, all 32 `nix::ioctl_*` definitions, and `ioctl_result`.
2. Create `src/kms/mod.rs` with `#![allow(dead_code)]` and `pub(crate) mod abi;`.
3. Add `mod kms;` to `src/main.rs` between `mod ipc;` and `mod libinput;`.
4. Add unit tests in `src/kms/abi.rs`:
   - `uapi_struct_sizes_and_alignments_match_linux_x86_64`: assert `size_of` and `align_of` for all 38 structs on `#[cfg(target_arch = "x86_64")]` (64/8, 16/8, 16/8, 8/4, 12/4, 64/8, 68/4, 104/8, 20/4, 80/8, 64/8, 40/8, 16/8, 16/8, 4/4, 32/8, 16/8, 32/8, 104/8, 56/8, 24/8, 32/8, 16/8, 4/4, 8/4, 8/4, 24/8, 24/8, 48/8, 32/8, 24/8, 72/8, 8/2, 16/4, 24/4, 24/8, 8/4, 32/8).
   - `uapi_padded_field_offsets_match_linux_x86_64`: assert `std::mem::offset_of!` for `drm_version::name_len == 16`, `drm_mode_fb_cmd2::modifier == 72`, `drm_syncobj_handle::point == 16`, `drm_syncobj_timeline_wait::deadline_nsec == 40`, `drm_event_vblank::user_data == 8`, `drm_format_modifier::modifier == 16`.
   - `ioctl_request_codes_match_linux_x86_64`: assert `nix::request_code_readwrite!` / `nix::request_code_write!` (note: their 3rd argument is `core::mem::size_of::<T>()`, not the type `T`) cast `as u32` equals the verified x86_64 opcodes (`0xc0406400`, `0x40086409`, `0xc010640c`, `0x4010640d`, `0xc00c642d`, `0xc00c642e`, `0xc04064a0`, `0xc06864a1`, `0xc01464a6`, `0xc05064a7`, `0xc04064aa`, `0xc01064ac`, `0xc00464af`, `0xc02064b2`, `0xc01064b3`, `0xc00464b4`, `0xc01064b5`, `0xc02064b6`, `0xc06864b8`, `0xc02064b9`, `0xc03864bc`, `0xc01064bd`, `0xc00464be`, `0xc00864bf`, `0xc00864c0`, `0xc01864c1`, `0xc01864c2`, `0xc01864c6`, `0xc03064ca`, `0xc02064cc`, `0xc01864cd`, `0xc01864cf`).

### Tests
- `kms::abi::tests::uapi_struct_sizes_and_alignments_match_linux_x86_64`
- `kms::abi::tests::uapi_padded_field_offsets_match_linux_x86_64`
- `kms::abi::tests::ioctl_request_codes_match_linux_x86_64`

### Done when
```sh
cargo test --bin tema -- kms::abi:: && cargo fmt -- --check
```

**Commit:** `Add in-tree Linux DRM UAPI structs, ioctls, and ABI tests`

---

## Phase 2: Core Safe Types (`IDs`, `DrmFourcc`, `Mode`, Bitflags, `AtomicReq`, `parse_event`)

**Goal:** Implement all pure-Rust public types, `DrmFourcc`, `Mode`, all 6 `bitflags!` types, `AtomicReq`, `FbParams`, `KmsBlobElement`, and `parse_event` in `src/kms/` with thorough unit tests.

**Edit:**
- `src/kms/types.rs` (new)
- `src/kms/atomic.rs` (new)
- `src/kms/event.rs` (new)
- `src/kms/mod.rs`

### Contracts

In `src/kms/types.rs`:
```rust
macro_rules! define_kms_id {
    ($name:ident) => {
        #[repr(transparent)]
        #[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(core::num::NonZeroU32);

        impl $name {
            pub const fn new(raw: u32) -> Option<Self> {
                match core::num::NonZeroU32::new(raw) {
                    Some(id) => Some(Self(id)),
                    None => None,
                }
            }
            pub const fn from_non_zero(id: core::num::NonZeroU32) -> Self { Self(id) }
            pub const fn raw(self) -> u32 { self.0.get() }
            pub const fn as_non_zero(self) -> core::num::NonZeroU32 { self.0 }
        }
    };
}

define_kms_id!(CrtcId);
define_kms_id!(PlaneId);
define_kms_id!(ConnectorId);
define_kms_id!(EncoderId);
define_kms_id!(FbId);
define_kms_id!(PropId);
define_kms_id!(BlobId);
define_kms_id!(SyncobjId);
define_kms_id!(GemHandle);

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KmsObject {
    Crtc(CrtcId),
    Plane(PlaneId),
    Connector(ConnectorId),
}
// Impl From<CrtcId>, From<PlaneId>, From<ConnectorId> for KmsObject.
// `id(self) -> u32`, `object_type(self) -> u32` (DRM_MODE_OBJECT_CRTC / PLANE / CONNECTOR).

pub const fn fourcc(a: u8, b: u8, c: u8, d: u8) -> u32 {
    u32::from_le_bytes([a, b, c, d])
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct UnknownFourcc(pub u32);
// Impl std::fmt::Display and std::error::Error for UnknownFourcc.

#[repr(u32)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DrmFourcc {
    Argb8888 = fourcc(b'A', b'R', b'2', b'4'),
    Xrgb8888 = fourcc(b'X', b'R', b'2', b'4'),
    Abgr8888 = fourcc(b'A', b'B', b'2', b'4'),
    Rgba8888 = fourcc(b'R', b'A', b'2', b'4'),
    Argb2101010 = fourcc(b'A', b'R', b'3', b'0'),
    Xrgb2101010 = fourcc(b'X', b'R', b'3', b'0'),
    Abgr2101010 = fourcc(b'A', b'B', b'3', b'0'),
    Xbgr2101010 = fourcc(b'X', b'B', b'3', b'0'),
    Abgr16161616f = fourcc(b'A', b'B', b'4', b'H'),
    Xbgr16161616f = fourcc(b'X', b'B', b'4', b'H'),
    Nv12 = fourcc(b'N', b'V', b'1', b'2'),
    P010 = fourcc(b'P', b'0', b'1', b'0'),
    R8 = fourcc(b'R', b'8', b' ', b' '),
    R16 = fourcc(b'R', b'1', b'6', b' '),
    Gr88 = fourcc(b'G', b'R', b'8', b'8'),
    Gr1616 = fourcc(b'G', b'R', b'3', b'2'),
}
// Impl TryFrom<u32, Error = UnknownFourcc> and `pub const fn as_u32(self) -> u32`.

pub type ModeInfo = crate::kms::abi::drm_mode_modeinfo;
pub type ColorCtm = crate::kms::abi::drm_color_ctm;
pub type ColorLut = crate::kms::abi::drm_color_lut;
pub type ModeRect = crate::kms::abi::drm_mode_rect;
pub type FormatModifierBlobHeader = crate::kms::abi::drm_format_modifier_blob;
pub type FormatModifierEntry = crate::kms::abi::drm_format_modifier;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Mode(ModeInfo);
// Methods: from_raw(ModeInfo) -> Self, raw(&self) -> &ModeInfo, as_raw_bytes(&self) -> &[u8],
// clock(&self) -> u32, size(&self) -> (u16, u16) /* (hdisplay, vdisplay) */,
// hsync(&self) -> (u16, u16, u16) /* (hsync_start, hsync_end, htotal) */,
// vsync(&self) -> (u16, u16, u16) /* (vsync_start, vsync_end, vtotal) */,
// hskew(&self) -> u16, vscan(&self) -> u16,
// vrefresh(&self) -> u32, flags(&self) -> ModeFlags (using from_bits_retain),
// mode_type(&self) -> ModeTypeFlags (using from_bits_retain), name(&self) -> &CStr.

bitflags::bitflags! {
    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
    pub struct ModeFlags: u32 {
        const PHSYNC    = abi::DRM_MODE_FLAG_PHSYNC;
        const NHSYNC    = abi::DRM_MODE_FLAG_NHSYNC;
        const PVSYNC    = abi::DRM_MODE_FLAG_PVSYNC;
        const NVSYNC    = abi::DRM_MODE_FLAG_NVSYNC;
        const INTERLACE = abi::DRM_MODE_FLAG_INTERLACE;
        const DBLSCAN   = abi::DRM_MODE_FLAG_DBLSCAN;
        const CSYNC     = abi::DRM_MODE_FLAG_CSYNC;
        const PCSYNC    = abi::DRM_MODE_FLAG_PCSYNC;
        const NCSYNC    = abi::DRM_MODE_FLAG_NCSYNC;
        const HSKEW     = abi::DRM_MODE_FLAG_HSKEW;
        const BCAST     = abi::DRM_MODE_FLAG_BCAST;
        const PIXMUX    = abi::DRM_MODE_FLAG_PIXMUX;
        const DBLCLK    = abi::DRM_MODE_FLAG_DBLCLK;
        const CLKDIV2   = abi::DRM_MODE_FLAG_CLKDIV2;
    }

    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
    pub struct ModeTypeFlags: u32 {
        const BUILTIN   = abi::DRM_MODE_TYPE_BUILTIN;
        const CLOCK_C   = abi::DRM_MODE_TYPE_CLOCK_C;
        const CRTC_C    = abi::DRM_MODE_TYPE_CRTC_C;
        const PREFERRED = abi::DRM_MODE_TYPE_PREFERRED;
        const DEFAULT   = abi::DRM_MODE_TYPE_DEFAULT;
        const USERDEF   = abi::DRM_MODE_TYPE_USERDEF;
        const DRIVER    = abi::DRM_MODE_TYPE_DRIVER;
    }

    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
    pub struct AtomicCommitFlags: u32 {
        const PAGE_FLIP_EVENT = abi::DRM_MODE_PAGE_FLIP_EVENT;
        const PAGE_FLIP_ASYNC = abi::DRM_MODE_PAGE_FLIP_ASYNC;
        const TEST_ONLY       = abi::DRM_MODE_ATOMIC_TEST_ONLY;
        const NONBLOCK        = abi::DRM_MODE_ATOMIC_NONBLOCK;
        const ALLOW_MODESET   = abi::DRM_MODE_ATOMIC_ALLOW_MODESET;
    }

    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
    pub struct FbCmd2Flags: u32 {
        const INTERLACED = abi::DRM_MODE_FB_INTERLACED;
        const MODIFIERS  = abi::DRM_MODE_FB_MODIFIERS;
    }

    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
    pub struct SyncobjWaitFlags: u32 {
        const WAIT_ALL        = abi::DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL;
        const WAIT_FOR_SUBMIT = abi::DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT;
        const WAIT_AVAILABLE  = abi::DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE;
        const WAIT_DEADLINE   = abi::DRM_SYNCOBJ_WAIT_FLAGS_WAIT_DEADLINE;
    }

    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
    pub struct SyncobjHandleFlags: u32 {
        const EXPORT_SYNC_FILE = abi::DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_EXPORT_SYNC_FILE;
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ClientCap { UniversalPlanes, Atomic, CursorPlaneHotspot }

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DriverCap { CursorWidth, CursorHeight, TimelineSyncObj, AtomicAsyncPageFlip }

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ConnectorState { Connected, Disconnected, Unknown }

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PlaneType { Overlay = 0, Primary = 1, Cursor = 2 }

pub fn connector_type_name(connector_type: u32) -> &'static str {
    match connector_type {
        abi::DRM_MODE_CONNECTOR_VGA => "VGA",
        abi::DRM_MODE_CONNECTOR_DVII => "DVI-I",
        abi::DRM_MODE_CONNECTOR_DVID => "DVI-D",
        abi::DRM_MODE_CONNECTOR_DVIA => "DVI-A",
        abi::DRM_MODE_CONNECTOR_COMPOSITE => "Composite",
        abi::DRM_MODE_CONNECTOR_SVIDEO => "SVIDEO",
        abi::DRM_MODE_CONNECTOR_LVDS => "LVDS",
        abi::DRM_MODE_CONNECTOR_COMPONENT => "Component",
        abi::DRM_MODE_CONNECTOR_9PINDIN => "DIN",
        abi::DRM_MODE_CONNECTOR_DISPLAYPORT => "DP",
        abi::DRM_MODE_CONNECTOR_HDMIA => "HDMI-A",
        abi::DRM_MODE_CONNECTOR_HDMIB => "HDMI-B",
        abi::DRM_MODE_CONNECTOR_TV => "TV",
        abi::DRM_MODE_CONNECTOR_EDP => "eDP",
        abi::DRM_MODE_CONNECTOR_VIRTUAL => "Virtual",
        abi::DRM_MODE_CONNECTOR_DSI => "DSI",
        abi::DRM_MODE_CONNECTOR_DPI => "DPI",
        abi::DRM_MODE_CONNECTOR_WRITEBACK => "Writeback",
        abi::DRM_MODE_CONNECTOR_SPI => "SPI",
        abi::DRM_MODE_CONNECTOR_USB => "USB",
        _ => "Unknown",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DriverInfo {
    pub version_major: i32,
    pub version_minor: i32,
    pub version_patchlevel: i32,
    pub name: String,
    pub date: String,
    pub desc: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResourceHandles {
    pub crtcs: Vec<CrtcId>,
    pub connectors: Vec<ConnectorId>,
    pub encoders: Vec<EncoderId>,
    pub framebuffers: Vec<FbId>,
    pub min_width: u32,
    pub max_width: u32,
    pub min_height: u32,
    pub max_height: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectorInfo {
    pub id: ConnectorId,
    pub connector_type: u32,
    pub interface_id: u32,
    pub state: ConnectorState,
    pub size: Option<(u32, u32)>,
    pub current_encoder: Option<EncoderId>,
    pub encoders: Vec<EncoderId>,
    pub modes: Vec<Mode>,
}
impl ConnectorInfo {
    pub fn interface_name(&self) -> &'static str { connector_type_name(self.connector_type) }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct EncoderInfo {
    pub id: EncoderId,
    pub encoder_type: u32,
    pub crtc: Option<CrtcId>,
    pub possible_crtcs: u32,
    pub possible_clones: u32,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct CrtcInfo {
    pub id: CrtcId,
    pub fb: Option<FbId>,
    pub position: (u32, u32),
    pub gamma_size: u32,
    pub mode: Option<Mode>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaneInfo {
    pub id: PlaneId,
    pub crtc: Option<CrtcId>,
    pub fb: Option<FbId>,
    pub possible_crtcs: u32,
    pub formats: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnumValue {
    pub value: u64,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PropertyValueType {
    Range(u64, u64),
    SignedRange(i64, i64),
    Enum(Vec<EnumValue>),
    Bitmask(Vec<EnumValue>),
    Blob,
    Object(u32),
    Unknown(u32),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PropertyInfo {
    pub id: PropId,
    pub name: String,
    pub immutable: bool,
    pub atomic: bool,
    pub value_type: PropertyValueType,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FbParams {
    pub width: u32,
    pub height: u32,
    pub fourcc: DrmFourcc,
    pub handles: [Option<GemHandle>; 4],
    pub pitches: [u32; 4],
    pub offsets: [u32; 4],
    pub modifiers: Option<[u64; 4]>,
    pub flags: FbCmd2Flags,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct DumbBufferInfo {
    pub handle: GemHandle,
    pub pitch: u32,
    pub size: u64,
}

mod sealed { pub trait Sealed {} }
pub trait KmsBlobElement: sealed::Sealed + Copy {}
impl sealed::Sealed for ModeInfo {}
impl KmsBlobElement for ModeInfo {}
impl sealed::Sealed for ColorCtm {}
impl KmsBlobElement for ColorCtm {}
impl sealed::Sealed for ColorLut {}
impl KmsBlobElement for ColorLut {}
impl sealed::Sealed for ModeRect {}
impl KmsBlobElement for ModeRect {}
```

In `src/kms/atomic.rs`:
```rust
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct AtomicValue(pub u64);
// Impl From<u64>, From<i64> (v as u64), From<bool>, From<FbId>, From<CrtcId>, From<BlobId>,
// From<Option<FbId>>, From<Option<CrtcId>>, From<Option<BlobId>> (None -> 0).

#[derive(Clone, Debug, Default)]
pub struct AtomicReq { ... }
impl AtomicReq {
    pub fn new() -> Self;
    pub fn set(&mut self, obj: impl Into<KmsObject>, prop: PropId, value: impl Into<AtomicValue>);
    pub fn is_empty(&self) -> bool;
    pub fn objects(&self) -> &[u32];
    pub fn count_props_per_object(&self) -> &[u32];
    pub fn props(&self) -> &[u32];
    pub fn values(&self) -> &[u64];
}
```

In `src/kms/event.rs`:
```rust
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DrmEvent {
    FlipComplete {
        sequence: u32,
        tv_sec: u32,
        tv_usec: u32,
        crtc_id: Option<CrtcId>,
        user_data: u64,
    },
    Ignored {
        event_type: u32,
    },
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct EventParseError {
    pub event_type: u32,
    pub length: usize,
}
// Impl std::fmt::Display and std::error::Error for EventParseError.

pub fn parse_event(bytes: &[u8]) -> Result<Option<(DrmEvent, usize)>, EventParseError>;
```

### Steps
1. Create `src/kms/types.rs` with all contracts above.
   - For `Mode::name(&self) -> &CStr`: cast `self.0.name.as_ptr().cast::<u8>()` to `&[u8]` (len 32) and return `CStr::from_bytes_until_nul(bytes).unwrap_or(c"")`.
   - For `Mode::as_raw_bytes(&self) -> &[u8]`: return `unsafe { core::slice::from_raw_parts((&self.0 as *const ModeInfo).cast::<u8>(), core::mem::size_of::<ModeInfo>()) }`.
2. Create `src/kms/atomic.rs` implementing `AtomicValue` and `AtomicReq` with last-write-wins deduplication and flattened slices (`objects`, `count_props_per_object`, `props`, `values`).
3. Create `src/kms/event.rs` implementing `parse_event` via `core::ptr::read_unaligned`:
   - If `bytes.len() < size_of::<drm_event>()`: return `Ok(None)`.
   - Read `header: drm_event`; `len = header.length as usize`.
   - If `len < size_of::<drm_event>()`: return `Err(EventParseError { event_type: header.type_, length: len })`.
   - If `bytes.len() < len`: return `Ok(None)`.
   - If `header.type_ == DRM_EVENT_FLIP_COMPLETE`: if `len < size_of::<drm_event_vblank>()`, return `Err(EventParseError { event_type: header.type_, length: len })`; else read `drm_event_vblank` and return `Ok(Some((DrmEvent::FlipComplete { sequence, tv_sec, tv_usec, crtc_id: CrtcId::new(v.crtc_id), user_data: v.user_data }, len)))`.
   - Else: return `Ok(Some((DrmEvent::Ignored { event_type: header.type_ }, len)))`.
4. Update `src/kms/mod.rs` to export `pub mod atomic; pub mod event; pub mod types; pub use atomic::*; pub use event::*; pub use types::*;`.

### Tests
- `kms::types::tests::fourcc_round_trips_all_16_variants_and_rejects_unknown`
- `kms::types::tests::handle_ids_reject_zero_and_order_deterministically`
- `kms::types::tests::mode_from_raw_exposes_timing_flags_and_nul_safe_name`
- `kms::types::tests::connector_type_names_match_kernel_convention`
- `kms::atomic::tests::atomic_req_groups_by_object_and_deduplicates_last_write_wins`
- `kms::atomic::tests::atomic_value_encodes_signed_negative_and_optional_handles`
- `kms::event::tests::parse_event_handles_incomplete_flip_ignored_and_corrupt_headers`

### Done when
```sh
cargo test --bin tema -- kms:: && cargo fmt -- --check
```

**Commit:** `Add in-tree KMS core types, AtomicReq, and event parser`

---

## Phase 3: `KmsFd<'_>` KMS Discovery, Properties, Blobs, FB2/GEM, Atomic & Leases

**Goal:** Implement `KmsFd<'a>` in `src/kms/device.rs` covering all non-syncobj DRM/KMS ioctls with verbatim errno preservation and exact two-pass discovery retry loops.

**Edit:**
- `src/kms/device.rs` (new)
- `src/kms/mod.rs`

### Contracts

In `src/kms/device.rs`:
```rust
#[derive(Copy, Clone, Debug)]
pub struct KmsFd<'a>(BorrowedFd<'a>);

impl<'a> KmsFd<'a> {
    pub fn new<F: AsFd + ?Sized>(fd: &'a F) -> Self;
    pub fn as_raw_fd(self) -> RawFd;

    pub fn set_client_cap(self, cap: ClientCap, value: bool) -> io::Result<()>;
    pub fn get_driver_cap(self, cap: DriverCap) -> io::Result<u64>;
    pub fn get_driver(self) -> io::Result<DriverInfo>;

    pub fn resources(self) -> io::Result<ResourceHandles>;
    pub fn planes(self) -> io::Result<Vec<PlaneId>>;
    pub fn connector(self, id: ConnectorId, force_probe: bool) -> io::Result<ConnectorInfo>;
    pub fn encoder(self, id: EncoderId) -> io::Result<EncoderInfo>;
    pub fn crtc(self, id: CrtcId) -> io::Result<CrtcInfo>;
    pub fn plane(self, id: PlaneId) -> io::Result<PlaneInfo>;

    pub fn properties(self, obj: impl Into<KmsObject>) -> io::Result<Vec<(PropId, u64)>>;
    pub fn property(self, id: PropId) -> io::Result<PropertyInfo>;
    pub fn property_blob(self, id: BlobId) -> io::Result<Vec<u8>>;
    pub fn create_blob(self, data: &[u8]) -> io::Result<BlobId>;
    pub fn create_blob_typed<T: KmsBlobElement>(self, value: &T) -> io::Result<BlobId>;
    pub fn create_blob_slice<T: KmsBlobElement>(self, slice: &[T]) -> io::Result<BlobId>;
    pub fn destroy_blob(self, id: BlobId) -> io::Result<()>;

    pub fn add_framebuffer(self, params: &FbParams) -> io::Result<FbId>;
    pub fn destroy_framebuffer(self, id: FbId) -> io::Result<()>;
    pub fn prime_fd_to_handle(self, fd: BorrowedFd<'_>) -> io::Result<GemHandle>;
    pub fn prime_handle_to_fd(self, handle: GemHandle, flags: u32) -> io::Result<OwnedFd>;
    pub fn gem_close(self, handle: GemHandle) -> io::Result<()>;
    pub fn create_dumb(self, width: u32, height: u32, bpp: u32) -> io::Result<DumbBufferInfo>;
    pub fn map_dumb(self, handle: GemHandle) -> io::Result<u64>;
    pub fn destroy_dumb(self, handle: GemHandle) -> io::Result<()>;

    pub fn atomic_commit(self, req: &AtomicReq, flags: AtomicCommitFlags, user_data: u64) -> io::Result<()>;
    pub fn create_lease(self, objects: &[u32], flags: u32) -> io::Result<OwnedFd>;
}
```

### Steps
1. Implement `KmsFd<'a>` in `src/kms/device.rs`:
   - **Two-pass retry convention (max 8 attempts; on exhaustion return `io::Error::new(ErrorKind::Other, "drm ioctl buffer count kept growing")`):** always truncate filled `Vec`s to the kernel's returned count (in case the count shrank between passes) and filter out `0` IDs via `filter_map(Id::new)`.
   - `get_driver`: two-pass `drm_ioctl_version` — pass 1 with `name/date/desc = null_mut()` and `*_len = 0`; pass 2 allocates `Vec<u8>` of returned lengths (keeping `null_mut()` when a length is 0), truncates each to returned length, trims trailing NUL bytes, and converts via `String::from_utf8_lossy`.
   - `connector(id, force_probe)`:
     - Pass 1: `props_ptr = 0`, `prop_values_ptr = 0`, `count_props = 0` (we do NOT query connector properties here and NEVER retry on `count_props`). If `force_probe`, pass `modes_ptr = 0, count_modes = 0`; else pass a 1-element dummy `drm_mode_modeinfo` with `count_modes = 1` so the kernel skips EDID re-probe.
     - If `count_modes == 0 && count_encoders == 0`: skip pass 2 and return immediately.
     - Pass 2+: allocate `modes` (keeping a 1-element dummy buffer whenever `count_modes == 0` so pass 2 never triggers an unintended or redundant EDID probe!) and `encoders`; keep `props_ptr = 0, prop_values_ptr = 0, count_props = 0`. Retry up to 8 times only if `arg.count_modes > modes.len()` or `arg.count_encoders > encoders.len()`. Truncate both to returned counts.
     - Decode `ConnectorInfo::size`: `if arg.mm_width == 0 && arg.mm_height == 0 { None } else { Some((arg.mm_width, arg.mm_height)) }`.
     - Decode `ConnectorInfo::state`: `1 => Connected`, `2 => Disconnected`, `_ => Unknown`.
   - `crtc(id)`: `mode = if arg.mode_valid != 0 { Some(Mode::from_raw(arg.mode)) } else { None }`.
   - Helper `fn c_char_array_to_string(buf: &[libc::c_char]) -> String`: reinterpret bytes as `u8`, slice up to the first `0` byte (or the full slice if no NUL is present), and decode via `String::from_utf8_lossy(...).into_owned()`.
   - `property(id)`: two-pass `drm_ioctl_mode_get_property`. Compute `let wants_enums = (arg.flags & (DRM_MODE_PROP_ENUM | DRM_MODE_PROP_BITMASK)) != 0;`. Only allocate `Vec<drm_mode_property_enum>` when `wants_enums` is true (leaving `enum_blob_ptr = 0, count_enum_blobs = 0` for `BLOB` and all other types), and **NEVER retry** on `arg.count_enum_blobs > enums.len()` when `!wants_enums` (only retry on `arg.count_values > values.len() || (wants_enums && arg.count_enum_blobs > enums.len())`). Decode via helper `fn decode_property_value_type(flags: u32, values: &[u64], enums: Vec<EnumValue>) -> PropertyValueType`:
     ```rust
     match flags & (DRM_MODE_PROP_LEGACY_TYPE | DRM_MODE_PROP_EXTENDED_TYPE) {
         DRM_MODE_PROP_RANGE => match (values.first(), values.get(1)) {
             (Some(&min), Some(&max)) => PropertyValueType::Range(min, max),
             _ => PropertyValueType::Unknown(flags),
         },
         DRM_MODE_PROP_SIGNED_RANGE => match (values.first(), values.get(1)) {
             (Some(&min), Some(&max)) => PropertyValueType::SignedRange(min as i64, max as i64),
             _ => PropertyValueType::Unknown(flags),
         },
         DRM_MODE_PROP_ENUM => PropertyValueType::Enum(enums),
         DRM_MODE_PROP_BITMASK => PropertyValueType::Bitmask(enums),
         DRM_MODE_PROP_BLOB => PropertyValueType::Blob,
         DRM_MODE_PROP_OBJECT => match values.first() {
             Some(&obj_type) => PropertyValueType::Object(obj_type as u32),
             None => PropertyValueType::Unknown(flags),
         },
         _ => PropertyValueType::Unknown(flags),
     }
     ```
   - `property_blob(id)`: pass 1 queries `length`; if `length == 0`, return `Ok(Vec::new())`; else allocate `vec![0u8; length as usize]` and run pass 2, truncating to returned `length`.
   - `create_blob(data)`: validate `let length = u32::try_from(data.len()).map_err(|_| io::Error::new(ErrorKind::InvalidInput, "blob too large"))?;`; pass `if data.is_empty() { 0 } else { data.as_ptr() as u64 }`; validate `BlobId::new(arg.blob_id).ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "zero blob id"))`.
   - `create_blob_typed` & `create_blob_slice`: slice raw bytes via `core::slice::from_raw_parts` and delegate to `create_blob`.
   - `add_framebuffer(params)`: validate non-zero `FbId::new(cmd.fb_id)` (else `InvalidData`); set `flags = params.flags.bits() | if params.modifiers.is_some() { FbCmd2Flags::MODIFIERS.bits() } else { 0 }`.
   - `prime_handle_to_fd`: validate `arg.fd >= 0` (else `InvalidData`) before `unsafe { OwnedFd::from_raw_fd(arg.fd) }`.
   - `prime_fd_to_handle` & `create_dumb`: validate non-zero `GemHandle::new(arg.handle)` (else `ErrorKind::InvalidData`).
   - `create_lease(objects, flags)`: validate `let object_count = u32::try_from(objects.len())` (`InvalidInput`), pass `if objects.is_empty() { 0 } else { objects.as_ptr() as u64 }`, and validate `let fd = i32::try_from(arg.fd).ok().filter(|&fd| fd >= 0)` (`InvalidData`) before `OwnedFd::from_raw_fd`.
   - `atomic_commit(req, flags, user_data)`: validate `u32::try_from(req.objects().len())` (`InvalidInput`), pass `0` for pointers when empty, and call `drm_ioctl_mode_atomic` verbatim (no `EINTR` retry).
2. Update `src/kms/mod.rs` to add `pub mod device; pub use device::KmsFd;`.
3. Add pure unit tests in `src/kms/device.rs`.

### Tests
- `kms::device::tests::decode_property_value_type_handles_all_drm_prop_kinds`
- `kms::device::tests::fb_params_builds_fb_cmd2_with_and_without_modifiers`
- `kms::device::tests::c_char_array_to_string_handles_nul_and_full_buffers`

### Done when
```sh
cargo test --bin tema -- kms:: && cargo fmt -- --check
```

**Commit:** `Add KmsFd KMS discovery, property, blob, FB2, GEM, atomic, and lease ioctls`

---

## Phase 4: `KmsFd<'_>` Syncobj Ioctls

**Goal:** Implement all 9 DRM syncobj ioctl methods on `KmsFd<'a>` in `src/kms/syncobj.rs`, with mismatch guard tests and a live render-node round-trip smoke test.

**Edit:**
- `src/kms/syncobj.rs` (new)
- `src/kms/mod.rs`

### Contracts

In `src/kms/syncobj.rs`:
```rust
impl<'a> KmsFd<'a> {
    pub fn create_syncobj(self, signaled: bool) -> io::Result<SyncobjId>;
    pub fn destroy_syncobj(self, id: SyncobjId) -> io::Result<()>;
    /// Import a syncobj FD (`flags = 0`), allocating a new `SyncobjId`.
    pub fn fd_to_syncobj(self, fd: BorrowedFd<'_>) -> io::Result<SyncobjId>;
    /// Import a `sync_file` FD (`DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_IMPORT_SYNC_FILE`)
    /// into an existing `SyncobjId`.
    pub fn syncobj_import_sync_file(self, id: SyncobjId, fd: BorrowedFd<'_>) -> io::Result<()>;
    /// Export a `SyncobjId` to an FD (`SyncobjHandleFlags::empty()` for syncobj FD,
    /// `SyncobjHandleFlags::EXPORT_SYNC_FILE` for a `sync_file` FD).
    pub fn syncobj_to_fd(self, id: SyncobjId, flags: SyncobjHandleFlags) -> io::Result<OwnedFd>;
    pub fn syncobj_timeline_signal(self, handles: &[SyncobjId], points: &[u64]) -> io::Result<()>;
    /// Wait on timeline syncobjs. Preserves `ETIME` (timeout) and `EINTR` verbatim.
    /// Returns the `first_signaled` index on success.
    pub fn syncobj_timeline_wait(
        self,
        handles: &[SyncobjId],
        points: &[u64],
        timeout_nsec: i64,
        flags: SyncobjWaitFlags,
    ) -> io::Result<u32>;
    pub fn syncobj_timeline_transfer(
        self,
        dst: SyncobjId,
        dst_point: u64,
        src: SyncobjId,
        src_point: u64,
        flags: u32,
    ) -> io::Result<()>;
    pub fn syncobj_eventfd(
        self,
        id: SyncobjId,
        point: u64,
        eventfd: BorrowedFd<'_>,
        flags: u32,
    ) -> io::Result<()>;
}
```

### Steps
1. Create `src/kms/syncobj.rs` implementing all 9 methods on `KmsFd<'a>`:
   - `create_syncobj(signaled)`: `drm_syncobj_create { handle: 0, flags: if signaled { DRM_SYNCOBJ_CREATE_SIGNALED } else { 0 } }` → validate `SyncobjId::new(arg.handle)` (`InvalidData`).
   - `destroy_syncobj(id)`: `drm_syncobj_destroy { handle: id.raw(), pad: 0 }`.
   - `syncobj_timeline_signal` & `syncobj_timeline_wait`: validate `handles.len() == points.len()` and `let count_handles = u32::try_from(handles.len())` (returning `ErrorKind::InvalidInput` on mismatch/overflow); because `SyncobjId` is `#[repr(transparent)]` over `NonZeroU32`, pass `if handles.is_empty() { 0 } else { handles.as_ptr() as u64 }` and `if points.is_empty() { 0 } else { points.as_ptr() as u64 }` directly (zero allocation), preserving `ETIME` and `EINTR` verbatim.
   - `fd_to_syncobj`: `drm_syncobj_handle { handle: 0, flags: 0, fd: fd.as_raw_fd(), pad: 0, point: 0 }` → validate `SyncobjId::new(arg.handle)` (`InvalidData`).
   - `syncobj_import_sync_file`: `drm_syncobj_handle { handle: id.raw(), flags: DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_IMPORT_SYNC_FILE, fd: fd.as_raw_fd(), pad: 0, point: 0 }`.
   - `syncobj_to_fd`: `drm_syncobj_handle { handle: id.raw(), flags: flags.bits(), fd: -1, pad: 0, point: 0 }` → validate `arg.fd >= 0` (`InvalidData`) before `OwnedFd::from_raw_fd`.
   - `syncobj_timeline_transfer`: explicitly construct `drm_syncobj_transfer { src_handle: src.raw(), dst_handle: dst.raw(), src_point, dst_point, flags, pad: 0 }` (noting parameter order `(dst, dst_point, src, src_point, flags)`).
   - `syncobj_eventfd`: `drm_syncobj_eventfd { handle: id.raw(), flags, point, fd: eventfd.as_raw_fd(), pad: 0 }`.
2. Add `mod syncobj;` in `src/kms/mod.rs`.
3. Add unit tests in `src/kms/syncobj.rs`:
   - `timeline_ops_reject_mismatched_handle_and_point_lengths`: uses `std::io::stdin()` as a valid dummy `AsFd` (never `BorrowedFd::borrow_raw(-1)`, which is UB) and verifies `syncobj_timeline_signal` and `syncobj_timeline_wait` return `ErrorKind::InvalidInput` without calling the kernel when lengths differ.
   - `render_node_syncobj_timeline_signal_wait_transfer_and_eventfd_round_trip`: opens `/dev/dri/renderD128` with `OpenOptions::new().read(true).write(true).open("/dev/dri/renderD128")` (returns early if absent/unreadable), creates two timeline syncobjs (`src`, `dst`), checks `syncobj_timeline_wait(&[src], &[1], 0, SyncobjWaitFlags::WAIT_FOR_SUBMIT)` returns `ETIME` when unsignaled (`WAIT_FOR_SUBMIT` is required so the kernel returns `ETIME` instead of `EINVAL` on a syncobj with no submitted fence), calls `syncobj_timeline_signal(&[src], &[1])`, checks `syncobj_timeline_wait(&[src], &[1], 0, SyncobjWaitFlags::empty())` returns `Ok(0)`, calls `syncobj_timeline_transfer(dst, 2, src, 1, 0)` and verifies `dst` is signaled at point `2`, tests `syncobj_to_fd(EXPORT_SYNC_FILE)` + `syncobj_import_sync_file` + `syncobj_to_fd(empty)` + `fd_to_syncobj`, tests `syncobj_eventfd` by creating an `eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK)`, registering it on signaled `(dst, 2)`, and reading the 8-byte counter (`>= 1`), and destroys all syncobjs cleanly.

### Tests
- `kms::syncobj::tests::timeline_ops_reject_mismatched_handle_and_point_lengths`
- `kms::syncobj::tests::render_node_syncobj_timeline_signal_wait_transfer_and_eventfd_round_trip`

### Done when
```sh
cargo test --bin tema -- kms:: && cargo fmt -- --check
```

**Commit:** `Add KmsFd syncobj timeline and eventfd ioctls`
