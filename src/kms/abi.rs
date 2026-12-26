#![allow(dead_code)]
#![allow(non_camel_case_types)]

use core::ffi::{c_char, c_int};

pub const DRM_IOCTL_BASE: u8 = b'd';
pub const DRM_DISPLAY_MODE_LEN: usize = 32;
pub const DRM_PROP_NAME_LEN: usize = 32;

// Client capabilities (DRM_IOCTL_SET_CLIENT_CAP)
pub const DRM_CLIENT_CAP_UNIVERSAL_PLANES: u64 = 2;
pub const DRM_CLIENT_CAP_ATOMIC: u64 = 3;
pub const DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT: u64 = 6;
pub const DRM_CLIENT_CAP_PLANE_COLOR_PIPELINE: u64 = 7;

// Driver capabilities (DRM_IOCTL_GET_CAP)
pub const DRM_CAP_CURSOR_WIDTH: u64 = 8;
pub const DRM_CAP_CURSOR_HEIGHT: u64 = 9;
pub const DRM_CAP_SYNCOBJ_TIMELINE: u64 = 20;
pub const DRM_CAP_ATOMIC_ASYNC_PAGE_FLIP: u64 = 21;

// KMS object types
pub const DRM_MODE_OBJECT_CRTC: u32 = 0xcccc_cccc;
pub const DRM_MODE_OBJECT_CONNECTOR: u32 = 0xc0c0_c0c0;
pub const DRM_MODE_OBJECT_PLANE: u32 = 0xeeee_eeee;
pub const DRM_MODE_OBJECT_COLOROP: u32 = 0xfafa_fafa;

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

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_get_cap {
    pub capability: u64,
    pub value: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_set_client_cap {
    pub capability: u64,
    pub value: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_gem_close {
    pub handle: u32,
    pub pad: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_prime_handle {
    pub handle: u32,
    pub flags: u32,
    pub fd: i32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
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

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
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

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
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

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_get_encoder {
    pub encoder_id: u32,
    pub encoder_type: u32,
    pub crtc_id: u32,
    pub possible_crtcs: u32,
    pub possible_clones: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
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

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_get_property {
    pub values_ptr: u64,
    pub enum_blob_ptr: u64,
    pub prop_id: u32,
    pub flags: u32,
    pub name: [c_char; DRM_PROP_NAME_LEN],
    pub count_values: u32,
    pub count_enum_blobs: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_property_enum {
    pub value: u64,
    pub name: [c_char; DRM_PROP_NAME_LEN],
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_get_blob {
    pub blob_id: u32,
    pub length: u32,
    pub data: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_create_blob {
    pub data: u64,
    pub length: u32,
    pub blob_id: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_destroy_blob {
    pub blob_id: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_obj_get_properties {
    pub props_ptr: u64,
    pub prop_values_ptr: u64,
    pub count_props: u32,
    pub obj_id: u32,
    pub obj_type: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_get_plane_res {
    pub plane_id_ptr: u64,
    pub count_planes: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_get_plane {
    pub plane_id: u32,
    pub crtc_id: u32,
    pub fb_id: u32,
    pub possible_crtcs: u32,
    pub gamma_size: u32,
    pub count_format_types: u32,
    pub format_type_ptr: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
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

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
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

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_create_lease {
    pub object_ids: u64,
    pub object_count: u32,
    pub flags: u32,
    pub lessee_id: u32,
    pub fd: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_revoke_lease {
    pub lessee_id: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_create_dumb {
    pub height: u32,
    pub width: u32,
    pub bpp: u32,
    pub flags: u32,
    pub handle: u32,
    pub pitch: u32,
    pub size: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_map_dumb {
    pub handle: u32,
    pub pad: u32,
    pub offset: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_mode_destroy_dumb {
    pub handle: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_syncobj_create {
    pub handle: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_syncobj_destroy {
    pub handle: u32,
    pub pad: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_syncobj_handle {
    pub handle: u32,
    pub flags: u32,
    pub fd: i32,
    pub pad: u32,
    pub point: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_syncobj_timeline_array {
    pub handles: u64,
    pub points: u64,
    pub count_handles: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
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

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_syncobj_transfer {
    pub src_handle: u32,
    pub dst_handle: u32,
    pub src_point: u64,
    pub dst_point: u64,
    pub flags: u32,
    pub pad: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct drm_syncobj_eventfd {
    pub handle: u32,
    pub flags: u32,
    pub point: u64,
    pub fd: i32,
    pub pad: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct drm_color_ctm {
    pub matrix: [u64; 9],
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct drm_color_lut {
    pub red: u16,
    pub green: u16,
    pub blue: u16,
    pub reserved: u16,
}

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

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct drm_mode_rect {
    pub x1: i32,
    pub y1: i32,
    pub x2: i32,
    pub y2: i32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct drm_format_modifier_blob {
    pub version: u32,
    pub flags: u32,
    pub count_formats: u32,
    pub formats_offset: u32,
    pub count_modifiers: u32,
    pub modifiers_offset: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct drm_format_modifier {
    pub formats: u64,
    pub offset: u32,
    pub pad: u32,
    pub modifier: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct drm_event {
    pub type_: u32,
    pub length: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct drm_event_vblank {
    pub base: drm_event,
    pub user_data: u64,
    pub tv_sec: u32,
    pub tv_usec: u32,
    pub sequence: u32,
    pub crtc_id: u32,
}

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
nix::ioctl_readwrite!(
    drm_ioctl_mode_get_plane_resources,
    DRM_IOCTL_BASE,
    0xb5,
    drm_mode_get_plane_res
);
nix::ioctl_readwrite!(drm_ioctl_mode_get_plane, DRM_IOCTL_BASE, 0xb6, drm_mode_get_plane);
nix::ioctl_readwrite!(drm_ioctl_mode_add_fb2, DRM_IOCTL_BASE, 0xb8, drm_mode_fb_cmd2);
nix::ioctl_readwrite!(
    drm_ioctl_mode_obj_get_properties,
    DRM_IOCTL_BASE,
    0xb9,
    drm_mode_obj_get_properties
);
nix::ioctl_readwrite!(drm_ioctl_mode_atomic, DRM_IOCTL_BASE, 0xbc, drm_mode_atomic);
nix::ioctl_readwrite!(drm_ioctl_mode_create_prop_blob, DRM_IOCTL_BASE, 0xbd, drm_mode_create_blob);
nix::ioctl_readwrite!(
    drm_ioctl_mode_destroy_prop_blob,
    DRM_IOCTL_BASE,
    0xbe,
    drm_mode_destroy_blob
);
nix::ioctl_readwrite!(drm_ioctl_syncobj_create, DRM_IOCTL_BASE, 0xbf, drm_syncobj_create);
nix::ioctl_readwrite!(drm_ioctl_syncobj_destroy, DRM_IOCTL_BASE, 0xc0, drm_syncobj_destroy);
nix::ioctl_readwrite!(drm_ioctl_syncobj_handle_to_fd, DRM_IOCTL_BASE, 0xc1, drm_syncobj_handle);
nix::ioctl_readwrite!(drm_ioctl_syncobj_fd_to_handle, DRM_IOCTL_BASE, 0xc2, drm_syncobj_handle);
nix::ioctl_readwrite!(drm_ioctl_mode_create_lease, DRM_IOCTL_BASE, 0xc6, drm_mode_create_lease);
nix::ioctl_readwrite!(drm_ioctl_mode_revoke_lease, DRM_IOCTL_BASE, 0xc9, drm_mode_revoke_lease);
nix::ioctl_readwrite!(
    drm_ioctl_syncobj_timeline_wait,
    DRM_IOCTL_BASE,
    0xca,
    drm_syncobj_timeline_wait
);
nix::ioctl_readwrite!(drm_ioctl_syncobj_transfer, DRM_IOCTL_BASE, 0xcc, drm_syncobj_transfer);
nix::ioctl_readwrite!(
    drm_ioctl_syncobj_timeline_signal,
    DRM_IOCTL_BASE,
    0xcd,
    drm_syncobj_timeline_array
);
nix::ioctl_readwrite!(drm_ioctl_syncobj_eventfd, DRM_IOCTL_BASE, 0xcf, drm_syncobj_eventfd);

pub(crate) fn ioctl_result(res: nix::Result<libc::c_int>) -> std::io::Result<()> {
    res.map(|_| ())
        .map_err(|errno| std::io::Error::from_raw_os_error(errno as i32))
}

#[cfg(test)]
mod tests {
    use core::mem::{align_of, offset_of, size_of};

    use super::*;

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn uapi_struct_sizes_and_alignments_match_linux_x86_64() {
        assert_eq!((size_of::<drm_version>(), align_of::<drm_version>()), (64, 8));
        assert_eq!((size_of::<drm_get_cap>(), align_of::<drm_get_cap>()), (16, 8));
        assert_eq!((size_of::<drm_set_client_cap>(), align_of::<drm_set_client_cap>()), (16, 8));
        assert_eq!((size_of::<drm_gem_close>(), align_of::<drm_gem_close>()), (8, 4));
        assert_eq!((size_of::<drm_prime_handle>(), align_of::<drm_prime_handle>()), (12, 4));
        assert_eq!((size_of::<drm_mode_card_res>(), align_of::<drm_mode_card_res>()), (64, 8));
        assert_eq!((size_of::<drm_mode_modeinfo>(), align_of::<drm_mode_modeinfo>()), (68, 4));
        assert_eq!((size_of::<drm_mode_crtc>(), align_of::<drm_mode_crtc>()), (104, 8));
        assert_eq!(
            (size_of::<drm_mode_get_encoder>(), align_of::<drm_mode_get_encoder>()),
            (20, 4)
        );
        assert_eq!(
            (size_of::<drm_mode_get_connector>(), align_of::<drm_mode_get_connector>()),
            (80, 8)
        );
        assert_eq!(
            (size_of::<drm_mode_get_property>(), align_of::<drm_mode_get_property>()),
            (64, 8)
        );
        assert_eq!(
            (size_of::<drm_mode_property_enum>(), align_of::<drm_mode_property_enum>()),
            (40, 8)
        );
        assert_eq!((size_of::<drm_mode_get_blob>(), align_of::<drm_mode_get_blob>()), (16, 8));
        assert_eq!(
            (size_of::<drm_mode_create_blob>(), align_of::<drm_mode_create_blob>()),
            (16, 8)
        );
        assert_eq!(
            (size_of::<drm_mode_destroy_blob>(), align_of::<drm_mode_destroy_blob>()),
            (4, 4)
        );
        assert_eq!(
            (size_of::<drm_mode_obj_get_properties>(), align_of::<drm_mode_obj_get_properties>()),
            (32, 8)
        );
        assert_eq!(
            (size_of::<drm_mode_get_plane_res>(), align_of::<drm_mode_get_plane_res>()),
            (16, 8)
        );
        assert_eq!((size_of::<drm_mode_get_plane>(), align_of::<drm_mode_get_plane>()), (32, 8));
        assert_eq!((size_of::<drm_mode_fb_cmd2>(), align_of::<drm_mode_fb_cmd2>()), (104, 8));
        assert_eq!((size_of::<drm_mode_atomic>(), align_of::<drm_mode_atomic>()), (56, 8));
        assert_eq!(
            (size_of::<drm_mode_create_lease>(), align_of::<drm_mode_create_lease>()),
            (24, 8)
        );
        assert_eq!(
            (size_of::<drm_mode_revoke_lease>(), align_of::<drm_mode_revoke_lease>()),
            (4, 4)
        );
        assert_eq!(
            (size_of::<drm_mode_create_dumb>(), align_of::<drm_mode_create_dumb>()),
            (32, 8)
        );
        assert_eq!((size_of::<drm_mode_map_dumb>(), align_of::<drm_mode_map_dumb>()), (16, 8));
        assert_eq!(
            (size_of::<drm_mode_destroy_dumb>(), align_of::<drm_mode_destroy_dumb>()),
            (4, 4)
        );
        assert_eq!((size_of::<drm_syncobj_create>(), align_of::<drm_syncobj_create>()), (8, 4));
        assert_eq!((size_of::<drm_syncobj_destroy>(), align_of::<drm_syncobj_destroy>()), (8, 4));
        assert_eq!((size_of::<drm_syncobj_handle>(), align_of::<drm_syncobj_handle>()), (24, 8));
        assert_eq!(
            (size_of::<drm_syncobj_timeline_array>(), align_of::<drm_syncobj_timeline_array>()),
            (24, 8)
        );
        assert_eq!(
            (size_of::<drm_syncobj_timeline_wait>(), align_of::<drm_syncobj_timeline_wait>()),
            (48, 8)
        );
        assert_eq!(
            (size_of::<drm_syncobj_transfer>(), align_of::<drm_syncobj_transfer>()),
            (32, 8)
        );
        assert_eq!((size_of::<drm_syncobj_eventfd>(), align_of::<drm_syncobj_eventfd>()), (24, 8));
        assert_eq!((size_of::<drm_color_ctm>(), align_of::<drm_color_ctm>()), (72, 8));
        assert_eq!((size_of::<drm_color_lut>(), align_of::<drm_color_lut>()), (8, 2));
        assert_eq!((size_of::<drm_color_ctm_3x4>(), align_of::<drm_color_ctm_3x4>()), (96, 8));
        assert_eq!((size_of::<drm_color_lut32>(), align_of::<drm_color_lut32>()), (16, 4));
        assert_eq!((size_of::<drm_mode_rect>(), align_of::<drm_mode_rect>()), (16, 4));
        assert_eq!(
            (size_of::<drm_format_modifier_blob>(), align_of::<drm_format_modifier_blob>()),
            (24, 4)
        );
        assert_eq!((size_of::<drm_format_modifier>(), align_of::<drm_format_modifier>()), (24, 8));
        assert_eq!((size_of::<drm_event>(), align_of::<drm_event>()), (8, 4));
        assert_eq!((size_of::<drm_event_vblank>(), align_of::<drm_event_vblank>()), (32, 8));
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn uapi_padded_field_offsets_match_linux_x86_64() {
        assert_eq!(offset_of!(drm_version, name_len), 16);
        assert_eq!(offset_of!(drm_mode_fb_cmd2, modifier), 72);
        assert_eq!(offset_of!(drm_syncobj_handle, point), 16);
        assert_eq!(offset_of!(drm_syncobj_timeline_wait, deadline_nsec), 40);
        assert_eq!(offset_of!(drm_event_vblank, user_data), 8);
        assert_eq!(offset_of!(drm_format_modifier, modifier), 16);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn ioctl_request_codes_match_linux_x86_64() {
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0x00, size_of::<drm_version>()) as u32,
            0xc040_6400
        );
        assert_eq!(
            nix::request_code_write!(DRM_IOCTL_BASE, 0x09, size_of::<drm_gem_close>()) as u32,
            0x4008_6409
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0x0c, size_of::<drm_get_cap>()) as u32,
            0xc010_640c
        );
        assert_eq!(
            nix::request_code_write!(DRM_IOCTL_BASE, 0x0d, size_of::<drm_set_client_cap>()) as u32,
            0x4010_640d
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0x2d, size_of::<drm_prime_handle>())
                as u32,
            0xc00c_642d
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0x2e, size_of::<drm_prime_handle>())
                as u32,
            0xc00c_642e
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xa0, size_of::<drm_mode_card_res>())
                as u32,
            0xc040_64a0
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xa1, size_of::<drm_mode_crtc>()) as u32,
            0xc068_64a1
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xa6, size_of::<drm_mode_get_encoder>())
                as u32,
            0xc014_64a6
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xa7, size_of::<drm_mode_get_connector>())
                as u32,
            0xc050_64a7
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xaa, size_of::<drm_mode_get_property>())
                as u32,
            0xc040_64aa
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xac, size_of::<drm_mode_get_blob>())
                as u32,
            0xc010_64ac
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xaf, size_of::<u32>()) as u32,
            0xc004_64af
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xb2, size_of::<drm_mode_create_dumb>())
                as u32,
            0xc020_64b2
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xb3, size_of::<drm_mode_map_dumb>())
                as u32,
            0xc010_64b3
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xb4, size_of::<drm_mode_destroy_dumb>())
                as u32,
            0xc004_64b4
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xb5, size_of::<drm_mode_get_plane_res>())
                as u32,
            0xc010_64b5
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xb6, size_of::<drm_mode_get_plane>())
                as u32,
            0xc020_64b6
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xb8, size_of::<drm_mode_fb_cmd2>())
                as u32,
            0xc068_64b8
        );
        assert_eq!(
            nix::request_code_readwrite!(
                DRM_IOCTL_BASE,
                0xb9,
                size_of::<drm_mode_obj_get_properties>()
            ) as u32,
            0xc020_64b9
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xbc, size_of::<drm_mode_atomic>()) as u32,
            0xc038_64bc
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xbd, size_of::<drm_mode_create_blob>())
                as u32,
            0xc010_64bd
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xbe, size_of::<drm_mode_destroy_blob>())
                as u32,
            0xc004_64be
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xbf, size_of::<drm_syncobj_create>())
                as u32,
            0xc008_64bf
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xc0, size_of::<drm_syncobj_destroy>())
                as u32,
            0xc008_64c0
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xc1, size_of::<drm_syncobj_handle>())
                as u32,
            0xc018_64c1
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xc2, size_of::<drm_syncobj_handle>())
                as u32,
            0xc018_64c2
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xc6, size_of::<drm_mode_create_lease>())
                as u32,
            0xc018_64c6
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xc9, size_of::<drm_mode_revoke_lease>())
                as u32,
            0xc004_64c9
        );
        assert_eq!(
            nix::request_code_readwrite!(
                DRM_IOCTL_BASE,
                0xca,
                size_of::<drm_syncobj_timeline_wait>()
            ) as u32,
            0xc030_64ca
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xcc, size_of::<drm_syncobj_transfer>())
                as u32,
            0xc020_64cc
        );
        assert_eq!(
            nix::request_code_readwrite!(
                DRM_IOCTL_BASE,
                0xcd,
                size_of::<drm_syncobj_timeline_array>()
            ) as u32,
            0xc018_64cd
        );
        assert_eq!(
            nix::request_code_readwrite!(DRM_IOCTL_BASE, 0xcf, size_of::<drm_syncobj_eventfd>())
                as u32,
            0xc018_64cf
        );
    }
}
