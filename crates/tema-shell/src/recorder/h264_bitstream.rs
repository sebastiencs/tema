use crate::recorder::vaapi_ffi::{
    VaProfile, VA_PROFILE_H264_CONSTRAINED_BASELINE, VA_PROFILE_H264_HIGH, VA_PROFILE_H264_MAIN,
};

pub const H264_LOG2_MAX_FRAME_NUM_MINUS4: u8 = 4;
pub const H264_PIC_ORDER_CNT_TYPE: u8 = 0;
pub const H264_LOG2_MAX_PIC_ORDER_CNT_LSB_MINUS4: u8 = 4;
pub const H264_DEBLOCKING_FILTER_CONTROL_PRESENT: bool = true;
pub const H264_MAX_NUM_REF_FRAMES: u32 = 1;

const ANNEX_B_START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

/// Maps a VA-API H.264 profile to `(profile_idc, constraint_set_flags, cabac)`.
pub fn h264_profile_params(profile: VaProfile) -> Option<(u8, u8, bool)> {
    match profile {
        VA_PROFILE_H264_CONSTRAINED_BASELINE => Some((66, 0xE0, false)),
        VA_PROFILE_H264_MAIN => Some((77, 0x40, true)),
        VA_PROFILE_H264_HIGH => Some((100, 0x00, true)),
        _ => None,
    }
}

struct BitWriter {
    bytes: Vec<u8>,
    bit_len: usize,
}

impl BitWriter {
    fn with_capacity(bytes: usize) -> Self {
        Self { bytes: Vec::with_capacity(bytes), bit_len: 0 }
    }

    fn write_bytes_aligned(&mut self, data: &[u8]) {
        debug_assert_eq!(self.bit_len % 8, 0);
        self.bytes.extend_from_slice(data);
        self.bit_len += data.len() * 8;
    }

    fn write_bit(&mut self, bit: bool) {
        let byte_idx = self.bit_len / 8;
        let bit_in_byte = self.bit_len % 8;
        if bit_in_byte == 0 {
            self.bytes.push(0);
        }
        if bit {
            self.bytes[byte_idx] |= 1 << (7 - bit_in_byte);
        }
        self.bit_len += 1;
    }

    fn write_bits(&mut self, value: u32, num_bits: usize) {
        debug_assert!(num_bits <= 32);
        for shift in (0..num_bits).rev() {
            self.write_bit(((value >> shift) & 1) != 0);
        }
    }

    fn write_ue(&mut self, val: u32) {
        let code_num = (val as u64) + 1;
        let leading_zeros = (63 - code_num.leading_zeros()) as usize;
        for _ in 0..leading_zeros {
            self.write_bit(false);
        }
        for shift in (0..=leading_zeros).rev() {
            self.write_bit(((code_num >> shift) & 1) != 0);
        }
    }

    fn write_se(&mut self, val: i32) {
        let v = val as i64;
        let mapped = if v <= 0 { (-2 * v) as u32 } else { (2 * v - 1) as u32 };
        self.write_ue(mapped);
    }

    fn rbsp_trailing_bits(&mut self) {
        self.write_bit(true);
        while self.bit_len % 8 != 0 {
            self.write_bit(false);
        }
    }
}

/// Inserts H.264 start-code emulation prevention `0x03` bytes into `rbsp` (ITU-T H.264 §7.4.1).
fn insert_emulation_prevention(rbsp: &[u8]) -> Vec<u8> {
    let mut ebsp = Vec::with_capacity(rbsp.len() + 8);
    let mut zero_count = 0u32;
    for &b in rbsp {
        if zero_count >= 2 && b <= 0x03 {
            ebsp.push(0x03);
            zero_count = 0;
        }
        ebsp.push(b);
        if b == 0x00 {
            zero_count += 1;
        } else {
            zero_count = 0;
        }
    }
    ebsp
}

fn wrap_annex_b_with_ebsp(nal_header: u8, rbsp_bytes: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let ebsp_payload = insert_emulation_prevention(rbsp_bytes);
    let mut ebsp_nalu = Vec::with_capacity(1 + ebsp_payload.len());
    ebsp_nalu.push(nal_header);
    ebsp_nalu.extend_from_slice(&ebsp_payload);

    let mut annex_b = Vec::with_capacity(ANNEX_B_START_CODE.len() + ebsp_nalu.len());
    annex_b.extend_from_slice(&ANNEX_B_START_CODE);
    annex_b.extend_from_slice(&ebsp_nalu);
    (annex_b, ebsp_nalu)
}

/// Builds an H.264 SPS NALU (with Annex-B 4-byte start code `00 00 00 01` and emulation prevention)
/// for Constrained Baseline (66) / Main (77) / High (100), 4:2:0, progressive, BT.709 VUI, even `(width, height)`.
/// Returns `(annex_b_nalu, ebsp_nalu_without_start_code)` so callers have both VA-API packed data (`has_emulation_bytes = 1`) and `avcC` input.
pub fn build_h264_sps(
    width: u32,
    height: u32,
    profile_idc: u8,
    constraint_flags: u8,
    level_idc: u8,
    fps: u32,
) -> (Vec<u8>, Vec<u8>) {
    let safe_w = width.max(2);
    let safe_h = height.max(2);
    let mb_w = safe_w.div_ceil(16);
    let mb_h = safe_h.div_ceil(16);
    let coded_w = mb_w * 16;
    let coded_h = mb_h * 16;
    let crop_right = coded_w.saturating_sub(safe_w) / 2;
    let crop_bottom = coded_h.saturating_sub(safe_h) / 2;
    let frame_cropping_flag = crop_right > 0 || crop_bottom > 0;

    let mut bw = BitWriter::with_capacity(48);
    bw.write_bits(profile_idc as u32, 8);
    bw.write_bits(constraint_flags as u32, 8);
    bw.write_bits(level_idc as u32, 8);
    bw.write_ue(0); // seq_parameter_set_id

    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        bw.write_ue(1); // chroma_format_idc = 1 (4:2:0)
        bw.write_ue(0); // bit_depth_luma_minus8
        bw.write_ue(0); // bit_depth_chroma_minus8
        bw.write_bit(false); // qpprime_y_zero_transform_bypass_flag
        bw.write_bit(false); // seq_scaling_matrix_present_flag
    }

    bw.write_ue(H264_LOG2_MAX_FRAME_NUM_MINUS4 as u32);
    bw.write_ue(H264_PIC_ORDER_CNT_TYPE as u32);
    bw.write_ue(H264_LOG2_MAX_PIC_ORDER_CNT_LSB_MINUS4 as u32);
    bw.write_ue(H264_MAX_NUM_REF_FRAMES);
    bw.write_bit(false); // gaps_in_frame_num_value_allowed_flag
    bw.write_ue(mb_w.saturating_sub(1)); // pic_width_in_mbs_minus1
    bw.write_ue(mb_h.saturating_sub(1)); // pic_height_in_map_units_minus1
    bw.write_bit(true); // frame_mbs_only_flag = 1 (progressive)
    bw.write_bit(true); // direct_8x8_inference_flag = 1

    bw.write_bit(frame_cropping_flag);
    if frame_cropping_flag {
        bw.write_ue(0); // frame_crop_left_offset
        bw.write_ue(crop_right);
        bw.write_ue(0); // frame_crop_top_offset
        bw.write_ue(crop_bottom);
    }

    // VUI parameters (BT.709, limited/reduced range, timing info)
    bw.write_bit(true); // vui_parameters_present_flag
    bw.write_bit(false); // aspect_ratio_info_present_flag
    bw.write_bit(false); // overscan_info_present_flag
    bw.write_bit(true); // video_signal_type_present_flag
    bw.write_bits(5, 3); // video_format = Unspecified
    bw.write_bit(false); // video_full_range_flag = 0 (limited range)
    bw.write_bit(true); // colour_description_present_flag
    bw.write_bits(1, 8); // colour_primaries = BT.709
    bw.write_bits(1, 8); // transfer_characteristics = BT.709
    bw.write_bits(1, 8); // matrix_coefficients = BT.709
    bw.write_bit(false); // chroma_loc_info_present_flag
    bw.write_bit(true); // timing_info_present_flag
    bw.write_bits(1, 32); // num_units_in_tick
    bw.write_bits(fps.max(1).saturating_mul(2), 32); // time_scale = fps * 2
    bw.write_bit(false); // fixed_frame_rate_flag = 0
    bw.write_bit(false); // nal_hrd_parameters_present_flag
    bw.write_bit(false); // vcl_hrd_parameters_present_flag
    bw.write_bit(false); // pic_struct_present_flag
    bw.write_bit(false); // bitstream_restriction_flag

    bw.rbsp_trailing_bits();
    wrap_annex_b_with_ebsp(0x67, &bw.bytes)
}

/// Builds an H.264 PPS NALU (`entropy_coding_mode_flag = cabac`, `pic_init_qp_minus26 = 0`, `deblocking_filter_control_present_flag = 1`).
/// Returns `(annex_b_nalu, ebsp_nalu_without_start_code)`.
pub fn build_h264_pps(cabac: bool) -> (Vec<u8>, Vec<u8>) {
    let mut bw = BitWriter::with_capacity(8);
    bw.write_ue(0); // pic_parameter_set_id
    bw.write_ue(0); // seq_parameter_set_id
    bw.write_bit(cabac); // entropy_coding_mode_flag
    bw.write_bit(false); // bottom_field_pic_order_in_frame_present_flag
    bw.write_ue(0); // num_slice_groups_minus1
    bw.write_ue(0); // num_ref_idx_l0_default_active_minus1
    bw.write_ue(0); // num_ref_idx_l1_default_active_minus1
    bw.write_bit(false); // weighted_pred_flag
    bw.write_bits(0, 2); // weighted_bipred_idc
    bw.write_se(0); // pic_init_qp_minus26
    bw.write_se(0); // pic_init_qs_minus26
    bw.write_se(0); // chroma_qp_index_offset
    bw.write_bit(H264_DEBLOCKING_FILTER_CONTROL_PRESENT);
    bw.write_bit(false); // constrained_intra_pred_flag
    bw.write_bit(false); // redundant_pic_cnt_present_flag
    bw.rbsp_trailing_bits();
    wrap_annex_b_with_ebsp(0x68, &bw.bytes)
}

/// Builds an unpadded H.264 Slice header (with 4-byte Annex-B start code, NO `rbsp_trailing_bits()`,
/// `has_emulation_bytes = 0` for VA-API `VA_ENC_PACKED_HEADER_SLICE`), returning `(bytes, exact_bit_length)`.
/// Emits `cabac_init_idc = 0` on P slices when `cabac` is true.
pub fn build_h264_slice_header(
    is_idr: bool,
    cabac: bool,
    frame_num: u32,
    poc_lsb: u32,
    idr_pic_id: u32,
    qp_delta: i32,
) -> (Vec<u8>, usize) {
    let mut bw = BitWriter::with_capacity(24);
    bw.write_bytes_aligned(&ANNEX_B_START_CODE);
    bw.write_bits(if is_idr { 0x65 } else { 0x61 }, 8);

    bw.write_ue(0); // first_mb_in_slice
    bw.write_ue(if is_idr { 2 } else { 0 }); // slice_type: 2 = I, 0 = P
    bw.write_ue(0); // pic_parameter_set_id

    let frame_num_bits = H264_LOG2_MAX_FRAME_NUM_MINUS4 as usize + 4;
    bw.write_bits(frame_num & ((1u32 << frame_num_bits) - 1), frame_num_bits);

    if is_idr {
        bw.write_ue(idr_pic_id & 0xFFFF);
    }

    let poc_lsb_bits = H264_LOG2_MAX_PIC_ORDER_CNT_LSB_MINUS4 as usize + 4;
    bw.write_bits(poc_lsb & ((1u32 << poc_lsb_bits) - 1), poc_lsb_bits);

    if !is_idr {
        bw.write_bit(false); // num_ref_idx_active_override_flag
        bw.write_bit(false); // ref_pic_list_modification_flag_l0
    }

    // dec_ref_pic_marking() (nal_ref_idc = 3)
    if is_idr {
        bw.write_bit(false); // no_output_of_prior_pics_flag
        bw.write_bit(false); // long_term_reference_flag
    } else {
        bw.write_bit(false); // adaptive_ref_pic_marking_mode_flag
    }

    if cabac && !is_idr {
        bw.write_ue(0); // cabac_init_idc
    }

    bw.write_se(qp_delta); // slice_qp_delta

    if H264_DEBLOCKING_FILTER_CONTROL_PRESENT {
        bw.write_ue(0); // disable_deblocking_filter_idc
        bw.write_se(0); // slice_alpha_c0_offset_div2
        bw.write_se(0); // slice_beta_offset_div2
    }

    (bw.bytes, bw.bit_len)
}

/// Builds an ISO 14496-15 `AVCDecoderConfigurationRecord` (`avcC`) from raw EBSP SPS & PPS NALUs (no start codes)
/// suitable for Matroska `CodecPrivate` (`V_MPEG4/ISO/AVC`).
pub fn build_avcc_config(sps_nalu: &[u8], pps_nalu: &[u8]) -> Vec<u8> {
    let profile_idc = sps_nalu.get(1).copied().unwrap_or(77);
    let profile_compat = sps_nalu.get(2).copied().unwrap_or(0x40);
    let level_idc = sps_nalu.get(3).copied().unwrap_or(42);
    let has_high_ext = matches!(profile_idc, 100 | 110 | 122 | 144);

    let sps_len = sps_nalu.len().min(u16::MAX as usize);
    let pps_len = pps_nalu.len().min(u16::MAX as usize);

    let mut out = Vec::with_capacity(11 + sps_len + pps_len + if has_high_ext { 4 } else { 0 });
    out.push(1); // configurationVersion
    out.push(profile_idc); // AVCProfileIndication
    out.push(profile_compat); // profile_compatibility
    out.push(level_idc); // AVCLevelIndication
    out.push(0xFF); // reserved(6) = 111111 + lengthSizeMinusOne = 3 (4-byte lengths)
    out.push(0xE1); // reserved(3) = 111 + numOfSequenceParameterSets = 1
    out.extend_from_slice(&(sps_len as u16).to_be_bytes());
    out.extend_from_slice(&sps_nalu[..sps_len]);
    out.push(1); // numOfPictureParameterSets = 1
    out.extend_from_slice(&(pps_len as u16).to_be_bytes());
    out.extend_from_slice(&pps_nalu[..pps_len]);

    if has_high_ext {
        out.push(0xFD); // reserved(6) + chroma_format = 1 (4:2:0)
        out.push(0xF8); // reserved(5) + bit_depth_luma_minus8 = 0
        out.push(0xF8); // reserved(5) + bit_depth_chroma_minus8 = 0
        out.push(0x00); // numOfSequenceParameterSetExt = 0
    }

    out
}

fn find_start_code(data: &[u8], mut pos: usize) -> Option<(usize, usize)> {
    while pos + 3 <= data.len() {
        if data[pos..].starts_with(&[0x00, 0x00, 0x00, 0x01]) {
            return Some((pos, 4));
        }
        if data[pos..].starts_with(&[0x00, 0x00, 0x01]) {
            return Some((pos, 3));
        }
        pos += 1;
    }
    None
}

/// Converts an Annex-B H.264 byte stream (checking 4-byte `00 00 00 01` before 3-byte `00 00 01` start codes)
/// into 4-byte big-endian length-prefixed AVCC NALUs into `out` (calling `out.clear()`, reusing allocation, skipping AUD type 9).
pub fn annex_b_to_avcc(annex_b: &[u8], out: &mut Vec<u8>) {
    out.clear();
    let Some((first_pos, first_sc_len)) = find_start_code(annex_b, 0) else {
        return;
    };

    let mut nalu_start = first_pos + first_sc_len;
    while nalu_start < annex_b.len() {
        let (nalu_end, next_start) = match find_start_code(annex_b, nalu_start) {
            Some((next_sc_pos, next_sc_len)) => (next_sc_pos, next_sc_pos + next_sc_len),
            None => (annex_b.len(), annex_b.len()),
        };

        let nalu = &annex_b[nalu_start..nalu_end];
        if !nalu.is_empty() && (nalu[0] & 0x1F) != 9 {
            out.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
            out.extend_from_slice(nalu);
        }

        nalu_start = next_start;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sps_pps_and_avcc_record_are_well_formed() {
        // Test Main profile (77, 0x40, cabac=true) with crop (1920x1080 -> crop_bottom=4)
        let (sps_annex_b, sps_ebsp) = build_h264_sps(1920, 1080, 77, 0x40, 42, 60);
        assert_eq!(&sps_annex_b[..5], &[0x00, 0x00, 0x00, 0x01, 0x67]);
        assert_eq!(sps_ebsp, sps_annex_b[4..]);
        assert_eq!(sps_ebsp[1], 77);
        assert_eq!(sps_ebsp[2], 0x40);
        assert_eq!(sps_ebsp[3], 42);

        let (pps_annex_b, pps_ebsp) = build_h264_pps(true);
        assert_eq!(&pps_annex_b[..5], &[0x00, 0x00, 0x00, 0x01, 0x68]);
        assert_eq!(pps_ebsp, pps_annex_b[4..]);

        let avcc_main = build_avcc_config(&sps_ebsp, &pps_ebsp);
        assert_eq!(avcc_main[0], 1);
        assert_eq!(avcc_main[1], 77);
        assert_eq!(avcc_main[2], 0x40);
        assert_eq!(avcc_main[3], 42);
        assert_eq!(avcc_main[4], 0xFF);
        assert_eq!(avcc_main[5], 0xE1);
        assert_eq!(u16::from_be_bytes([avcc_main[6], avcc_main[7]]) as usize, sps_ebsp.len());
        assert_eq!(&avcc_main[8..8 + sps_ebsp.len()], sps_ebsp.as_slice());
        let pps_count_off = 8 + sps_ebsp.len();
        assert_eq!(avcc_main[pps_count_off], 1);
        assert_eq!(
            u16::from_be_bytes([avcc_main[pps_count_off + 1], avcc_main[pps_count_off + 2]])
                as usize,
            pps_ebsp.len()
        );
        assert_eq!(&avcc_main[pps_count_off + 3..], pps_ebsp.as_slice());

        // Test High profile (100) emits High-profile SPS extension + 4-byte avcC trailer
        let (_, sps_high) = build_h264_sps(1280, 720, 100, 0x00, 40, 30);
        assert_eq!(sps_high[1], 100);
        assert_ne!(sps_high, build_h264_sps(1280, 720, 77, 0x00, 40, 30).1);
        let avcc_high = build_avcc_config(&sps_high, &pps_ebsp);
        assert_eq!(avcc_high.len(), 11 + sps_high.len() + pps_ebsp.len() + 4);
        assert_eq!(&avcc_high[avcc_high.len() - 4..], &[0xFD, 0xF8, 0xF8, 0x00]);

        // Test Constrained Baseline (66) + slice headers (unpadded bit length)
        let (_, sps_cbl) = build_h264_sps(640, 480, 66, 0xE0, 30, 30);
        assert_eq!(sps_cbl[1], 66);
        assert_eq!(sps_cbl[2], 0xE0);
        let (_, pps_cavlc) = build_h264_pps(false);
        assert_ne!(pps_cavlc, pps_ebsp);

        let (idr_hdr, idr_bits) = build_h264_slice_header(true, true, 0, 0, 1, -4);
        assert_eq!(&idr_hdr[..5], &[0x00, 0x00, 0x00, 0x01, 0x65]);
        assert!(idr_bits > 40);
        assert_eq!(idr_hdr.len(), idr_bits.div_ceil(8));

        let (p_hdr, p_bits) = build_h264_slice_header(false, true, 1, 2, 1, -4);
        assert_eq!(&p_hdr[..5], &[0x00, 0x00, 0x00, 0x01, 0x61]);
        assert!(p_bits > 40);
        assert_eq!(p_hdr.len(), p_bits.div_ceil(8));

        // Emulation prevention inserts 0x03 after two consecutive 0x00 bytes when followed by 0..=3
        assert_eq!(
            insert_emulation_prevention(&[
                0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00, 0x00, 0x04
            ]),
            vec![
                0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x01, 0x00, 0x00, 0x03, 0x03, 0x00, 0x00, 0x04
            ]
        );
    }

    #[test]
    fn annex_b_to_avcc_converts_3_and_4_byte_start_codes_and_skips_aud() {
        let mut stream = Vec::new();
        // AUD (nal_unit_type = 9) with 4-byte start code -> must be skipped
        stream.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x09, 0xF0]);
        // SPS with 3-byte start code
        stream.extend_from_slice(&[0x00, 0x00, 0x01, 0x67, 0x4D, 0x40, 0x2A]);
        // PPS with 4-byte start code
        stream.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x68, 0xEE, 0x3C]);
        // IDR slice with 3-byte start code
        stream.extend_from_slice(&[0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xAA]);

        let mut out = vec![0xDE, 0xAD, 0xBE, 0xEF];
        annex_b_to_avcc(&stream, &mut out);

        let expected = [
            0x00, 0x00, 0x00, 0x04, 0x67, 0x4D, 0x40, 0x2A, // SPS (len 4)
            0x00, 0x00, 0x00, 0x03, 0x68, 0xEE, 0x3C, // PPS (len 3)
            0x00, 0x00, 0x00, 0x05, 0x65, 0x88, 0x84, 0x21, 0xAA, // IDR (len 5)
        ];
        assert_eq!(out, expected);

        // Empty or start-code-less input clears `out`
        annex_b_to_avcc(&[0x12, 0x34], &mut out);
        assert!(out.is_empty());
    }
}
