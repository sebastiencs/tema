use std::{
    ffi::CStr,
    mem::size_of,
    ptr::{self, NonNull},
    sync::OnceLock,
};

use crate::wayland::proto::{
    DRM_FORMAT_ARGB2101010, DRM_FORMAT_ARGB8888, DRM_FORMAT_XRGB2101010, DRM_FORMAT_XRGB8888,
};

pub type VaStatus = libc::c_int;
pub type VaDisplay = *mut libc::c_void;
pub type VaGenericId = u32;
pub type VaConfigId = VaGenericId;
pub type VaContextId = VaGenericId;
pub type VaSurfaceId = VaGenericId;
pub type VaBufferId = VaGenericId;
pub type VaImageId = VaGenericId;
pub type VaProfile = libc::c_int;
pub type VaEntrypoint = libc::c_int;

pub const VA_STATUS_SUCCESS: VaStatus = 0;
pub const VA_INVALID_ID: VaGenericId = 0xffff_ffff;
pub const VA_INVALID_SURFACE: VaSurfaceId = 0xffff_ffff;

pub const VA_PROFILE_NONE: VaProfile = -1;
pub const VA_PROFILE_H264_MAIN: VaProfile = 6;
pub const VA_PROFILE_H264_HIGH: VaProfile = 7;
pub const VA_PROFILE_H264_CONSTRAINED_BASELINE: VaProfile = 13;

pub const VA_ENTRYPOINT_ENC_SLICE: VaEntrypoint = 6;
pub const VA_ENTRYPOINT_ENC_SLICE_LP: VaEntrypoint = 8;
pub const VA_ENTRYPOINT_VIDEO_PROC: VaEntrypoint = 10;

pub const VA_CONFIG_ATTRIB_RT_FORMAT: libc::c_int = 0;
pub const VA_CONFIG_ATTRIB_RATE_CONTROL: libc::c_int = 5;
pub const VA_CONFIG_ATTRIB_ENC_PACKED_HEADERS: libc::c_int = 10;
pub const VA_CONFIG_ATTRIB_ENC_MAX_REF_FRAMES: libc::c_int = 13;
pub const VA_ATTRIB_NOT_SUPPORTED: u32 = 0x8000_0000;

pub const VA_RC_NONE: u32 = 0x0000_0001;
pub const VA_RC_CBR: u32 = 0x0000_0002;
pub const VA_RC_VBR: u32 = 0x0000_0004;
pub const VA_RC_CQP: u32 = 0x0000_0010;
pub const VA_RC_ICQ: u32 = 0x0000_0040;

pub const VA_ENC_PACKED_HEADER_NONE: u32 = 0x0000_0000;
pub const VA_ENC_PACKED_HEADER_SEQUENCE: u32 = 0x0000_0001;
pub const VA_ENC_PACKED_HEADER_PICTURE: u32 = 0x0000_0002;
pub const VA_ENC_PACKED_HEADER_SLICE: u32 = 0x0000_0004;
pub const VA_ENC_PACKED_HEADER_RAW_DATA: u32 = 0x0000_0010;

pub const VA_ENC_PACKED_HEADER_PARAM_SEQUENCE: u32 = 1;
pub const VA_ENC_PACKED_HEADER_PARAM_PICTURE: u32 = 2;
pub const VA_ENC_PACKED_HEADER_PARAM_SLICE: u32 = 3;

pub const VA_BUFFER_TYPE_ENC_CODED: libc::c_int = 21;
pub const VA_BUFFER_TYPE_ENC_SEQUENCE_PARAM: libc::c_int = 22;
pub const VA_BUFFER_TYPE_ENC_PICTURE_PARAM: libc::c_int = 23;
pub const VA_BUFFER_TYPE_ENC_SLICE_PARAM: libc::c_int = 24;
pub const VA_BUFFER_TYPE_ENC_PACKED_HEADER_PARAM: libc::c_int = 25;
pub const VA_BUFFER_TYPE_ENC_PACKED_HEADER_DATA: libc::c_int = 26;
pub const VA_BUFFER_TYPE_ENC_MISC_PARAM: libc::c_int = 27;

pub const VA_ENC_MISC_PARAM_TYPE_FRAME_RATE: libc::c_int = 0;
pub const VA_ENC_MISC_PARAM_TYPE_RATE_CONTROL: libc::c_int = 1;
pub const VA_ENC_MISC_PARAM_TYPE_HRD: libc::c_int = 5;

pub const VA_PICTURE_H264_INVALID: u32 = 0x0000_0001;
pub const VA_PICTURE_H264_SHORT_TERM_REFERENCE: u32 = 0x0000_0008;

pub const VA_CODED_BUF_STATUS_BAD_BITSTREAM: u32 = 0x0000_8000;

pub const VA_RT_FORMAT_YUV420: u32 = 0x0000_0001;
pub const VA_RT_FORMAT_RGB32: u32 = 0x0002_0000;
pub const VA_RT_FORMAT_RGB32_10: u32 = 0x0020_0000;

pub const VA_FOURCC_NV12: u32 = 0x3231_564E; // 'NV12'
pub const VA_FOURCC_BGRX: u32 = 0x5852_4742; // 'BGRX' (matches DRM_FORMAT_XRGB8888)
pub const VA_FOURCC_BGRA: u32 = 0x4152_4742; // 'BGRA' (matches DRM_FORMAT_ARGB8888)
pub const VA_FOURCC_X2R10G10B10: u32 = 0x3033_5258; // 'XR30' (matches DRM_FORMAT_XRGB2101010)
pub const VA_FOURCC_A2R10G10B10: u32 = 0x3033_5241; // 'AR30' (matches DRM_FORMAT_ARGB2101010)

pub const VA_SURFACE_ATTRIB_PIXEL_FORMAT: libc::c_int = 1;
pub const VA_SURFACE_ATTRIB_MEMORY_TYPE: libc::c_int = 6;
pub const VA_SURFACE_ATTRIB_EXTERNAL_BUFFER_DESCRIPTOR: libc::c_int = 7;
pub const VA_SURFACE_ATTRIB_DRM_FORMAT_MODIFIERS: libc::c_int = 9;

pub const VA_SURFACE_ATTRIB_GETTABLE: u32 = 1;
pub const VA_SURFACE_ATTRIB_SETTABLE: u32 = 2;
pub const VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2: u32 = 0x4000_0000;

pub const VA_GENERIC_VALUE_TYPE_INTEGER: libc::c_int = 1;
pub const VA_GENERIC_VALUE_TYPE_POINTER: libc::c_int = 3;

pub const VA_BUFFER_TYPE_PROC_PIPELINE_PARAMETER: libc::c_int = 41;
pub const VA_PROGRESSIVE: u32 = 0x1;
pub const VA_FRAME_PICTURE: u32 = 0x0;
pub const VA_SOURCE_RANGE_REDUCED: u8 = 1;
pub const VA_SOURCE_RANGE_FULL: u8 = 2;
pub const VA_PROC_COLOR_STANDARD_NONE: libc::c_int = 0;
pub const VA_PROC_COLOR_STANDARD_BT709: libc::c_int = 2;
pub const VA_PROC_COLOR_STANDARD_SRGB: libc::c_int = 8;
pub const VA_FILTER_SCALING_DEFAULT: u32 = 0x0000_0000;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VaConfigAttrib {
    pub type_: libc::c_int,
    pub value: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union VaGenericValueUnion {
    pub i: i32,
    pub f: f32,
    pub p: *mut libc::c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VaGenericValue {
    pub type_: libc::c_int,
    pub value: VaGenericValueUnion,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VaSurfaceAttrib {
    pub type_: libc::c_int,
    pub flags: u32,
    pub value: VaGenericValue,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VaDrmPrimeObject {
    pub fd: libc::c_int,
    pub size: u32,
    pub drm_format_modifier: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VaDrmPrimeLayer {
    pub drm_format: u32,
    pub num_planes: u32,
    pub object_index: [u32; 4],
    pub offset: [u32; 4],
    pub pitch: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VaDrmPrimeSurfaceDescriptor {
    pub fourcc: u32,
    pub width: u32,
    pub height: u32,
    pub num_objects: u32,
    pub objects: [VaDrmPrimeObject; 4],
    pub num_layers: u32,
    pub layers: [VaDrmPrimeLayer; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct VaDrmFormatModifierList {
    pub num_modifiers: u32,
    pub modifiers: *mut u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VaRectangle {
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VaProcColorProperties {
    pub chroma_sample_location: u8,
    pub color_range: u8,
    pub colour_primaries: u8,
    pub transfer_characteristics: u8,
    pub matrix_coefficients: u8,
    pub reserved: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct VaProcPipelineParameterBuffer {
    pub surface: VaSurfaceId,
    pub surface_region: *const VaRectangle,
    pub surface_color_standard: libc::c_int,
    pub output_region: *const VaRectangle,
    pub output_background_color: u32,
    pub output_color_standard: libc::c_int,
    pub pipeline_flags: u32,
    pub filter_flags: u32,
    pub filters: *mut VaBufferId,
    pub num_filters: u32,
    pub forward_references: *mut VaSurfaceId,
    pub num_forward_references: u32,
    pub backward_references: *mut VaSurfaceId,
    pub num_backward_references: u32,
    pub rotation_state: u32,
    pub blend_state: *const libc::c_void,
    pub mirror_state: u32,
    pub additional_outputs: *mut VaSurfaceId,
    pub num_additional_outputs: u32,
    pub input_surface_flag: u32,
    pub output_surface_flag: u32,
    pub input_color_properties: VaProcColorProperties,
    pub output_color_properties: VaProcColorProperties,
    pub processing_mode: libc::c_int,
    pub output_hdr_metadata: *mut libc::c_void,
    #[cfg(target_pointer_width = "64")]
    pub va_reserved: [u32; 16],
    #[cfg(target_pointer_width = "32")]
    pub va_reserved: [u32; 19],
}

impl Default for VaProcPipelineParameterBuffer {
    fn default() -> Self {
        Self {
            surface: 0,
            surface_region: ptr::null(),
            surface_color_standard: 0,
            output_region: ptr::null(),
            output_background_color: 0,
            output_color_standard: 0,
            pipeline_flags: 0,
            filter_flags: 0,
            filters: ptr::null_mut(),
            num_filters: 0,
            forward_references: ptr::null_mut(),
            num_forward_references: 0,
            backward_references: ptr::null_mut(),
            num_backward_references: 0,
            rotation_state: 0,
            blend_state: ptr::null(),
            mirror_state: 0,
            additional_outputs: ptr::null_mut(),
            num_additional_outputs: 0,
            input_surface_flag: 0,
            output_surface_flag: 0,
            input_color_properties: VaProcColorProperties::default(),
            output_color_properties: VaProcColorProperties::default(),
            processing_mode: 0,
            output_hdr_metadata: ptr::null_mut(),
            #[cfg(target_pointer_width = "64")]
            va_reserved: [0; 16],
            #[cfg(target_pointer_width = "32")]
            va_reserved: [0; 19],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VaImageFormat {
    pub fourcc: u32,
    pub byte_order: u32,
    pub bits_per_pixel: u32,
    pub depth: u32,
    pub red_mask: u32,
    pub green_mask: u32,
    pub blue_mask: u32,
    pub alpha_mask: u32,
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VaImage {
    pub image_id: VaImageId,
    pub format: VaImageFormat,
    pub buf: VaBufferId,
    pub width: u16,
    pub height: u16,
    pub data_size: u32,
    pub num_planes: u32,
    pub pitches: [u32; 3],
    pub offsets: [u32; 3],
    pub num_palette_entries: i32,
    pub entry_bytes: i32,
    pub component_order: [i8; 4],
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct VaCodedBufferSegment {
    pub size: u32,
    pub bit_offset: u32,
    pub status: u32,
    pub reserved: u32,
    pub buf: *mut libc::c_void,
    pub next: *mut VaCodedBufferSegment,
    pub va_reserved: [u32; 4],
}

impl Default for VaCodedBufferSegment {
    fn default() -> Self {
        Self {
            size: 0,
            bit_offset: 0,
            status: 0,
            reserved: 0,
            buf: ptr::null_mut(),
            next: ptr::null_mut(),
            va_reserved: [0; 4],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VaEncPackedHeaderParameterBuffer {
    pub type_: u32,
    pub bit_length: u32,
    pub has_emulation_bytes: u8,
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VaEncMiscParam<T> {
    pub type_: libc::c_int,
    pub data: T,
}

#[allow(non_snake_case)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VaEncMiscParameterRateControl {
    pub bits_per_second: u32,
    pub target_percentage: u32,
    pub window_size: u32,
    pub initial_qp: u32,
    pub min_qp: u32,
    pub basic_unit_size: u32,
    pub rc_flags: u32,
    pub ICQ_quality_factor: u32,
    pub max_qp: u32,
    pub quality_factor: u32,
    pub target_frame_size: u32,
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VaEncMiscParameterFrameRate {
    pub framerate: u32,
    pub framerate_flags: u32,
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VaEncMiscParameterHrd {
    pub initial_buffer_fullness: u32,
    pub buffer_size: u32,
    pub va_reserved: [u32; 4],
}

#[allow(non_snake_case)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VaPictureH264 {
    pub picture_id: VaSurfaceId,
    pub frame_idx: u32,
    pub flags: u32,
    pub TopFieldOrderCnt: i32,
    pub BottomFieldOrderCnt: i32,
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VaEncSequenceParameterBufferH264 {
    pub seq_parameter_set_id: u8,
    pub level_idc: u8,
    pub intra_period: u32,
    pub intra_idr_period: u32,
    pub ip_period: u32,
    pub bits_per_second: u32,
    pub max_num_ref_frames: u32,
    pub picture_width_in_mbs: u16,
    pub picture_height_in_mbs: u16,
    pub seq_fields: u32,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub num_ref_frames_in_pic_order_cnt_cycle: u8,
    pub offset_for_non_ref_pic: i32,
    pub offset_for_top_to_bottom_field: i32,
    pub offset_for_ref_frame: [i32; 256],
    pub frame_cropping_flag: u8,
    pub frame_crop_left_offset: u32,
    pub frame_crop_right_offset: u32,
    pub frame_crop_top_offset: u32,
    pub frame_crop_bottom_offset: u32,
    pub vui_parameters_present_flag: u8,
    pub vui_fields: u32,
    pub aspect_ratio_idc: u8,
    pub sar_width: u32,
    pub sar_height: u32,
    pub num_units_in_tick: u32,
    pub time_scale: u32,
    pub va_reserved: [u32; 4],
}

impl Default for VaEncSequenceParameterBufferH264 {
    fn default() -> Self {
        Self {
            seq_parameter_set_id: 0,
            level_idc: 0,
            intra_period: 0,
            intra_idr_period: 0,
            ip_period: 0,
            bits_per_second: 0,
            max_num_ref_frames: 0,
            picture_width_in_mbs: 0,
            picture_height_in_mbs: 0,
            seq_fields: 0,
            bit_depth_luma_minus8: 0,
            bit_depth_chroma_minus8: 0,
            num_ref_frames_in_pic_order_cnt_cycle: 0,
            offset_for_non_ref_pic: 0,
            offset_for_top_to_bottom_field: 0,
            offset_for_ref_frame: [0; 256],
            frame_cropping_flag: 0,
            frame_crop_left_offset: 0,
            frame_crop_right_offset: 0,
            frame_crop_top_offset: 0,
            frame_crop_bottom_offset: 0,
            vui_parameters_present_flag: 0,
            vui_fields: 0,
            aspect_ratio_idc: 0,
            sar_width: 0,
            sar_height: 0,
            num_units_in_tick: 0,
            time_scale: 0,
            va_reserved: [0; 4],
        }
    }
}

#[allow(non_snake_case)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VaEncPictureParameterBufferH264 {
    pub CurrPic: VaPictureH264,
    pub ReferenceFrames: [VaPictureH264; 16],
    pub coded_buf: VaBufferId,
    pub pic_parameter_set_id: u8,
    pub seq_parameter_set_id: u8,
    pub last_picture: u8,
    pub frame_num: u16,
    pub pic_init_qp: u8,
    pub num_ref_idx_l0_active_minus1: u8,
    pub num_ref_idx_l1_active_minus1: u8,
    pub chroma_qp_index_offset: i8,
    pub second_chroma_qp_index_offset: i8,
    pub pic_fields: u32,
    pub va_reserved: [u32; 4],
}

#[allow(non_snake_case)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VaEncSliceParameterBufferH264 {
    pub macroblock_address: u32,
    pub num_macroblocks: u32,
    pub macroblock_info: VaBufferId,
    pub slice_type: u8,
    pub pic_parameter_set_id: u8,
    pub idr_pic_id: u16,
    pub pic_order_cnt_lsb: u16,
    pub delta_pic_order_cnt_bottom: i32,
    pub delta_pic_order_cnt: [i32; 2],
    pub direct_spatial_mv_pred_flag: u8,
    pub num_ref_idx_active_override_flag: u8,
    pub num_ref_idx_l0_active_minus1: u8,
    pub num_ref_idx_l1_active_minus1: u8,
    pub RefPicList0: [VaPictureH264; 32],
    pub RefPicList1: [VaPictureH264; 32],
    pub luma_log2_weight_denom: u8,
    pub chroma_log2_weight_denom: u8,
    pub luma_weight_l0_flag: u8,
    pub luma_weight_l0: [i16; 32],
    pub luma_offset_l0: [i16; 32],
    pub chroma_weight_l0_flag: u8,
    pub chroma_weight_l0: [[i16; 2]; 32],
    pub chroma_offset_l0: [[i16; 2]; 32],
    pub luma_weight_l1_flag: u8,
    pub luma_weight_l1: [i16; 32],
    pub luma_offset_l1: [i16; 32],
    pub chroma_weight_l1_flag: u8,
    pub chroma_weight_l1: [[i16; 2]; 32],
    pub chroma_offset_l1: [[i16; 2]; 32],
    pub cabac_init_idc: u8,
    pub slice_qp_delta: i8,
    pub disable_deblocking_filter_idc: u8,
    pub slice_alpha_c0_offset_div2: i8,
    pub slice_beta_offset_div2: i8,
    pub va_reserved: [u32; 4],
}

/// Maps a DRM fourcc to `(va_fourcc, va_rt_format)`.
pub fn drm_to_va_format(drm_fourcc: u32) -> Option<(u32, u32)> {
    match drm_fourcc {
        DRM_FORMAT_XRGB8888 => Some((VA_FOURCC_BGRX, VA_RT_FORMAT_RGB32)),
        DRM_FORMAT_ARGB8888 => Some((VA_FOURCC_BGRA, VA_RT_FORMAT_RGB32)),
        DRM_FORMAT_XRGB2101010 => Some((VA_FOURCC_X2R10G10B10, VA_RT_FORMAT_RGB32_10)),
        DRM_FORMAT_ARGB2101010 => Some((VA_FOURCC_A2R10G10B10, VA_RT_FORMAT_RGB32_10)),
        _ => None,
    }
}

/// Dynamically loaded `libva.so.2` and `libva-drm.so.2` function pointers.
pub struct VaapiLib {
    _libva_handle: *mut libc::c_void,
    _libva_drm_handle: *mut libc::c_void,
    pub va_get_display_drm: unsafe extern "C" fn(fd: libc::c_int) -> VaDisplay,
    pub va_initialize: unsafe extern "C" fn(
        dpy: VaDisplay,
        major: *mut libc::c_int,
        minor: *mut libc::c_int,
    ) -> VaStatus,
    pub va_terminate: unsafe extern "C" fn(dpy: VaDisplay) -> VaStatus,
    pub va_error_str: unsafe extern "C" fn(status: VaStatus) -> *const libc::c_char,
    pub va_query_vendor_string: unsafe extern "C" fn(dpy: VaDisplay) -> *const libc::c_char,
    pub va_max_num_profiles: unsafe extern "C" fn(dpy: VaDisplay) -> libc::c_int,
    pub va_query_config_profiles: unsafe extern "C" fn(
        dpy: VaDisplay,
        profile_list: *mut VaProfile,
        num_profiles: *mut libc::c_int,
    ) -> VaStatus,
    pub va_max_num_entrypoints: unsafe extern "C" fn(dpy: VaDisplay) -> libc::c_int,
    pub va_query_config_entrypoints: unsafe extern "C" fn(
        dpy: VaDisplay,
        profile: VaProfile,
        entrypoint_list: *mut VaEntrypoint,
        num_entrypoints: *mut libc::c_int,
    ) -> VaStatus,
    pub va_get_config_attributes: unsafe extern "C" fn(
        dpy: VaDisplay,
        profile: VaProfile,
        entrypoint: VaEntrypoint,
        attrib_list: *mut VaConfigAttrib,
        num_attribs: libc::c_int,
    ) -> VaStatus,
    pub va_create_config: unsafe extern "C" fn(
        dpy: VaDisplay,
        profile: VaProfile,
        entrypoint: VaEntrypoint,
        attrib_list: *mut VaConfigAttrib,
        num_attribs: libc::c_int,
        config_id: *mut VaConfigId,
    ) -> VaStatus,
    pub va_destroy_config: unsafe extern "C" fn(dpy: VaDisplay, config_id: VaConfigId) -> VaStatus,
    pub va_query_surface_attributes: unsafe extern "C" fn(
        dpy: VaDisplay,
        config: VaConfigId,
        attrib_list: *mut VaSurfaceAttrib,
        num_attribs: *mut libc::c_uint,
    ) -> VaStatus,
    pub va_create_surfaces: unsafe extern "C" fn(
        dpy: VaDisplay,
        format: libc::c_uint,
        width: libc::c_uint,
        height: libc::c_uint,
        surfaces: *mut VaSurfaceId,
        num_surfaces: libc::c_uint,
        attrib_list: *mut VaSurfaceAttrib,
        num_attribs: libc::c_uint,
    ) -> VaStatus,
    pub va_destroy_surfaces: unsafe extern "C" fn(
        dpy: VaDisplay,
        surfaces: *mut VaSurfaceId,
        num_surfaces: libc::c_int,
    ) -> VaStatus,
    pub va_sync_surface:
        unsafe extern "C" fn(dpy: VaDisplay, render_target: VaSurfaceId) -> VaStatus,
    pub va_create_context: unsafe extern "C" fn(
        dpy: VaDisplay,
        config_id: VaConfigId,
        picture_width: libc::c_int,
        picture_height: libc::c_int,
        flag: libc::c_int,
        render_targets: *mut VaSurfaceId,
        num_render_targets: libc::c_int,
        context: *mut VaContextId,
    ) -> VaStatus,
    pub va_destroy_context: unsafe extern "C" fn(dpy: VaDisplay, context: VaContextId) -> VaStatus,
    pub va_create_buffer: unsafe extern "C" fn(
        dpy: VaDisplay,
        context: VaContextId,
        type_: libc::c_int,
        size: libc::c_uint,
        num_elements: libc::c_uint,
        data: *mut libc::c_void,
        buf_id: *mut VaBufferId,
    ) -> VaStatus,
    pub va_destroy_buffer: unsafe extern "C" fn(dpy: VaDisplay, buffer_id: VaBufferId) -> VaStatus,
    pub va_map_buffer: unsafe extern "C" fn(
        dpy: VaDisplay,
        buf_id: VaBufferId,
        pbuf: *mut *mut libc::c_void,
    ) -> VaStatus,
    pub va_unmap_buffer: unsafe extern "C" fn(dpy: VaDisplay, buf_id: VaBufferId) -> VaStatus,
    pub va_begin_picture: unsafe extern "C" fn(
        dpy: VaDisplay,
        context: VaContextId,
        render_target: VaSurfaceId,
    ) -> VaStatus,
    pub va_render_picture: unsafe extern "C" fn(
        dpy: VaDisplay,
        context: VaContextId,
        buffers: *mut VaBufferId,
        num_buffers: libc::c_int,
    ) -> VaStatus,
    pub va_end_picture: unsafe extern "C" fn(dpy: VaDisplay, context: VaContextId) -> VaStatus,
    pub va_max_num_image_formats: unsafe extern "C" fn(dpy: VaDisplay) -> libc::c_int,
    pub va_query_image_formats: unsafe extern "C" fn(
        dpy: VaDisplay,
        format_list: *mut VaImageFormat,
        num_formats: *mut libc::c_int,
    ) -> VaStatus,
    pub va_create_image: unsafe extern "C" fn(
        dpy: VaDisplay,
        format: *mut VaImageFormat,
        width: libc::c_int,
        height: libc::c_int,
        image: *mut VaImage,
    ) -> VaStatus,
    pub va_derive_image:
        unsafe extern "C" fn(dpy: VaDisplay, surface: VaSurfaceId, image: *mut VaImage) -> VaStatus,
    pub va_get_image: unsafe extern "C" fn(
        dpy: VaDisplay,
        surface: VaSurfaceId,
        x: libc::c_int,
        y: libc::c_int,
        width: libc::c_uint,
        height: libc::c_uint,
        image: VaImageId,
    ) -> VaStatus,
    pub va_destroy_image: unsafe extern "C" fn(dpy: VaDisplay, image: VaImageId) -> VaStatus,
}

unsafe impl Send for VaapiLib {}
unsafe impl Sync for VaapiLib {}

struct DlHandleGuard(Option<NonNull<libc::c_void>>);

impl DlHandleGuard {
    fn open(soname: &CStr) -> Result<Self, String> {
        // Clear stale dlerror before dlopen.
        unsafe { libc::dlerror() };
        let handle = unsafe { libc::dlopen(soname.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
        match NonNull::new(handle) {
            Some(ptr) => Ok(Self(Some(ptr))),
            None => Err(format!("dlopen({}) failed: {}", soname.to_string_lossy(), last_dlerror())),
        }
    }

    fn as_ptr(&self) -> *mut libc::c_void {
        self.0.map_or(ptr::null_mut(), NonNull::as_ptr)
    }

    fn into_raw(mut self) -> *mut libc::c_void {
        self.0.take().map_or(ptr::null_mut(), NonNull::as_ptr)
    }
}

impl Drop for DlHandleGuard {
    fn drop(&mut self) {
        if let Some(ptr) = self.0.take() {
            unsafe {
                libc::dlclose(ptr.as_ptr());
            }
        }
    }
}

fn last_dlerror() -> String {
    let err = unsafe { libc::dlerror() };
    if err.is_null() {
        "unknown dlerror".to_string()
    } else {
        unsafe { CStr::from_ptr(err) }
            .to_string_lossy()
            .into_owned()
    }
}

unsafe fn load_sym<T: Copy>(handle: *mut libc::c_void, name: &CStr) -> Result<T, String> {
    assert_eq!(size_of::<T>(), size_of::<*mut libc::c_void>());
    libc::dlerror();
    let ptr = libc::dlsym(handle, name.as_ptr());
    if ptr.is_null() {
        return Err(format!("dlsym({}) failed: {}", name.to_string_lossy(), last_dlerror()));
    }
    Ok(std::mem::transmute_copy(&ptr))
}

impl VaapiLib {
    /// Loads `libva.so.2` and `libva-drm.so.2` once via `libc::dlopen`.
    pub fn load() -> Result<&'static Self, String> {
        static LIB: OnceLock<Result<VaapiLib, String>> = OnceLock::new();
        match LIB.get_or_init(Self::load_inner) {
            Ok(lib) => Ok(lib),
            Err(err) => Err(err.clone()),
        }
    }

    fn load_inner() -> Result<Self, String> {
        let libva = DlHandleGuard::open(c"libva.so.2")?;
        let libva_drm = DlHandleGuard::open(c"libva-drm.so.2")?;
        let va_ptr = libva.as_ptr();
        let drm_ptr = libva_drm.as_ptr();

        // SAFETY: Every symbol signature matches libva 1.x / libva-drm C headers.
        // If any lookup fails, DlHandleGuard drops close both handles automatically.
        unsafe {
            let va_get_display_drm = load_sym(drm_ptr, c"vaGetDisplayDRM")?;
            let va_initialize = load_sym(va_ptr, c"vaInitialize")?;
            let va_terminate = load_sym(va_ptr, c"vaTerminate")?;
            let va_error_str = load_sym(va_ptr, c"vaErrorStr")?;
            let va_query_vendor_string = load_sym(va_ptr, c"vaQueryVendorString")?;
            let va_max_num_profiles = load_sym(va_ptr, c"vaMaxNumProfiles")?;
            let va_query_config_profiles = load_sym(va_ptr, c"vaQueryConfigProfiles")?;
            let va_max_num_entrypoints = load_sym(va_ptr, c"vaMaxNumEntrypoints")?;
            let va_query_config_entrypoints = load_sym(va_ptr, c"vaQueryConfigEntrypoints")?;
            let va_get_config_attributes = load_sym(va_ptr, c"vaGetConfigAttributes")?;
            let va_create_config = load_sym(va_ptr, c"vaCreateConfig")?;
            let va_destroy_config = load_sym(va_ptr, c"vaDestroyConfig")?;
            let va_query_surface_attributes = load_sym(va_ptr, c"vaQuerySurfaceAttributes")?;
            let va_create_surfaces = load_sym(va_ptr, c"vaCreateSurfaces")?;
            let va_destroy_surfaces = load_sym(va_ptr, c"vaDestroySurfaces")?;
            let va_sync_surface = load_sym(va_ptr, c"vaSyncSurface")?;
            let va_create_context = load_sym(va_ptr, c"vaCreateContext")?;
            let va_destroy_context = load_sym(va_ptr, c"vaDestroyContext")?;
            let va_create_buffer = load_sym(va_ptr, c"vaCreateBuffer")?;
            let va_destroy_buffer = load_sym(va_ptr, c"vaDestroyBuffer")?;
            let va_map_buffer = load_sym(va_ptr, c"vaMapBuffer")?;
            let va_unmap_buffer = load_sym(va_ptr, c"vaUnmapBuffer")?;
            let va_begin_picture = load_sym(va_ptr, c"vaBeginPicture")?;
            let va_render_picture = load_sym(va_ptr, c"vaRenderPicture")?;
            let va_end_picture = load_sym(va_ptr, c"vaEndPicture")?;
            let va_max_num_image_formats = load_sym(va_ptr, c"vaMaxNumImageFormats")?;
            let va_query_image_formats = load_sym(va_ptr, c"vaQueryImageFormats")?;
            let va_create_image = load_sym(va_ptr, c"vaCreateImage")?;
            let va_derive_image = load_sym(va_ptr, c"vaDeriveImage")?;
            let va_get_image = load_sym(va_ptr, c"vaGetImage")?;
            let va_destroy_image = load_sym(va_ptr, c"vaDestroyImage")?;

            Ok(Self {
                _libva_handle: libva.into_raw(),
                _libva_drm_handle: libva_drm.into_raw(),
                va_get_display_drm,
                va_initialize,
                va_terminate,
                va_error_str,
                va_query_vendor_string,
                va_max_num_profiles,
                va_query_config_profiles,
                va_max_num_entrypoints,
                va_query_config_entrypoints,
                va_get_config_attributes,
                va_create_config,
                va_destroy_config,
                va_query_surface_attributes,
                va_create_surfaces,
                va_destroy_surfaces,
                va_sync_surface,
                va_create_context,
                va_destroy_context,
                va_create_buffer,
                va_destroy_buffer,
                va_map_buffer,
                va_unmap_buffer,
                va_begin_picture,
                va_render_picture,
                va_end_picture,
                va_max_num_image_formats,
                va_query_image_formats,
                va_create_image,
                va_derive_image,
                va_get_image,
                va_destroy_image,
            })
        }
    }

    /// Formats a human-readable error message for a `VaStatus` via `vaErrorStr`.
    pub fn status_err(&self, op: &str, status: VaStatus) -> String {
        let ptr = unsafe { (self.va_error_str)(status) };
        let msg = if ptr.is_null() {
            "unknown VA-API error".to_string()
        } else {
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned()
        };
        format!("{op} failed (VAStatus {status}): {msg}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drm_to_va_format_maps_8bit_and_10bit_formats() {
        assert_eq!(
            drm_to_va_format(DRM_FORMAT_XRGB8888),
            Some((VA_FOURCC_BGRX, VA_RT_FORMAT_RGB32))
        );
        assert_eq!(
            drm_to_va_format(DRM_FORMAT_ARGB8888),
            Some((VA_FOURCC_BGRA, VA_RT_FORMAT_RGB32))
        );
        assert_eq!(
            drm_to_va_format(DRM_FORMAT_XRGB2101010),
            Some((VA_FOURCC_X2R10G10B10, VA_RT_FORMAT_RGB32_10))
        );
        assert_eq!(
            drm_to_va_format(DRM_FORMAT_ARGB2101010),
            Some((VA_FOURCC_A2R10G10B10, VA_RT_FORMAT_RGB32_10))
        );
        assert_eq!(drm_to_va_format(0), None);
        assert_eq!(drm_to_va_format(0x1234_5678), None);
    }

    #[test]
    fn vaapi_abi_struct_sizes_match_libva_headers() {
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(size_of::<VaDrmPrimeObject>(), 16);
            assert_eq!(size_of::<VaDrmPrimeLayer>(), 56);
            assert_eq!(size_of::<VaDrmPrimeSurfaceDescriptor>(), 312);
            assert_eq!(size_of::<VaSurfaceAttrib>(), 24);
            assert_eq!(size_of::<VaProcColorProperties>(), 8);
            assert_eq!(size_of::<VaRectangle>(), 8);
            assert_eq!(size_of::<VaProcPipelineParameterBuffer>(), 224);
            assert_eq!(size_of::<VaImageFormat>(), 48);
            assert_eq!(size_of::<VaImage>(), 120);
            assert_eq!(size_of::<VaCodedBufferSegment>(), 48);
            assert_eq!(size_of::<VaEncPackedHeaderParameterBuffer>(), 28);
            assert_eq!(size_of::<VaEncMiscParameterRateControl>(), 60);
            assert_eq!(size_of::<VaEncMiscParameterFrameRate>(), 24);
            assert_eq!(size_of::<VaEncMiscParameterHrd>(), 24);
            assert_eq!(size_of::<VaPictureH264>(), 36);
            assert_eq!(size_of::<VaEncSequenceParameterBufferH264>(), 1132);
            assert_eq!(size_of::<VaEncPictureParameterBufferH264>(), 648);
            assert_eq!(size_of::<VaEncSliceParameterBufferH264>(), 3140);
        }
    }

    #[test]
    fn vaapi_lib_load_is_graceful() {
        match VaapiLib::load() {
            Ok(lib) => {
                let err = lib.status_err("probe", VA_STATUS_SUCCESS);
                assert!(!err.is_empty());
            }
            Err(err) => {
                assert!(!err.is_empty());
            }
        }
    }
}
