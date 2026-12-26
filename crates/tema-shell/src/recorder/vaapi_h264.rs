use std::{mem::size_of, ptr, sync::Arc};

use crate::recorder::{
    h264_bitstream::{
        annex_b_to_avcc, build_avcc_config, build_h264_pps, build_h264_slice_header,
        build_h264_sps, h264_profile_params, H264_DEBLOCKING_FILTER_CONTROL_PRESENT,
        H264_LOG2_MAX_FRAME_NUM_MINUS4, H264_LOG2_MAX_PIC_ORDER_CNT_LSB_MINUS4,
        H264_MAX_NUM_REF_FRAMES, H264_PIC_ORDER_CNT_TYPE,
    },
    vaapi_ffi::{
        VaBufferId, VaConfigAttrib, VaConfigId, VaContextId, VaEncMiscParam,
        VaEncMiscParameterFrameRate, VaEncMiscParameterHrd, VaEncMiscParameterRateControl,
        VaEncPackedHeaderParameterBuffer, VaEncPictureParameterBufferH264,
        VaEncSequenceParameterBufferH264, VaEncSliceParameterBufferH264, VaPictureH264,
        VA_ATTRIB_NOT_SUPPORTED, VA_BUFFER_TYPE_ENC_CODED, VA_BUFFER_TYPE_ENC_MISC_PARAM,
        VA_BUFFER_TYPE_ENC_PACKED_HEADER_DATA, VA_BUFFER_TYPE_ENC_PACKED_HEADER_PARAM,
        VA_BUFFER_TYPE_ENC_PICTURE_PARAM, VA_BUFFER_TYPE_ENC_SEQUENCE_PARAM,
        VA_BUFFER_TYPE_ENC_SLICE_PARAM, VA_CODED_BUF_STATUS_BAD_BITSTREAM,
        VA_CONFIG_ATTRIB_ENC_MAX_REF_FRAMES, VA_CONFIG_ATTRIB_ENC_PACKED_HEADERS,
        VA_CONFIG_ATTRIB_RATE_CONTROL, VA_CONFIG_ATTRIB_RT_FORMAT,
        VA_ENC_MISC_PARAM_TYPE_FRAME_RATE, VA_ENC_MISC_PARAM_TYPE_HRD,
        VA_ENC_MISC_PARAM_TYPE_RATE_CONTROL, VA_ENC_PACKED_HEADER_NONE,
        VA_ENC_PACKED_HEADER_PARAM_PICTURE, VA_ENC_PACKED_HEADER_PARAM_SEQUENCE,
        VA_ENC_PACKED_HEADER_PARAM_SLICE, VA_ENC_PACKED_HEADER_PICTURE,
        VA_ENC_PACKED_HEADER_SEQUENCE, VA_ENC_PACKED_HEADER_SLICE, VA_FOURCC_NV12, VA_INVALID_ID,
        VA_PICTURE_H264_INVALID, VA_PICTURE_H264_SHORT_TERM_REFERENCE, VA_PROGRESSIVE, VA_RC_CBR,
        VA_RC_CQP, VA_RC_NONE, VA_RC_VBR, VA_RT_FORMAT_YUV420, VA_STATUS_SUCCESS,
    },
    vaapi_vpp::{
        BufferGuard, ConfigGuard, MappedBufferGuard, VaapiContext, VaapiDisplayInner, VaapiSurface,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VaapiH264Config {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub keyframe_interval: u32,
    pub qp: u8,
}

pub struct VaapiH264Encoder {
    inner: Arc<VaapiDisplayInner>,
    config_id: VaConfigId,
    context_id: VaContextId,
    recon_surfaces: [VaapiSurface; 2],
    coded_buf: VaBufferId,
    width: u32,
    height: u32,
    mb_w: u32,
    mb_h: u32,
    fps: u32,
    keyframe_interval: u32,
    qp: u8,
    level_idc: u8,
    crop_right: u32,
    crop_bottom: u32,
    frame_cropping_flag: bool,
    bits_per_second: u32,
    avcc_codec_private: Vec<u8>,
    sps_annex_b: Vec<u8>,
    pps_annex_b: Vec<u8>,
    packed_header_caps: u32,
    rc_mode: u32,
    cabac: bool,
    frame_index: u64,
    frame_num: u32,
    poc: u32,
    idr_pic_id: u32,
    prev_frame_num: u32,
    prev_poc: u32,
    recon_toggle: usize,
    annex_b_scratch: Vec<u8>,
    avcc_scratch: Vec<u8>,
}

fn pick_h264_level_idc(width: u32, height: u32, fps: u32) -> u8 {
    let pixels = (width as u64) * (height as u64);
    if pixels <= 1920 * 1080 && fps <= 30 {
        40
    } else if pixels <= 1920 * 1080 && fps <= 60 {
        42
    } else if pixels <= 3840 * 2160 && fps <= 30 {
        51
    } else {
        52
    }
}

fn invalid_va_pic() -> VaPictureH264 {
    VaPictureH264 {
        picture_id: crate::recorder::vaapi_ffi::VA_INVALID_SURFACE,
        flags: VA_PICTURE_H264_INVALID,
        ..Default::default()
    }
}

fn create_param_buffer<'a, T>(
    inner: &'a VaapiDisplayInner,
    context_id: VaContextId,
    buf_type: libc::c_int,
    data: &mut T,
) -> Result<BufferGuard<'a>, String> {
    let mut buf_id: VaBufferId = VA_INVALID_ID;
    let status = unsafe {
        (inner.lib.va_create_buffer)(
            inner.display,
            context_id,
            buf_type,
            size_of::<T>() as libc::c_uint,
            1,
            (data as *mut T).cast(),
            &mut buf_id,
        )
    };
    if status != VA_STATUS_SUCCESS {
        return Err(inner.lib.status_err("vaCreateBuffer(H264)", status));
    }
    if buf_id == VA_INVALID_ID {
        return Err("vaCreateBuffer(H264) returned VA_INVALID_ID".to_string());
    }
    Ok(BufferGuard { inner, id: buf_id })
}

fn create_bytes_buffer<'a>(
    inner: &'a VaapiDisplayInner,
    context_id: VaContextId,
    buf_type: libc::c_int,
    bytes: &[u8],
) -> Result<BufferGuard<'a>, String> {
    let mut buf_id: VaBufferId = VA_INVALID_ID;
    let status = unsafe {
        (inner.lib.va_create_buffer)(
            inner.display,
            context_id,
            buf_type,
            bytes.len() as libc::c_uint,
            1,
            bytes.as_ptr() as *mut libc::c_void,
            &mut buf_id,
        )
    };
    if status != VA_STATUS_SUCCESS {
        return Err(inner.lib.status_err("vaCreateBuffer(H264 bytes)", status));
    }
    if buf_id == VA_INVALID_ID {
        return Err("vaCreateBuffer(H264 bytes) returned VA_INVALID_ID".to_string());
    }
    Ok(BufferGuard { inner, id: buf_id })
}

impl VaapiH264Encoder {
    /// Creates a VA-API hardware H.264 encoder for GPU-resident NV12 surfaces.
    pub fn new(ctx: &VaapiContext, cfg: VaapiH264Config) -> Result<Self, String> {
        let caps = ctx.capabilities();
        if !caps.has_h264_encode {
            return Err("VA-API device does not support H.264 encoding".to_string());
        }
        let profile = caps
            .h264_profile
            .ok_or_else(|| "VA-API device missing H.264 encode profile".to_string())?;
        let entrypoint = caps
            .h264_entrypoint
            .ok_or_else(|| "VA-API device missing H.264 encode entrypoint".to_string())?;

        let max_even_dim = (u16::MAX & !1) as u32;
        if cfg.width < 2
            || cfg.height < 2
            || cfg.width > max_even_dim
            || cfg.height > max_even_dim
            || cfg.width % 2 != 0
            || cfg.height % 2 != 0
        {
            return Err(format!(
                "H.264 encoder dimensions must be even and in 2..={max_even_dim}, got {}x{}",
                cfg.width, cfg.height
            ));
        }

        let (profile_idc, constraint_flags, cabac) = h264_profile_params(profile)
            .ok_or_else(|| format!("unsupported VA-API H.264 profile {profile}"))?;

        let width = cfg.width;
        let height = cfg.height;
        let fps = cfg.fps.clamp(1, 240);
        let keyframe_interval = cfg.keyframe_interval.max(1);
        let qp = cfg.qp.clamp(10, 45);
        let level_idc = pick_h264_level_idc(width, height, fps);

        let inner = ctx.display_inner();
        let lib = inner.lib;
        let display = inner.display;

        let mut attribs = [
            VaConfigAttrib { type_: VA_CONFIG_ATTRIB_RT_FORMAT, value: 0 },
            VaConfigAttrib { type_: VA_CONFIG_ATTRIB_RATE_CONTROL, value: 0 },
            VaConfigAttrib { type_: VA_CONFIG_ATTRIB_ENC_PACKED_HEADERS, value: 0 },
            VaConfigAttrib { type_: VA_CONFIG_ATTRIB_ENC_MAX_REF_FRAMES, value: 0 },
        ];
        let status = unsafe {
            (lib.va_get_config_attributes)(
                display,
                profile,
                entrypoint,
                attribs.as_mut_ptr(),
                attribs.len() as libc::c_int,
            )
        };
        if status != VA_STATUS_SUCCESS {
            return Err(lib.status_err("vaGetConfigAttributes(H264)", status));
        }

        let rt_val = attribs[0].value;
        if rt_val != VA_ATTRIB_NOT_SUPPORTED && (rt_val & VA_RT_FORMAT_YUV420) == 0 {
            return Err(format!(
                "VA-API H.264 encoder does not support YUV420 RT format (0x{rt_val:x})"
            ));
        }

        let rc_val = attribs[1].value;
        let rc_caps = if rc_val == VA_ATTRIB_NOT_SUPPORTED { 0 } else { rc_val };
        let rc_mode = if (rc_caps & VA_RC_CQP) != 0 {
            VA_RC_CQP
        } else if (rc_caps & VA_RC_VBR) != 0 {
            VA_RC_VBR
        } else if (rc_caps & VA_RC_CBR) != 0 {
            VA_RC_CBR
        } else if (rc_caps & VA_RC_NONE) != 0 || rc_val == VA_ATTRIB_NOT_SUPPORTED {
            VA_RC_NONE
        } else {
            return Err(format!(
                "VA-API H.264 encoder has no compatible rate control mode (caps=0x{rc_caps:x})"
            ));
        };

        let packed_val = attribs[2].value;
        let packed_header_caps = if packed_val == VA_ATTRIB_NOT_SUPPORTED {
            VA_ENC_PACKED_HEADER_NONE
        } else {
            packed_val
                & (VA_ENC_PACKED_HEADER_SEQUENCE
                    | VA_ENC_PACKED_HEADER_PICTURE
                    | VA_ENC_PACKED_HEADER_SLICE)
        };

        let max_ref_val = attribs[3].value;
        if max_ref_val != VA_ATTRIB_NOT_SUPPORTED && (max_ref_val & 0xFFFF) == 0 {
            return Err("VA-API H.264 encoder reports 0 L0 reference frames".to_string());
        }

        let bits_per_second =
            ((width as u64 * height as u64 * fps as u64) / 10).clamp(2_000_000, 30_000_000) as u32;

        let mut cfg_attribs = Vec::with_capacity(3);
        cfg_attribs.push(VaConfigAttrib {
            type_: VA_CONFIG_ATTRIB_RT_FORMAT,
            value: VA_RT_FORMAT_YUV420,
        });
        if rc_val != VA_ATTRIB_NOT_SUPPORTED {
            cfg_attribs
                .push(VaConfigAttrib { type_: VA_CONFIG_ATTRIB_RATE_CONTROL, value: rc_mode });
        }
        if packed_val != VA_ATTRIB_NOT_SUPPORTED && packed_header_caps != VA_ENC_PACKED_HEADER_NONE
        {
            cfg_attribs.push(VaConfigAttrib {
                type_: VA_CONFIG_ATTRIB_ENC_PACKED_HEADERS,
                value: packed_header_caps,
            });
        }

        let mut config_id: VaConfigId = VA_INVALID_ID;
        let status = unsafe {
            (lib.va_create_config)(
                display,
                profile,
                entrypoint,
                cfg_attribs.as_mut_ptr(),
                cfg_attribs.len() as libc::c_int,
                &mut config_id,
            )
        };
        if status != VA_STATUS_SUCCESS {
            return Err(lib.status_err("vaCreateConfig(H264)", status));
        }
        if config_id == VA_INVALID_ID {
            return Err("vaCreateConfig(H264) returned VA_INVALID_ID".to_string());
        }
        let mut config_guard = ConfigGuard { inner, id: config_id };

        let mb_w = width.div_ceil(16);
        let mb_h = height.div_ceil(16);
        let aligned_w = (width + 15) & !15;
        let aligned_h = (height + 15) & !15;
        let crop_right = aligned_w.saturating_sub(width) / 2;
        let crop_bottom = aligned_h.saturating_sub(height) / 2;
        let frame_cropping_flag = width % 16 != 0 || height % 16 != 0;

        let recon0 = ctx.create_nv12_surface(aligned_w, aligned_h)?;
        let recon1 = ctx.create_nv12_surface(aligned_w, aligned_h)?;
        let mut render_targets = [recon0.id(), recon1.id()];

        let mut context_id: VaContextId = VA_INVALID_ID;
        let status = unsafe {
            (lib.va_create_context)(
                display,
                config_guard.id,
                aligned_w as libc::c_int,
                aligned_h as libc::c_int,
                VA_PROGRESSIVE as libc::c_int,
                render_targets.as_mut_ptr(),
                render_targets.len() as libc::c_int,
                &mut context_id,
            )
        };
        if status != VA_STATUS_SUCCESS {
            return Err(lib.status_err("vaCreateContext(H264)", status));
        }
        if context_id == VA_INVALID_ID {
            return Err("vaCreateContext(H264) returned VA_INVALID_ID".to_string());
        }

        let coded_buf_size = (mb_w * mb_h * 256).max(1024 * 1024);
        let mut coded_buf: VaBufferId = VA_INVALID_ID;
        let buf_status = unsafe {
            (lib.va_create_buffer)(
                display,
                context_id,
                VA_BUFFER_TYPE_ENC_CODED,
                coded_buf_size,
                1,
                ptr::null_mut(),
                &mut coded_buf,
            )
        };
        if buf_status != VA_STATUS_SUCCESS || coded_buf == VA_INVALID_ID {
            unsafe {
                (lib.va_destroy_context)(display, context_id);
            }
            return Err(if buf_status != VA_STATUS_SUCCESS {
                lib.status_err("vaCreateBuffer(ENC_CODED)", buf_status)
            } else {
                "vaCreateBuffer(ENC_CODED) returned VA_INVALID_ID".to_string()
            });
        }

        let (sps_annex_b, sps_ebsp) =
            build_h264_sps(width, height, profile_idc, constraint_flags, level_idc, fps);
        let (pps_annex_b, pps_ebsp) = build_h264_pps(cabac);
        let avcc_codec_private = build_avcc_config(&sps_ebsp, &pps_ebsp);

        Ok(Self {
            inner: Arc::clone(inner),
            config_id: config_guard.take(),
            context_id,
            recon_surfaces: [recon0, recon1],
            coded_buf,
            width,
            height,
            mb_w,
            mb_h,
            fps,
            keyframe_interval,
            qp,
            level_idc,
            crop_right,
            crop_bottom,
            frame_cropping_flag,
            bits_per_second,
            avcc_codec_private,
            sps_annex_b,
            pps_annex_b,
            packed_header_caps,
            rc_mode,
            cabac,
            frame_index: 0,
            frame_num: 0,
            poc: 0,
            idr_pic_id: 0,
            prev_frame_num: 0,
            prev_poc: 0,
            recon_toggle: 0,
            annex_b_scratch: Vec::with_capacity(coded_buf_size as usize / 4),
            avcc_scratch: Vec::with_capacity(coded_buf_size as usize / 4),
        })
    }

    /// Returns ISO 14496-15 `AVCDecoderConfigurationRecord` (`avcC`) for Matroska `CodecPrivate`.
    pub fn codec_private(&self) -> &[u8] {
        &self.avcc_codec_private
    }

    /// Encodes a GPU-resident NV12 `VaapiSurface` and returns `(is_keyframe, avcc_packet_bytes)`
    /// borrowing `self.avcc_scratch` (zero per-frame heap allocation after warmup!).
    pub fn encode_surface(&mut self, nv12_surface: &VaapiSurface) -> Result<(bool, &[u8]), String> {
        if !Arc::ptr_eq(nv12_surface.display_inner(), &self.inner) {
            return Err("NV12 surface belongs to a different VaapiContext".to_string());
        }
        if nv12_surface.va_fourcc() != VA_FOURCC_NV12 {
            return Err(format!(
                "H.264 encoder requires NV12 surface, got fourcc 0x{:08x}",
                nv12_surface.va_fourcc()
            ));
        }
        if nv12_surface.width() != self.width || nv12_surface.height() != self.height {
            return Err(format!(
                "H.264 encoder surface dimensions {}x{} do not match configured {}x{}",
                nv12_surface.width(),
                nv12_surface.height(),
                self.width,
                self.height
            ));
        }

        let is_idr = self.frame_index % (self.keyframe_interval as u64) == 0;
        let (cur_frame_num, cur_poc, cur_idr_pic_id) = if is_idr {
            (0u32, 0u32, self.idr_pic_id.wrapping_add(1) & 0xFFFF)
        } else {
            ((self.frame_num + 1) & 0xFF, (self.poc + 2) & 0xFF, self.idr_pic_id)
        };

        let cur_recon_id = self.recon_surfaces[self.recon_toggle].id();
        let prev_recon_id = self.recon_surfaces[self.recon_toggle ^ 1].id();
        let prev_ref_pic = VaPictureH264 {
            picture_id: prev_recon_id,
            frame_idx: self.prev_frame_num,
            flags: VA_PICTURE_H264_SHORT_TERM_REFERENCE,
            TopFieldOrderCnt: self.prev_poc as i32,
            BottomFieldOrderCnt: self.prev_poc as i32,
            va_reserved: [0; 4],
        };

        let mut buffers: Vec<BufferGuard<'_>> = Vec::with_capacity(12);

        if is_idr {
            let seq_fields: u32 = (1u32 & 0x3) // chroma_format_idc = 1 (4:2:0)
                | (1u32 << 2) // frame_mbs_only_flag = 1
                | (1u32 << 5) // direct_8x8_inference_flag = 1
                | ((H264_LOG2_MAX_FRAME_NUM_MINUS4 as u32 & 0xF) << 6)
                | ((H264_PIC_ORDER_CNT_TYPE as u32 & 0x3) << 10)
                | ((H264_LOG2_MAX_PIC_ORDER_CNT_LSB_MINUS4 as u32 & 0xF) << 12);
            let vui_fields: u32 = 1u32 << 1; // timing_info_present_flag = 1

            let mut seq_param = VaEncSequenceParameterBufferH264 {
                seq_parameter_set_id: 0,
                level_idc: self.level_idc,
                intra_period: self.keyframe_interval,
                intra_idr_period: self.keyframe_interval,
                ip_period: 1,
                bits_per_second: if matches!(self.rc_mode, VA_RC_VBR | VA_RC_CBR) {
                    self.bits_per_second
                } else {
                    0
                },
                max_num_ref_frames: H264_MAX_NUM_REF_FRAMES,
                picture_width_in_mbs: self.mb_w as u16,
                picture_height_in_mbs: self.mb_h as u16,
                seq_fields,
                frame_cropping_flag: u8::from(self.frame_cropping_flag),
                frame_crop_left_offset: 0,
                frame_crop_right_offset: self.crop_right,
                frame_crop_top_offset: 0,
                frame_crop_bottom_offset: self.crop_bottom,
                vui_parameters_present_flag: 1,
                vui_fields,
                num_units_in_tick: 1,
                time_scale: self.fps.saturating_mul(2),
                ..Default::default()
            };
            buffers.push(create_param_buffer(
                &self.inner,
                self.context_id,
                VA_BUFFER_TYPE_ENC_SEQUENCE_PARAM,
                &mut seq_param,
            )?);

            if matches!(self.rc_mode, VA_RC_VBR | VA_RC_CBR) {
                let mut rc_misc = VaEncMiscParam {
                    type_: VA_ENC_MISC_PARAM_TYPE_RATE_CONTROL,
                    data: VaEncMiscParameterRateControl {
                        bits_per_second: self.bits_per_second,
                        target_percentage: 75,
                        window_size: 1000,
                        initial_qp: self.qp as u32,
                        ..Default::default()
                    },
                };
                buffers.push(create_param_buffer(
                    &self.inner,
                    self.context_id,
                    VA_BUFFER_TYPE_ENC_MISC_PARAM,
                    &mut rc_misc,
                )?);

                let mut fps_misc = VaEncMiscParam {
                    type_: VA_ENC_MISC_PARAM_TYPE_FRAME_RATE,
                    data: VaEncMiscParameterFrameRate { framerate: self.fps, ..Default::default() },
                };
                buffers.push(create_param_buffer(
                    &self.inner,
                    self.context_id,
                    VA_BUFFER_TYPE_ENC_MISC_PARAM,
                    &mut fps_misc,
                )?);

                let mut hrd_misc = VaEncMiscParam {
                    type_: VA_ENC_MISC_PARAM_TYPE_HRD,
                    data: VaEncMiscParameterHrd {
                        initial_buffer_fullness: self.bits_per_second,
                        buffer_size: self.bits_per_second.saturating_mul(2),
                        ..Default::default()
                    },
                };
                buffers.push(create_param_buffer(
                    &self.inner,
                    self.context_id,
                    VA_BUFFER_TYPE_ENC_MISC_PARAM,
                    &mut hrd_misc,
                )?);
            }
        }

        let mut reference_frames = [invalid_va_pic(); 16];
        if !is_idr {
            reference_frames[0] = prev_ref_pic;
        }
        let pic_fields: u32 = u32::from(is_idr) // idr_pic_flag (bit 0)
            | (1u32 << 1) // reference_pic_flag (bits 1..3)
            | (u32::from(self.cabac) << 3) // entropy_coding_mode_flag (bit 3)
            | (u32::from(H264_DEBLOCKING_FILTER_CONTROL_PRESENT) << 9);

        let mut pic_param = VaEncPictureParameterBufferH264 {
            CurrPic: VaPictureH264 {
                picture_id: cur_recon_id,
                frame_idx: cur_frame_num,
                flags: VA_PICTURE_H264_SHORT_TERM_REFERENCE,
                TopFieldOrderCnt: cur_poc as i32,
                BottomFieldOrderCnt: cur_poc as i32,
                va_reserved: [0; 4],
            },
            ReferenceFrames: reference_frames,
            coded_buf: self.coded_buf,
            pic_parameter_set_id: 0,
            seq_parameter_set_id: 0,
            last_picture: 0,
            frame_num: cur_frame_num as u16,
            pic_init_qp: 26,
            num_ref_idx_l0_active_minus1: 0,
            num_ref_idx_l1_active_minus1: 0,
            chroma_qp_index_offset: 0,
            second_chroma_qp_index_offset: 0,
            pic_fields,
            va_reserved: [0; 4],
        };
        buffers.push(create_param_buffer(
            &self.inner,
            self.context_id,
            VA_BUFFER_TYPE_ENC_PICTURE_PARAM,
            &mut pic_param,
        )?);

        if is_idr && (self.packed_header_caps & VA_ENC_PACKED_HEADER_SEQUENCE) != 0 {
            let mut hdr_param = VaEncPackedHeaderParameterBuffer {
                type_: VA_ENC_PACKED_HEADER_PARAM_SEQUENCE,
                bit_length: (self.sps_annex_b.len() * 8) as u32,
                has_emulation_bytes: 1,
                va_reserved: [0; 4],
            };
            buffers.push(create_param_buffer(
                &self.inner,
                self.context_id,
                VA_BUFFER_TYPE_ENC_PACKED_HEADER_PARAM,
                &mut hdr_param,
            )?);
            buffers.push(create_bytes_buffer(
                &self.inner,
                self.context_id,
                VA_BUFFER_TYPE_ENC_PACKED_HEADER_DATA,
                &self.sps_annex_b,
            )?);
        }

        if is_idr && (self.packed_header_caps & VA_ENC_PACKED_HEADER_PICTURE) != 0 {
            let mut hdr_param = VaEncPackedHeaderParameterBuffer {
                type_: VA_ENC_PACKED_HEADER_PARAM_PICTURE,
                bit_length: (self.pps_annex_b.len() * 8) as u32,
                has_emulation_bytes: 1,
                va_reserved: [0; 4],
            };
            buffers.push(create_param_buffer(
                &self.inner,
                self.context_id,
                VA_BUFFER_TYPE_ENC_PACKED_HEADER_PARAM,
                &mut hdr_param,
            )?);
            buffers.push(create_bytes_buffer(
                &self.inner,
                self.context_id,
                VA_BUFFER_TYPE_ENC_PACKED_HEADER_DATA,
                &self.pps_annex_b,
            )?);
        }

        let slice_qp_delta = (self.qp as i32) - 26;

        if (self.packed_header_caps & VA_ENC_PACKED_HEADER_SLICE) != 0 {
            let (slice_hdr_bytes, slice_hdr_bits) = build_h264_slice_header(
                is_idr,
                self.cabac,
                cur_frame_num,
                cur_poc,
                cur_idr_pic_id,
                slice_qp_delta,
            );
            let mut hdr_param = VaEncPackedHeaderParameterBuffer {
                type_: VA_ENC_PACKED_HEADER_PARAM_SLICE,
                bit_length: slice_hdr_bits as u32,
                has_emulation_bytes: 0,
                va_reserved: [0; 4],
            };
            buffers.push(create_param_buffer(
                &self.inner,
                self.context_id,
                VA_BUFFER_TYPE_ENC_PACKED_HEADER_PARAM,
                &mut hdr_param,
            )?);
            buffers.push(create_bytes_buffer(
                &self.inner,
                self.context_id,
                VA_BUFFER_TYPE_ENC_PACKED_HEADER_DATA,
                &slice_hdr_bytes,
            )?);
        }

        let mut ref_pic_list0 = [invalid_va_pic(); 32];
        if !is_idr {
            ref_pic_list0[0] = prev_ref_pic;
        }
        let mut slice_param = VaEncSliceParameterBufferH264 {
            macroblock_address: 0,
            num_macroblocks: self.mb_w * self.mb_h,
            macroblock_info: VA_INVALID_ID,
            slice_type: if is_idr { 2 } else { 0 },
            pic_parameter_set_id: 0,
            idr_pic_id: if is_idr { cur_idr_pic_id as u16 } else { 0 },
            pic_order_cnt_lsb: cur_poc as u16,
            delta_pic_order_cnt_bottom: 0,
            delta_pic_order_cnt: [0, 0],
            direct_spatial_mv_pred_flag: 0,
            num_ref_idx_active_override_flag: 0,
            num_ref_idx_l0_active_minus1: 0,
            num_ref_idx_l1_active_minus1: 0,
            RefPicList0: ref_pic_list0,
            RefPicList1: [invalid_va_pic(); 32],
            luma_log2_weight_denom: 0,
            chroma_log2_weight_denom: 0,
            luma_weight_l0_flag: 0,
            luma_weight_l0: [0; 32],
            luma_offset_l0: [0; 32],
            chroma_weight_l0_flag: 0,
            chroma_weight_l0: [[0; 2]; 32],
            chroma_offset_l0: [[0; 2]; 32],
            luma_weight_l1_flag: 0,
            luma_weight_l1: [0; 32],
            luma_offset_l1: [0; 32],
            chroma_weight_l1_flag: 0,
            chroma_weight_l1: [[0; 2]; 32],
            chroma_offset_l1: [[0; 2]; 32],
            cabac_init_idc: 0,
            slice_qp_delta: slice_qp_delta as i8,
            disable_deblocking_filter_idc: 0,
            slice_alpha_c0_offset_div2: 0,
            slice_beta_offset_div2: 0,
            va_reserved: [0; 4],
        };
        buffers.push(create_param_buffer(
            &self.inner,
            self.context_id,
            VA_BUFFER_TYPE_ENC_SLICE_PARAM,
            &mut slice_param,
        )?);

        let lib = self.inner.lib;
        let display = self.inner.display;
        let begin_status =
            unsafe { (lib.va_begin_picture)(display, self.context_id, nv12_surface.id()) };
        if begin_status != VA_STATUS_SUCCESS {
            return Err(lib.status_err("vaBeginPicture(H264)", begin_status));
        }

        let mut render_ids: Vec<VaBufferId> = buffers.iter().map(|b| b.id).collect();
        let render_status = unsafe {
            (lib.va_render_picture)(
                display,
                self.context_id,
                render_ids.as_mut_ptr(),
                render_ids.len() as libc::c_int,
            )
        };
        let end_status = unsafe { (lib.va_end_picture)(display, self.context_id) };
        drop(buffers);

        if render_status != VA_STATUS_SUCCESS {
            return Err(lib.status_err("vaRenderPicture(H264)", render_status));
        }
        if end_status != VA_STATUS_SUCCESS {
            return Err(lib.status_err("vaEndPicture(H264)", end_status));
        }

        let sync_status = unsafe { (lib.va_sync_surface)(display, nv12_surface.id()) };
        if sync_status != VA_STATUS_SUCCESS {
            return Err(lib.status_err("vaSyncSurface(H264)", sync_status));
        }

        let mut mapped_ptr: *mut libc::c_void = ptr::null_mut();
        let map_status = unsafe { (lib.va_map_buffer)(display, self.coded_buf, &mut mapped_ptr) };
        if map_status != VA_STATUS_SUCCESS {
            return Err(lib.status_err("vaMapBuffer(ENC_CODED)", map_status));
        }
        let _mapped_guard = MappedBufferGuard { inner: &self.inner, buf_id: self.coded_buf };
        if mapped_ptr.is_null() {
            return Err("vaMapBuffer(ENC_CODED) returned null pointer".to_string());
        }

        self.annex_b_scratch.clear();
        let mut seg_ptr = mapped_ptr as *const crate::recorder::vaapi_ffi::VaCodedBufferSegment;
        while !seg_ptr.is_null() {
            // SAFETY: `vaMapBuffer` returns a driver-owned linked list of `VACodedBufferSegment`
            // terminated by `next == NULL`, valid until `vaUnmapBuffer`.
            let seg = unsafe { &*seg_ptr };
            if (seg.status & VA_CODED_BUF_STATUS_BAD_BITSTREAM) != 0 {
                return Err(format!(
                    "VA-API H.264 encoder reported bad bitstream segment (status=0x{:x})",
                    seg.status
                ));
            }
            if seg.size > 0 && !seg.buf.is_null() {
                let byte_offset = (seg.bit_offset / 8) as usize;
                let seg_size = seg.size as usize;
                if byte_offset < seg_size {
                    // SAFETY: `seg.buf` covers `seg.size` bytes while mapped.
                    let bytes = unsafe {
                        std::slice::from_raw_parts(
                            (seg.buf as *const u8).add(byte_offset),
                            seg_size - byte_offset,
                        )
                    };
                    self.annex_b_scratch.extend_from_slice(bytes);
                }
            }
            seg_ptr = seg.next;
        }

        annex_b_to_avcc(&self.annex_b_scratch, &mut self.avcc_scratch);
        if self.avcc_scratch.is_empty() {
            return Err("VA-API H.264 encoder produced an empty coded buffer".to_string());
        }

        self.frame_num = cur_frame_num;
        self.poc = cur_poc;
        self.idr_pic_id = cur_idr_pic_id;
        self.prev_frame_num = cur_frame_num;
        self.prev_poc = cur_poc;
        self.recon_toggle ^= 1;
        self.frame_index += 1;

        Ok((is_idr, &self.avcc_scratch))
    }
}

impl Drop for VaapiH264Encoder {
    fn drop(&mut self) {
        let lib = self.inner.lib;
        let display = self.inner.display;
        if self.coded_buf != VA_INVALID_ID {
            unsafe {
                (lib.va_destroy_buffer)(display, self.coded_buf);
            }
            self.coded_buf = VA_INVALID_ID;
        }
        if self.context_id != VA_INVALID_ID {
            unsafe {
                (lib.va_destroy_context)(display, self.context_id);
            }
            self.context_id = VA_INVALID_ID;
        }
        if self.config_id != VA_INVALID_ID {
            unsafe {
                (lib.va_destroy_config)(display, self.config_id);
            }
            self.config_id = VA_INVALID_ID;
        }
    }
}

#[cfg(test)]
mod tests {
    use {super::*, std::path::Path};

    fn collect_avcc_nalu_types(avcc: &[u8]) -> Vec<u8> {
        let mut types = Vec::new();
        let mut pos = 0usize;
        while pos + 4 <= avcc.len() {
            let len = u32::from_be_bytes([avcc[pos], avcc[pos + 1], avcc[pos + 2], avcc[pos + 3]])
                as usize;
            pos += 4;
            assert!(len > 0 && pos + len <= avcc.len(), "malformed AVCC NALU length");
            types.push(avcc[pos] & 0x1F);
            pos += len;
        }
        assert_eq!(pos, avcc.len(), "trailing bytes after AVCC NALUs");
        types
    }

    #[test]
    fn pick_level_idc_matches_resolution_and_fps_thresholds() {
        assert_eq!(pick_h264_level_idc(1920, 1080, 30), 40);
        assert_eq!(pick_h264_level_idc(1920, 1080, 60), 42);
        assert_eq!(pick_h264_level_idc(3840, 2160, 30), 51);
        assert_eq!(pick_h264_level_idc(3840, 2160, 60), 52);
    }

    #[test]
    fn vaapi_h264_encodes_nv12_surface_when_vaapi_available() {
        let render_node = Path::new("/dev/dri/renderD128");
        let ctx = match VaapiContext::open_render_node(render_node) {
            Ok(ctx) => ctx,
            Err(err) => {
                eprintln!("skipping vaapi_h264_encodes_nv12_surface_when_vaapi_available: {err}");
                return;
            }
        };
        if !ctx.capabilities().has_h264_encode {
            eprintln!(
                "skipping vaapi_h264_encodes_nv12_surface_when_vaapi_available: driver lacks H.264 encode"
            );
            return;
        }

        let width = 320u32;
        let height = 180u32;
        let nv12 = ctx
            .create_nv12_surface(width, height)
            .expect("create NV12 surface");
        let mut encoder = VaapiH264Encoder::new(
            &ctx,
            VaapiH264Config { width, height, fps: 60, keyframe_interval: 60, qp: 22 },
        )
        .expect("create VaapiH264Encoder");

        let avcc_priv = encoder.codec_private();
        assert!(avcc_priv.len() >= 11, "avcC record too short");
        assert_eq!(avcc_priv[0], 1);
        assert_eq!(avcc_priv[4], 0xFF);
        assert_eq!(avcc_priv[5], 0xE1);

        let (key0, pkt0) = encoder.encode_surface(&nv12).expect("encode IDR frame");
        assert!(key0);
        assert!(!pkt0.is_empty());
        let types0 = collect_avcc_nalu_types(pkt0);
        assert!(types0.contains(&5), "expected IDR slice NALU type 5 in {types0:?}");

        let (key1, pkt1) = encoder.encode_surface(&nv12).expect("encode P frame");
        assert!(!key1);
        assert!(!pkt1.is_empty());
        let types1 = collect_avcc_nalu_types(pkt1);
        assert!(types1.contains(&1), "expected non-IDR slice NALU type 1 in {types1:?}");
    }
}
