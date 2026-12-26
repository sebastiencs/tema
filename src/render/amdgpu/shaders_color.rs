//! Pure-Rust GFX1100 Wave32 specialized color/YUV pixel shader compiler and cache.

use std::{collections::HashMap, rc::Rc};

use crate::render::{
    amdgpu::{
        device::AmdGpuDevice,
        pipeline::GpuShader,
        shaders_effects::{
            emit_point_in_rect, emit_rounded_rect_coverage, emit_rounded_rect_coverage_grown,
        },
    },
    amdgpu_isa::{
        ir::{CmpOp, IrBuilder, SGroup, ShaderStage, VVal},
        lower::{compile_shader, CompiledShader},
        regalloc::CompileError,
    },
    color_pipeline::{
        TexturePipelineKey, ALPHA_PREMUL_ELECTRICAL, ALPHA_PREMUL_OPTICAL, ALPHA_STRAIGHT,
        TF_BT1886, TF_COMPOUND_POWER_2_4, TF_EXT_LINEAR, TF_GAMMA22, TF_GAMMA28, TF_LOG100,
        TF_LOG316, TF_POWER, TF_ST2084_PQ, TF_ST240, TF_ST428, YUV_NONE,
    },
};

const COLOR_ALPHA_EPS: f32 = 0.0001;

/// Specialization key for on-demand GFX1100 color/YUV pixel shaders.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct ColorShaderKey {
    pub src_tf: u32,
    pub dst_tf: u32,
    pub tf_differs: bool,
    pub has_matrix: bool,
    pub alpha_mode: u32,
    pub has_yuv: bool,
    pub tonemap: bool,
    pub has_mask: bool,
}

impl ColorShaderKey {
    /// Converts an admitted [`TexturePipelineKey`] and mask flag into a [`ColorShaderKey`].
    pub fn from_pipeline_key(key: TexturePipelineKey, has_mask: bool) -> Result<Self, String> {
        if !key.is_admitted() {
            return Err(format!("unadmitted TexturePipelineKey: {key:?}"));
        }
        Ok(Self {
            src_tf: key.src_tf,
            dst_tf: key.dst_tf,
            tf_differs: key.tf_differs,
            has_matrix: key.has_matrix,
            alpha_mode: key.alpha_mode,
            has_yuv: key.yuv_mode != YUV_NONE,
            tonemap: key.tonemap,
            has_mask,
        })
    }
}

pub(super) fn is_admitted_tf(tf: u32) -> bool {
    matches!(
        tf,
        TF_BT1886
            | TF_GAMMA22
            | TF_GAMMA28
            | TF_ST240
            | TF_EXT_LINEAR
            | TF_LOG100
            | TF_LOG316
            | TF_ST2084_PQ
            | TF_ST428
            | TF_COMPOUND_POWER_2_4
            | TF_POWER
    )
}

fn write_f32x4(out: &mut [u8], offset: usize, v: [f32; 4]) {
    for (i, &val) in v.iter().enumerate() {
        let off = offset + i * 4;
        out[off..off + 4].copy_from_slice(&val.to_le_bytes());
    }
}

fn write_f32x4_rows3(out: &mut [u8], offset: usize, rows: [[f32; 4]; 3]) {
    for (r, &row) in rows.iter().enumerate() {
        write_f32x4(out, offset + r * 16, row);
    }
}

fn write_u32_slice(out: &mut [u8], offset: usize, vals: &[u32]) {
    for (i, &val) in vals.iter().enumerate() {
        let off = offset + i * 4;
        out[off..off + 4].copy_from_slice(&val.to_le_bytes());
    }
}

/// Uniforms for [`build_color_texture_ps`], 352 bytes (16-byte aligned, `chroma_img_rsrc` at 32-byte aligned offset 320).
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug)]
pub struct ColorTexturePsUniforms {
    /// Offset 0: `[x, y, w, h]`
    pub outer_rect: [f32; 4],
    /// Offset 16: `[x, y, w, h]`
    pub inner_rect: [f32; 4],
    /// Offset 32: `[outer_radius, outer_power, inner_radius, inner_power]`
    pub radii_powers: [f32; 4],
    /// Offset 48: `[alpha, tonemap_dst_peak, 0.0, 0.0]`
    pub alpha_tonemap_peak_pad: [f32; 4],
    /// Offset 64: `[clip_mode, 0, 0, 0]` (`clip_mode` in `0..=4`)
    pub clip_mode_pad: [u32; 4],
    /// Offset 80: 3x4 color matrix rows (offsets 80, 96, 112)
    pub color_matrix: [[f32; 4]; 3],
    /// Offset 128: `[src_bt1886_lb_over_lw, dst_bt1886_lb_over_lw, src_power_exponent, dst_power_exponent]`
    pub tf_params: [f32; 4],
    /// Offset 144: `[tonemap_max, tonemap_dst_max, tonemap_dst_min, tonemap_dst_ref]`
    pub tonemap_params: [f32; 4],
    /// Offset 160: 3x4 LMS conversion rows (offsets 160, 176, 192)
    pub tonemap_to_lms: [[f32; 4]; 3],
    /// Offset 208: 3x4 inverse LMS conversion rows (offsets 208, 224, 240)
    pub tonemap_from_lms: [[f32; 4]; 3],
    /// Offset 256: `[yuv_w, yuv_h, yuv_site_x, yuv_site_y]`
    pub yuv_size_site: [f32; 4],
    /// Offset 272: 3x4 YUV-to-RGB matrix rows (offsets 272, 288, 304)
    pub yuv_rows: [[f32; 4]; 3],
    /// Offset 320: chroma plane `SQ_IMG_RSRC` (`[u32; 8]`)
    pub chroma_img_rsrc: [u32; 8],
}
const _: () = assert!(core::mem::size_of::<ColorTexturePsUniforms>() == 352);

impl ColorTexturePsUniforms {
    /// Serializes all fields in little-endian wire order matching the 352-byte GPU UBO layout.
    pub fn to_le_bytes(&self) -> [u8; 352] {
        let mut out = [0u8; 352];
        write_f32x4(&mut out, 0, self.outer_rect);
        write_f32x4(&mut out, 16, self.inner_rect);
        write_f32x4(&mut out, 32, self.radii_powers);
        write_f32x4(&mut out, 48, self.alpha_tonemap_peak_pad);
        write_u32_slice(&mut out, 64, &self.clip_mode_pad);
        write_f32x4_rows3(&mut out, 80, self.color_matrix);
        write_f32x4(&mut out, 128, self.tf_params);
        write_f32x4(&mut out, 144, self.tonemap_params);
        write_f32x4_rows3(&mut out, 160, self.tonemap_to_lms);
        write_f32x4_rows3(&mut out, 208, self.tonemap_from_lms);
        write_f32x4(&mut out, 256, self.yuv_size_site);
        write_f32x4_rows3(&mut out, 272, self.yuv_rows);
        write_u32_slice(&mut out, 320, &self.chroma_img_rsrc);
        out
    }
}

fn load_vec4_from_ubo(b: &mut IrBuilder, ubo_ptr: SGroup, offset: i32) -> [VVal; 4] {
    let sg = b.sload_group(ubo_ptr, offset, 4);
    let s0 = b.sgroup_lane(sg, 0);
    let s1 = b.sgroup_lane(sg, 1);
    let s2 = b.sgroup_lane(sg, 2);
    let s3 = b.sgroup_lane(sg, 3);
    [b.vfrom_s(s0), b.vfrom_s(s1), b.vfrom_s(s2), b.vfrom_s(s3)]
}

fn load_f32_from_ubo(b: &mut IrBuilder, ubo_ptr: SGroup, offset: i32) -> VVal {
    let s = b.sload32(ubo_ptr, offset);
    b.vfrom_s(s)
}

fn emit_signed_pow(b: &mut IrBuilder, v: VVal, exp: VVal) -> VVal {
    let s = b.sign_f32(v);
    let abs_v = b.vabs_f32(v);
    let p = b.pow_safe(abs_v, exp);
    b.vmul_f32(s, p)
}

fn emit_decode_pq_channel(b: &mut IrBuilder, v: VVal) -> VVal {
    let zero = b.vconst_f32(0.0);
    let inv_m2 = b.vconst_f32(1.0 / 78.84375);
    let c1 = b.vconst_f32(0.8359375);
    let c2 = b.vconst_f32(18.8515625);
    let c3 = b.vconst_f32(18.6875);
    let eps = b.vconst_f32(1e-6);
    let inv_m1 = b.vconst_f32(1.0 / 0.1593017578125);

    let v_pos = b.vmax_f32(v, zero);
    let p = b.pow_safe(v_pos, inv_m2);
    let p_minus_c1 = b.vsub_f32(p, c1);
    let num = b.vmax_f32(p_minus_c1, zero);
    let c3_p = b.vmul_f32(c3, p);
    let c2_minus = b.vsub_f32(c2, c3_p);
    let den = b.vmax_f32(c2_minus, eps);
    let ratio = b.div_f32(num, den);
    let out = b.pow_safe(ratio, inv_m1);
    let is_non_pos = b.vcmp_f32(CmpOp::Le, v, zero);
    b.vselect(is_non_pos, zero, out)
}

fn emit_encode_pq_channel(b: &mut IrBuilder, v: VVal) -> VVal {
    let zero = b.vconst_f32(0.0);
    let one = b.vconst_f32(1.0);
    let m1 = b.vconst_f32(0.1593017578125);
    let m2 = b.vconst_f32(78.84375);
    let c1 = b.vconst_f32(0.8359375);
    let c2 = b.vconst_f32(18.8515625);
    let c3 = b.vconst_f32(18.6875);

    let v_pos = b.vmax_f32(v, zero);
    let y = b.pow_safe(v_pos, m1);
    let num = b.vfma_f32(c2, y, c1);
    let den = b.vfma_f32(c3, y, one);
    let ratio = b.div_f32(num, den);
    b.pow_safe(ratio, m2)
}

fn emit_decode_tf(b: &mut IrBuilder, tf: u32, rgb: [VVal; 3], ubo_ptr: SGroup) -> [VVal; 3] {
    match tf {
        TF_EXT_LINEAR => rgb,
        TF_GAMMA22 => {
            let exp = b.vconst_f32(2.2);
            rgb.map(|v| emit_signed_pow(b, v, exp))
        }
        TF_GAMMA28 => {
            let exp = b.vconst_f32(2.8);
            rgb.map(|v| emit_signed_pow(b, v, exp))
        }
        TF_ST428 => {
            let exp = b.vconst_f32(2.6);
            let scale = b.vconst_f32(52.37 / 48.0);
            rgb.map(|v| {
                let p = emit_signed_pow(b, v, exp);
                b.vmul_f32(p, scale)
            })
        }
        TF_POWER => {
            let exp = load_f32_from_ubo(b, ubo_ptr, 136);
            rgb.map(|v| emit_signed_pow(b, v, exp))
        }
        TF_COMPOUND_POWER_2_4 => {
            let thresh = b.vconst_f32(0.04045);
            let inv_1292 = b.vconst_f32(1.0 / 12.92);
            let off = b.vconst_f32(0.055);
            let inv_1055 = b.vconst_f32(1.0 / 1.055);
            let zero = b.vconst_f32(0.0);
            let exp = b.vconst_f32(2.4);
            rgb.map(|v| {
                let is_lin = b.vcmp_f32(CmpOp::Le, v, thresh);
                let lin = b.vmul_f32(v, inv_1292);
                let shifted = b.vadd_f32(v, off);
                let scaled = b.vmul_f32(shifted, inv_1055);
                let base = b.vmax_f32(scaled, zero);
                let non_lin = b.pow_safe(base, exp);
                b.vselect(is_lin, lin, non_lin)
            })
        }
        TF_ST240 => {
            let thresh = b.vconst_f32(0.0913);
            let quarter = b.vconst_f32(0.25);
            let off = b.vconst_f32(0.1115);
            let inv_11115 = b.vconst_f32(1.0 / 1.1115);
            let zero = b.vconst_f32(0.0);
            let exp = b.vconst_f32(1.0 / 0.45);
            rgb.map(|v| {
                let is_lin = b.vcmp_f32(CmpOp::Lt, v, thresh);
                let lin = b.vmul_f32(v, quarter);
                let shifted = b.vadd_f32(v, off);
                let scaled = b.vmul_f32(shifted, inv_11115);
                let base = b.vmax_f32(scaled, zero);
                let non_lin = b.pow_safe(base, exp);
                b.vselect(is_lin, lin, non_lin)
            })
        }
        TF_BT1886 => {
            let lb = load_f32_from_ubo(b, ubo_ptr, 128);
            let zero = b.vconst_f32(0.0);
            let one = b.vconst_f32(1.0);
            let eps = b.vconst_f32(1e-6);
            let exp_24 = b.vconst_f32(2.4);
            let inv_24 = b.vconst_f32(1.0 / 2.4);

            let lb_non_pos = b.vcmp_f32(CmpOp::Le, lb, zero);
            let lb_pos = b.vmax_f32(lb, zero);
            let lb_pow = b.pow_safe(lb_pos, inv_24);
            let one_minus_lb = b.vsub_f32(one, lb_pos);
            let den_a1 = b.vmax_f32(one_minus_lb, eps);
            let a1 = b.div_f32(one, den_a1);
            let a2 = b.vsub_f32(one, lb_pow);

            rgb.map(|v| {
                let signed = emit_signed_pow(b, v, exp_24);
                let lifted_raw = b.vfma_f32(a2, v, lb_pow);
                let lifted = b.vmax_f32(lifted_raw, zero);
                let lifted_pow = b.pow_safe(lifted, exp_24);
                let diff = b.vsub_f32(lifted_pow, lb_pos);
                let black = b.vmul_f32(a1, diff);
                b.vselect(lb_non_pos, signed, black)
            })
        }
        TF_LOG100 => {
            let zero = b.vconst_f32(0.0);
            let one = b.vconst_f32(1.0);
            let scale = b.vconst_f32(2.0 * std::f32::consts::LOG2_10);
            rgb.map(|v| {
                let is_non_pos = b.vcmp_f32(CmpOp::Le, v, zero);
                let shifted = b.vsub_f32(v, one);
                let exp_arg = b.vmul_f32(shifted, scale);
                let val = b.vexp2_f32(exp_arg);
                b.vselect(is_non_pos, zero, val)
            })
        }
        TF_LOG316 => {
            let zero = b.vconst_f32(0.0);
            let one = b.vconst_f32(1.0);
            let scale = b.vconst_f32(2.5 * std::f32::consts::LOG2_10);
            rgb.map(|v| {
                let is_non_pos = b.vcmp_f32(CmpOp::Le, v, zero);
                let shifted = b.vsub_f32(v, one);
                let exp_arg = b.vmul_f32(shifted, scale);
                let val = b.vexp2_f32(exp_arg);
                b.vselect(is_non_pos, zero, val)
            })
        }
        TF_ST2084_PQ => rgb.map(|v| emit_decode_pq_channel(b, v)),
        _ => unreachable!("validated TF id"),
    }
}

pub(super) fn emit_encode_tf_at_offsets(
    b: &mut IrBuilder,
    tf: u32,
    rgb: [VVal; 3],
    ubo_ptr: SGroup,
    lb_offset: i32,
    power_offset: i32,
) -> [VVal; 3] {
    match tf {
        TF_EXT_LINEAR => rgb,
        TF_GAMMA22 => {
            let exp = b.vconst_f32(1.0 / 2.2);
            rgb.map(|v| emit_signed_pow(b, v, exp))
        }
        TF_GAMMA28 => {
            let exp = b.vconst_f32(1.0 / 2.8);
            rgb.map(|v| emit_signed_pow(b, v, exp))
        }
        TF_ST428 => {
            let scale = b.vconst_f32(48.0 / 52.37);
            let exp = b.vconst_f32(1.0 / 2.6);
            rgb.map(|v| {
                let scaled = b.vmul_f32(v, scale);
                emit_signed_pow(b, scaled, exp)
            })
        }
        TF_POWER => {
            let dst_exp = load_f32_from_ubo(b, ubo_ptr, power_offset);
            let one = b.vconst_f32(1.0);
            let eps = b.vconst_f32(1e-6);
            let safe_exp = b.vmax_f32(dst_exp, eps);
            let exp = b.div_f32(one, safe_exp);
            rgb.map(|v| emit_signed_pow(b, v, exp))
        }
        TF_COMPOUND_POWER_2_4 => {
            let thresh = b.vconst_f32(0.0031308);
            let scale_lin = b.vconst_f32(12.92);
            let scale_pow = b.vconst_f32(1.055);
            let neg_off = b.vconst_f32(-0.055);
            let zero = b.vconst_f32(0.0);
            let exp = b.vconst_f32(1.0 / 2.4);
            rgb.map(|v| {
                let is_lin = b.vcmp_f32(CmpOp::Le, v, thresh);
                let lin = b.vmul_f32(v, scale_lin);
                let v_pos = b.vmax_f32(v, zero);
                let p = b.pow_safe(v_pos, exp);
                let non_lin = b.vfma_f32(scale_pow, p, neg_off);
                b.vselect(is_lin, lin, non_lin)
            })
        }
        TF_ST240 => {
            let thresh = b.vconst_f32(0.0913 * 0.25);
            let four = b.vconst_f32(4.0);
            let scale_pow = b.vconst_f32(1.1115);
            let neg_off = b.vconst_f32(-0.1115);
            let zero = b.vconst_f32(0.0);
            let exp = b.vconst_f32(0.45);
            rgb.map(|v| {
                let is_lin = b.vcmp_f32(CmpOp::Lt, v, thresh);
                let lin = b.vmul_f32(v, four);
                let v_pos = b.vmax_f32(v, zero);
                let p = b.pow_safe(v_pos, exp);
                let non_lin = b.vfma_f32(scale_pow, p, neg_off);
                b.vselect(is_lin, lin, non_lin)
            })
        }
        TF_BT1886 => {
            let lb = load_f32_from_ubo(b, ubo_ptr, lb_offset);
            let zero = b.vconst_f32(0.0);
            let one = b.vconst_f32(1.0);
            let eps = b.vconst_f32(1e-6);
            let inv_24 = b.vconst_f32(1.0 / 2.4);

            let lb_non_pos = b.vcmp_f32(CmpOp::Le, lb, zero);
            let lb_pos = b.vmax_f32(lb, zero);
            let lb_pow = b.pow_safe(lb_pos, inv_24);
            let one_minus_lb_pow = b.vsub_f32(one, lb_pow);
            let den_a1 = b.vmax_f32(one_minus_lb_pow, eps);
            let a1 = b.div_f32(one, den_a1);
            let a2 = b.vsub_f32(one, lb_pos);

            rgb.map(|v| {
                let signed = emit_signed_pow(b, v, inv_24);
                let lifted_raw = b.vfma_f32(a2, v, lb_pos);
                let lifted = b.vmax_f32(lifted_raw, zero);
                let lifted_pow = b.pow_safe(lifted, inv_24);
                let diff = b.vsub_f32(lifted_pow, lb_pow);
                let black = b.vmul_f32(a1, diff);
                b.vselect(lb_non_pos, signed, black)
            })
        }
        TF_LOG100 => {
            let zero = b.vconst_f32(0.0);
            let one = b.vconst_f32(1.0);
            let min_val = b.vconst_f32(0.01);
            let inv_scale = b.vconst_f32(1.0 / (2.0 * std::f32::consts::LOG2_10));
            rgb.map(|v| {
                let is_below = b.vcmp_f32(CmpOp::Lt, v, min_val);
                let safe_v = b.vmax_f32(v, min_val);
                let log_v = b.vlog2_f32(safe_v);
                let val = b.vfma_f32(log_v, inv_scale, one);
                b.vselect(is_below, zero, val)
            })
        }
        TF_LOG316 => {
            let log316_min_f32 = 10.0_f32.sqrt() / 1000.0;
            let zero = b.vconst_f32(0.0);
            let one = b.vconst_f32(1.0);
            let min_val = b.vconst_f32(log316_min_f32);
            let inv_scale = b.vconst_f32(1.0 / (2.5 * std::f32::consts::LOG2_10));
            rgb.map(|v| {
                let is_below = b.vcmp_f32(CmpOp::Lt, v, min_val);
                let safe_v = b.vmax_f32(v, min_val);
                let log_v = b.vlog2_f32(safe_v);
                let val = b.vfma_f32(log_v, inv_scale, one);
                b.vselect(is_below, zero, val)
            })
        }
        TF_ST2084_PQ => rgb.map(|v| emit_encode_pq_channel(b, v)),
        _ => unreachable!("validated TF id"),
    }
}

fn emit_encode_tf(b: &mut IrBuilder, tf: u32, rgb: [VVal; 3], ubo_ptr: SGroup) -> [VVal; 3] {
    emit_encode_tf_at_offsets(b, tf, rgb, ubo_ptr, 132, 140)
}

fn emit_tonemap_ictcp(b: &mut IrBuilder, linear: [VVal; 3], ubo_ptr: SGroup) -> [VVal; 3] {
    let params = load_vec4_from_ubo(b, ubo_ptr, 144);
    let tonemap_max = params[0];
    let dst_max = params[1];
    let dst_min = params[2];
    let dst_ref = params[3];
    let dst_peak = load_f32_from_ubo(b, ubo_ptr, 52);

    let zero = b.vconst_f32(0.0);
    let eps = b.vconst_f32(1e-6);
    let span_raw = b.vsub_f32(dst_max, dst_min);
    let span = b.vmax_f32(span_raw, eps);

    let nits = [
        b.vfma_f32(linear[0], span, dst_min),
        b.vfma_f32(linear[1], span, dst_min),
        b.vfma_f32(linear[2], span, dst_min),
    ];
    let clamped_nits = [
        b.clamp_f32(nits[0], zero, dst_peak),
        b.clamp_f32(nits[1], zero, dst_peak),
        b.clamp_f32(nits[2], zero, dst_peak),
    ];

    let inv_hdr = b.vconst_f32(1.0 / 10_000.0);
    let nits_scaled =
        [b.vmul_f32(nits[0], inv_hdr), b.vmul_f32(nits[1], inv_hdr), b.vmul_f32(nits[2], inv_hdr)];

    let lms_lin_0 = {
        let row = load_vec4_from_ubo(b, ubo_ptr, 160);
        b.dot3([row[0], row[1], row[2]], nits_scaled)
    };
    let lms_lin_1 = {
        let row = load_vec4_from_ubo(b, ubo_ptr, 176);
        b.dot3([row[0], row[1], row[2]], nits_scaled)
    };
    let lms_lin_2 = {
        let row = load_vec4_from_ubo(b, ubo_ptr, 192);
        b.dot3([row[0], row[1], row[2]], nits_scaled)
    };

    let lms = [
        emit_encode_pq_channel(b, lms_lin_0),
        emit_encode_pq_channel(b, lms_lin_1),
        emit_encode_pq_channel(b, lms_lin_2),
    ];

    let half = b.vconst_f32(0.5);
    let i_init = b.dot2([lms[0], lms[1]], [half, half]);
    let ct = {
        let w0 = b.vconst_f32(1.61376953125);
        let w1 = b.vconst_f32(-3.323486328125);
        let w2 = b.vconst_f32(1.709716796875);
        b.dot3([w0, w1, w2], lms)
    };
    let cp = {
        let w0 = b.vconst_f32(4.378173828125);
        let w1 = b.vconst_f32(-4.24560546875);
        let w2 = b.vconst_f32(-0.132568359375);
        b.dot3([w0, w1, w2], lms)
    };

    let hdr_max = b.vconst_f32(10_000.0);
    let i_clamped = b.vclamp01_f32(i_init);
    let dec_i = emit_decode_pq_channel(b, i_clamped);
    let luminance = b.vmul_f32(dec_i, hdr_max);

    let one = b.vconst_f32(1.0);
    let dst_ref_safe = b.vmax_f32(dst_ref, eps);
    let src_scale = b.div_f32(tonemap_max, dst_ref_safe);
    let src_scale_safe = b.vmax_f32(src_scale, eps);
    let dst_scale = b.div_f32(dst_peak, dst_ref_safe);
    let ratio_raw = b.div_f32(luminance, dst_ref_safe);
    let ratio = b.vmax_f32(ratio_raw, zero);

    let one_plus_src = b.vadd_f32(one, src_scale);
    let dst_times_one_plus_src = b.vmul_f32(dst_scale, one_plus_src);
    let v_num = b.vsub_f32(dst_times_one_plus_src, src_scale);
    let v_den = b.vmul_f32(src_scale_safe, src_scale_safe);
    let v = b.div_f32(v_num, v_den);

    let one_plus_ratio_v = b.vfma_f32(ratio, v, one);
    let new_lum_num = b.vmul_f32(ratio, one_plus_ratio_v);
    let new_lum_den = b.vadd_f32(one, ratio);
    let new_lum_ratio = b.div_f32(new_lum_num, new_lum_den);
    let new_luminance = b.vmul_f32(new_lum_ratio, dst_ref_safe);
    let new_lum_scaled = b.vmul_f32(new_luminance, inv_hdr);
    let new_lum_clamped = b.vclamp01_f32(new_lum_scaled);
    let i_new = emit_encode_pq_channel(b, new_lum_clamped);

    let ictcp_new = [i_new, ct, cp];
    let restored_0 = {
        let w1 = b.vconst_f32(0.0086090370379327566);
        let w2 = b.vconst_f32(0.11102962500302595656);
        let enc = b.dot3([one, w1, w2], ictcp_new);
        let dec = emit_decode_pq_channel(b, enc);
        b.vmul_f32(dec, hdr_max)
    };
    let restored_1 = {
        let w1 = b.vconst_f32(-0.0086090370379327566);
        let w2 = b.vconst_f32(-0.11102962500302595656);
        let enc = b.dot3([one, w1, w2], ictcp_new);
        let dec = emit_decode_pq_channel(b, enc);
        b.vmul_f32(dec, hdr_max)
    };
    let restored_2 = {
        let w1 = b.vconst_f32(0.560031335710679118);
        let w2 = b.vconst_f32(-0.32062717498731885185);
        let enc = b.dot3([one, w1, w2], ictcp_new);
        let dec = emit_decode_pq_channel(b, enc);
        b.vmul_f32(dec, hdr_max)
    };
    let restored = [restored_0, restored_1, restored_2];

    let sh_nits_0 = {
        let row = load_vec4_from_ubo(b, ubo_ptr, 208);
        let d = b.dot3([row[0], row[1], row[2]], restored);
        b.clamp_f32(d, zero, dst_peak)
    };
    let sh_nits_1 = {
        let row = load_vec4_from_ubo(b, ubo_ptr, 224);
        let d = b.dot3([row[0], row[1], row[2]], restored);
        b.clamp_f32(d, zero, dst_peak)
    };
    let sh_nits_2 = {
        let row = load_vec4_from_ubo(b, ubo_ptr, 240);
        let d = b.dot3([row[0], row[1], row[2]], restored);
        b.clamp_f32(d, zero, dst_peak)
    };
    let sh_nits = [sh_nits_0, sh_nits_1, sh_nits_2];

    let k_101 = b.vconst_f32(1.01);
    let threshold = b.vmul_f32(dst_peak, k_101);
    let is_passthrough = b.vcmp_f32(CmpOp::Lt, tonemap_max, threshold);

    let sel_0 = b.vselect(is_passthrough, clamped_nits[0], sh_nits[0]);
    let sel_1 = b.vselect(is_passthrough, clamped_nits[1], sh_nits[1]);
    let sel_2 = b.vselect(is_passthrough, clamped_nits[2], sh_nits[2]);

    let diff_0 = b.vsub_f32(sel_0, dst_min);
    let diff_1 = b.vsub_f32(sel_1, dst_min);
    let diff_2 = b.vsub_f32(sel_2, dst_min);

    let out_0 = b.div_f32(diff_0, span);
    let out_1 = b.div_f32(diff_1, span);
    let out_2 = b.div_f32(diff_2, span);

    let bad_span = b.vcmp_f32(CmpOp::Le, span_raw, eps);
    let bad_ref = b.vcmp_f32(CmpOp::Le, dst_ref, zero);
    let bad_peak = b.vcmp_f32(CmpOp::Le, dst_peak, zero);
    let bad_sr = b.pred_or(bad_span, bad_ref);
    let is_invalid = b.pred_or(bad_sr, bad_peak);
    [
        b.vselect(is_invalid, linear[0], out_0),
        b.vselect(is_invalid, linear[1], out_1),
        b.vselect(is_invalid, linear[2], out_2),
    ]
}

/// Builds a specialized GFX1100 Wave32 pixel shader for color-managed / YUV / masked 2D textures.
///
/// User data ABI (`user_sgpr_count = 14`, `num_params = 1`, `col_format_fp16_packed = true`):
/// - `s[0:7]`: primary `SQ_IMG_RSRC` (luma for YUV, or RGBA texture)
/// - `s[8:11]`: `SQ_IMG_SAMP`
/// - `s[12:13]`: 64-bit GPU VA of [`ColorTexturePsUniforms`]
pub fn build_color_texture_ps(key: ColorShaderKey) -> Result<CompiledShader, CompileError> {
    if !is_admitted_tf(key.src_tf) {
        return Err(CompileError::InvalidOperand("unadmitted src_tf in ColorShaderKey"));
    }
    if !is_admitted_tf(key.dst_tf) {
        return Err(CompileError::InvalidOperand("unadmitted dst_tf in ColorShaderKey"));
    }
    if key.alpha_mode > ALPHA_STRAIGHT {
        return Err(CompileError::InvalidOperand("unadmitted alpha_mode in ColorShaderKey"));
    }

    let mut b = IrBuilder::new(ShaderStage::Ps {
        user_sgpr_count: 14,
        num_params: 1,
        col_format_fp16_packed: true,
    });

    let primary_desc = b.pinned_sgroup(0, 8);
    let samp_desc = b.pinned_sgroup(8, 4);
    let ubo_ptr = b.pinned_sgroup(12, 2);

    // Stage 1: Mask (only when key.has_mask == true). Keep u/v and color loads after discard_if
    // so regalloc never extends color/sampling intervals across mask If..EndIf blocks.
    let coverage = if key.has_mask {
        let lx = b.interp_param(0, 2);
        let ly = b.interp_param(0, 3);

        let outer_rect = load_vec4_from_ubo(&mut b, ubo_ptr, 0);
        let inner_rect = load_vec4_from_ubo(&mut b, ubo_ptr, 16);
        let radii_powers = load_vec4_from_ubo(&mut b, ubo_ptr, 32);
        let s_clip_mode = b.sload32(ubo_ptr, 64);

        let zero = b.vconst_f32(0.0);
        let one = b.vconst_f32(1.0);
        let u_one = b.vconst_u32(1);
        let u_two = b.vconst_u32(2);
        let u_three = b.vconst_u32(3);
        let u_four = b.vconst_u32(4);

        let v_mode = b.vfrom_s(s_clip_mode);
        let is_m1 = b.vcmp_u32(CmpOp::Eq, v_mode, u_one);
        let is_m2 = b.vcmp_u32(CmpOp::Eq, v_mode, u_two);
        let is_m3 = b.vcmp_u32(CmpOp::Eq, v_mode, u_three);
        let is_m4 = b.vcmp_u32(CmpOp::Eq, v_mode, u_four);

        let in_outer = emit_point_in_rect(&mut b, lx, ly, outer_rect);
        let grow = b.vselect(is_m4, one, zero);
        let m1_or_m2 = b.pred_or(is_m1, is_m2);
        let m3_or_m4 = b.pred_or(is_m3, is_m4);
        let m34_in_outer = b.pred_and(m3_or_m4, in_outer);
        let need_outer = b.pred_or(m1_or_m2, m34_in_outer);

        let init_cov = b.vselect(is_m4, zero, one);
        let cov = b.new_mut_vval(init_cov);

        b.if_(need_outer);
        let outer_cov = emit_rounded_rect_coverage_grown(
            &mut b,
            lx,
            ly,
            outer_rect,
            radii_powers[0],
            radii_powers[1],
            grow,
        );
        b.vassign(cov, outer_cov);
        b.end_if();

        b.if_(is_m2);
        let inner_cov = emit_rounded_rect_coverage(
            &mut b,
            lx,
            ly,
            inner_rect,
            radii_powers[2],
            radii_powers[3],
        );
        let inv_inner = b.vsub_f32(one, inner_cov);
        let ring_cov = b.vmul_f32(cov, inv_inner);
        b.vassign(cov, ring_cov);
        b.end_if();

        let dead = b.vcmp_f32(CmpOp::Le, cov, zero);
        b.discard_if(dead);
        Some(cov)
    } else {
        None
    };

    // Stage 2: Sampling (after mask discard_if)
    let u = b.interp_param(0, 0);
    let v = b.interp_param(0, 1);

    let (mut rgb, a) = if key.has_yuv {
        let luma_uv = b.vgroup_from(&[u, v]);
        let y_grp = b.image_sample_lz(luma_uv, primary_desc, samp_desc, 0x1);
        let y = b.vgroup_lane(y_grp, 0);

        let yuv_size_site = load_vec4_from_ubo(&mut b, ubo_ptr, 256);
        let half = b.vconst_f32(0.5);
        let one = b.vconst_f32(1.0);
        let u_scaled = b.vmul_f32(u, yuv_size_site[0]);
        let v_scaled = b.vmul_f32(v, yuv_size_site[1]);
        let luma_x = b.vsub_f32(u_scaled, half);
        let luma_y = b.vsub_f32(v_scaled, half);
        let luma_x_shifted = b.vsub_f32(luma_x, yuv_size_site[2]);
        let luma_y_shifted = b.vsub_f32(luma_y, yuv_size_site[3]);
        let chroma_x = b.vmul_f32(luma_x_shifted, half);
        let chroma_y = b.vmul_f32(luma_y_shifted, half);
        let half_w = b.vmul_f32(yuv_size_site[0], half);
        let half_h = b.vmul_f32(yuv_size_site[1], half);
        let chroma_w = b.vmax_f32(half_w, one);
        let chroma_h = b.vmax_f32(half_h, one);
        let chroma_x_off = b.vadd_f32(chroma_x, half);
        let chroma_y_off = b.vadd_f32(chroma_y, half);
        let chroma_u = b.div_f32(chroma_x_off, chroma_w);
        let chroma_v = b.div_f32(chroma_y_off, chroma_h);

        let chroma_desc = b.sload_group(ubo_ptr, 320, 8);
        let chroma_uv = b.vgroup_from(&[chroma_u, chroma_v]);
        let cbcr_grp = b.image_sample_lz(chroma_uv, chroma_desc, samp_desc, 0x3);
        let cb = b.vgroup_lane(cbcr_grp, 0);
        let cr = b.vgroup_lane(cbcr_grp, 1);

        let yuv_sample = [y, cb, cr, one];
        let row0 = load_vec4_from_ubo(&mut b, ubo_ptr, 272);
        let r = b.dot4(row0, yuv_sample);
        let row1 = load_vec4_from_ubo(&mut b, ubo_ptr, 288);
        let g = b.dot4(row1, yuv_sample);
        let row2 = load_vec4_from_ubo(&mut b, ubo_ptr, 304);
        let bl = b.dot4(row2, yuv_sample);
        ([r, g, bl], one)
    } else {
        let uv = b.vgroup_from(&[u, v]);
        let rgba = b.image_sample_lz(uv, primary_desc, samp_desc, 0xF);
        let r = b.vgroup_lane(rgba, 0);
        let g = b.vgroup_lane(rgba, 1);
        let bl = b.vgroup_lane(rgba, 2);
        let a = b.vgroup_lane(rgba, 3);
        ([r, g, bl], a)
    };

    // Stage 3: Color pipeline
    let needs_color_path = key.src_tf != key.dst_tf
        || key.tf_differs
        || key.has_matrix
        || key.alpha_mode != ALPHA_PREMUL_ELECTRICAL
        || key.tonemap;

    if needs_color_path {
        if key.alpha_mode == ALPHA_PREMUL_ELECTRICAL {
            let eps = b.vconst_f32(COLOR_ALPHA_EPS);
            let safe_a = b.vmax_f32(a, eps);
            rgb = [b.div_f32(rgb[0], safe_a), b.div_f32(rgb[1], safe_a), b.div_f32(rgb[2], safe_a)];
        }

        rgb = emit_decode_tf(&mut b, key.src_tf, rgb, ubo_ptr);

        if key.alpha_mode == ALPHA_PREMUL_OPTICAL {
            let eps = b.vconst_f32(COLOR_ALPHA_EPS);
            let safe_a = b.vmax_f32(a, eps);
            rgb = [b.div_f32(rgb[0], safe_a), b.div_f32(rgb[1], safe_a), b.div_f32(rgb[2], safe_a)];
        }

        if key.has_matrix {
            let one = b.vconst_f32(1.0);
            let input = [rgb[0], rgb[1], rgb[2], one];
            let row0 = load_vec4_from_ubo(&mut b, ubo_ptr, 80);
            let r = b.dot4(row0, input);
            let row1 = load_vec4_from_ubo(&mut b, ubo_ptr, 96);
            let g = b.dot4(row1, input);
            let row2 = load_vec4_from_ubo(&mut b, ubo_ptr, 112);
            let bl = b.dot4(row2, input);
            rgb = [r, g, bl];
        }

        if key.tonemap {
            rgb = emit_tonemap_ictcp(&mut b, rgb, ubo_ptr);
        }

        rgb = emit_encode_tf(&mut b, key.dst_tf, rgb, ubo_ptr);

        rgb = [b.vmul_f32(rgb[0], a), b.vmul_f32(rgb[1], a), b.vmul_f32(rgb[2], a)];
    }

    // Stage 4: Window opacity & coverage
    let alpha = load_f32_from_ubo(&mut b, ubo_ptr, 48);
    let scale = match coverage {
        Some(cov) => b.vmul_f32(alpha, cov),
        None => alpha,
    };
    let out_r = b.vmul_f32(rgb[0], scale);
    let out_g = b.vmul_f32(rgb[1], scale);
    let out_b = b.vmul_f32(rgb[2], scale);
    let out_a = b.vmul_f32(a, scale);
    b.export_mrt0([out_r, out_g, out_b, out_a]);

    compile_shader(&b.finish())
}

/// On-demand cache of compiled and GPU-uploaded [`ColorShaderKey`] shaders.
pub struct ColorShaderCache {
    device: Rc<AmdGpuDevice>,
    shaders: HashMap<ColorShaderKey, Rc<GpuShader>>,
}

impl ColorShaderCache {
    pub fn new(device: Rc<AmdGpuDevice>) -> Self {
        Self { device, shaders: HashMap::new() }
    }

    pub fn get_or_compile(&mut self, key: ColorShaderKey) -> Result<Rc<GpuShader>, String> {
        if let Some(shader) = self.shaders.get(&key) {
            return Ok(Rc::clone(shader));
        }
        let compiled = build_color_texture_ps(key)
            .map_err(|err| format!("failed to compile color shader {key:?}: {err:?}"))?;
        let gpu_shader = Rc::new(GpuShader::upload(&self.device, &compiled)?);
        self.shaders.insert(key, Rc::clone(&gpu_shader));
        Ok(gpu_shader)
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::render::{
            amdgpu::open_test_navi31, amdgpu_isa::disassemble_gfx1100,
            color_pipeline::YUV_BT709_LIMITED_8,
        },
    };

    const ALL_11_TFS: [u32; 11] = [
        TF_BT1886,
        TF_GAMMA22,
        TF_GAMMA28,
        TF_ST240,
        TF_EXT_LINEAR,
        TF_LOG100,
        TF_LOG316,
        TF_ST2084_PQ,
        TF_ST428,
        TF_COMPOUND_POWER_2_4,
        TF_POWER,
    ];

    #[test]
    fn color_uniforms_layout_and_key_validation() {
        assert_eq!(core::mem::offset_of!(ColorTexturePsUniforms, outer_rect), 0);
        assert_eq!(core::mem::offset_of!(ColorTexturePsUniforms, inner_rect), 16);
        assert_eq!(core::mem::offset_of!(ColorTexturePsUniforms, radii_powers), 32);
        assert_eq!(core::mem::offset_of!(ColorTexturePsUniforms, alpha_tonemap_peak_pad), 48);
        assert_eq!(core::mem::offset_of!(ColorTexturePsUniforms, clip_mode_pad), 64);
        assert_eq!(core::mem::offset_of!(ColorTexturePsUniforms, color_matrix), 80);
        assert_eq!(core::mem::offset_of!(ColorTexturePsUniforms, tf_params), 128);
        assert_eq!(core::mem::offset_of!(ColorTexturePsUniforms, tonemap_params), 144);
        assert_eq!(core::mem::offset_of!(ColorTexturePsUniforms, tonemap_to_lms), 160);
        assert_eq!(core::mem::offset_of!(ColorTexturePsUniforms, tonemap_from_lms), 208);
        assert_eq!(core::mem::offset_of!(ColorTexturePsUniforms, yuv_size_site), 256);
        assert_eq!(core::mem::offset_of!(ColorTexturePsUniforms, yuv_rows), 272);
        assert_eq!(core::mem::offset_of!(ColorTexturePsUniforms, chroma_img_rsrc), 320);

        let u = ColorTexturePsUniforms {
            outer_rect: [1.0, 2.0, 3.0, 4.0],
            inner_rect: [5.0, 6.0, 7.0, 8.0],
            radii_powers: [9.0, 10.0, 11.0, 12.0],
            alpha_tonemap_peak_pad: [0.5, 800.0, 0.0, 0.0],
            clip_mode_pad: [3, 0, 0, 0],
            color_matrix: [[1.0; 4], [2.0; 4], [3.0; 4]],
            tf_params: [0.01, 0.02, 1.8, 2.4],
            tonemap_params: [1000.0, 203.0, 0.2, 203.0],
            tonemap_to_lms: [[4.0; 4], [5.0; 4], [6.0; 4]],
            tonemap_from_lms: [[7.0; 4], [8.0; 4], [9.0; 4]],
            yuv_size_site: [1920.0, 1080.0, 0.0, 0.5],
            yuv_rows: [[10.0; 4], [11.0; 4], [12.0; 4]],
            chroma_img_rsrc: [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88],
        };
        let bytes = u.to_le_bytes();
        assert_eq!(u32::from_le_bytes(bytes[64..68].try_into().unwrap()), 3);
        assert_eq!(f32::from_le_bytes(bytes[136..140].try_into().unwrap()), 1.8);
        assert_eq!(u32::from_le_bytes(bytes[348..352].try_into().unwrap()), 0x88);

        let mut bad = TexturePipelineKey::identity();
        bad.src_tf = 99;
        assert!(ColorShaderKey::from_pipeline_key(bad, false).is_err());
        assert!(build_color_texture_ps(ColorShaderKey {
            src_tf: 99,
            dst_tf: TF_GAMMA22,
            tf_differs: false,
            has_matrix: false,
            alpha_mode: ALPHA_PREMUL_ELECTRICAL,
            has_yuv: false,
            tonemap: false,
            has_mask: false,
        })
        .is_err());
        assert!(build_color_texture_ps(ColorShaderKey {
            src_tf: TF_GAMMA22,
            dst_tf: TF_GAMMA22,
            tf_differs: false,
            has_matrix: false,
            alpha_mode: 3,
            has_yuv: false,
            tonemap: false,
            has_mask: false,
        })
        .is_err());

        let mut yuv_pk = TexturePipelineKey::identity();
        yuv_pk.yuv_mode = YUV_BT709_LIMITED_8;
        let yuv_ck = ColorShaderKey::from_pipeline_key(yuv_pk, true).unwrap();
        assert!(yuv_ck.has_yuv);
        assert!(yuv_ck.has_mask);
    }

    #[test]
    fn all_11_tfs_yuv_tonemap_and_heaviest_color_shader_compile_and_disassemble() {
        let mut keys = Vec::new();
        for &tf in &ALL_11_TFS {
            keys.push((
                format!("decode_tf_{tf}"),
                ColorShaderKey {
                    src_tf: tf,
                    dst_tf: TF_EXT_LINEAR,
                    tf_differs: tf != TF_EXT_LINEAR,
                    has_matrix: false,
                    alpha_mode: ALPHA_PREMUL_ELECTRICAL,
                    has_yuv: false,
                    tonemap: false,
                    has_mask: false,
                },
            ));
            keys.push((
                format!("encode_tf_{tf}"),
                ColorShaderKey {
                    src_tf: TF_EXT_LINEAR,
                    dst_tf: tf,
                    tf_differs: tf != TF_EXT_LINEAR,
                    has_matrix: false,
                    alpha_mode: ALPHA_PREMUL_ELECTRICAL,
                    has_yuv: false,
                    tonemap: false,
                    has_mask: false,
                },
            ));
        }
        for alpha_mode in [ALPHA_PREMUL_ELECTRICAL, ALPHA_PREMUL_OPTICAL, ALPHA_STRAIGHT] {
            keys.push((
                format!("alpha_mode_{alpha_mode}"),
                ColorShaderKey {
                    src_tf: TF_GAMMA22,
                    dst_tf: TF_GAMMA22,
                    tf_differs: false,
                    has_matrix: false,
                    alpha_mode,
                    has_yuv: false,
                    tonemap: false,
                    has_mask: false,
                },
            ));
        }
        keys.push((
            "yuv_only".to_string(),
            ColorShaderKey {
                src_tf: TF_GAMMA22,
                dst_tf: TF_GAMMA22,
                tf_differs: false,
                has_matrix: false,
                alpha_mode: ALPHA_PREMUL_ELECTRICAL,
                has_yuv: true,
                tonemap: false,
                has_mask: false,
            },
        ));
        keys.push((
            "heaviest_combined".to_string(),
            ColorShaderKey {
                src_tf: TF_ST2084_PQ,
                dst_tf: TF_BT1886,
                tf_differs: true,
                has_matrix: true,
                alpha_mode: ALPHA_PREMUL_OPTICAL,
                has_yuv: true,
                tonemap: true,
                has_mask: true,
            },
        ));

        let mut llvm_mc_checked = false;
        for (name, key) in keys {
            let shader = build_color_texture_ps(key)
                .unwrap_or_else(|e| panic!("failed to compile {name}: {e:?}"));
            assert!(shader.num_vgprs <= 256, "{name} num_vgprs {} exceeds 256", shader.num_vgprs);
            assert!(shader.num_sgprs <= 106, "{name} num_sgprs {} exceeds 106", shader.num_sgprs);
            assert_eq!(shader.uses_discard, key.has_mask, "{name} uses_discard");
            assert_eq!(shader.num_params, 1, "{name} num_params");
            assert!(matches!(
                shader.stage,
                ShaderStage::Ps {
                    user_sgpr_count: 14,
                    num_params: 1,
                    col_format_fp16_packed: true,
                }
            ));

            if name == "heaviest_combined" {
                eprintln!(
                    "heaviest_combined: num_vgprs={}, num_sgprs={}, dwords={}",
                    shader.num_vgprs,
                    shader.num_sgprs,
                    shader.code.len()
                );
            }

            if let Some(disasm) = disassemble_gfx1100(&shader.code) {
                llvm_mc_checked = true;
                assert!(
                    disasm.trim_end().ends_with("s_endpgm"),
                    "{name} missing trailing s_endpgm:\n{disasm}"
                );
                assert!(disasm.contains("image_sample_lz"), "{name} missing image_sample_lz");
                assert!(disasm.contains("exp mrt0"), "{name} missing exp mrt0");
                if key.has_yuv {
                    assert_eq!(
                        disasm.matches("image_sample_lz").count(),
                        2,
                        "{name} expected 2 image_sample_lz instructions:\n{disasm}"
                    );
                }
                if key.has_mask {
                    let has_discard = disasm.contains("exp mrt0 off, off, off, off done")
                        || disasm.contains("exp mrt0, off, off, off, off done");
                    assert!(has_discard, "{name} missing discard epilogue:\n{disasm}");
                }
            }
        }
        if !llvm_mc_checked {
            eprintln!("skipping llvm-mc verification: llvm-mc not found in PATH");
        }
    }

    #[test]
    fn live_color_shader_cache_uploads_and_deduplicates_on_navi31() {
        let Some(dev) = open_test_navi31() else {
            return;
        };
        let mut cache = ColorShaderCache::new(dev);
        let key = ColorShaderKey {
            src_tf: TF_ST2084_PQ,
            dst_tf: TF_BT1886,
            tf_differs: true,
            has_matrix: true,
            alpha_mode: ALPHA_PREMUL_OPTICAL,
            has_yuv: true,
            tonemap: true,
            has_mask: true,
        };
        let first = cache
            .get_or_compile(key)
            .expect("compile and upload color shader");
        let second = cache
            .get_or_compile(key)
            .expect("cache hit for color shader");
        assert!(Rc::ptr_eq(&first, &second));
        assert_ne!(first.va(), 0);
        assert!(first.uses_discard());
        assert_eq!(first.num_params(), 1);
        assert!(first.col_format_fp16_packed());
    }
}
