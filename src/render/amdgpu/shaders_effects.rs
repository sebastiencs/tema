//! Pure-Rust GFX1100 Wave32 visual-effect pixel shaders (superellipse rounded-rect
//! masks, angled-gradient borders, superellipse shadows, dim overlays, and Dual
//! Kawase pyramid blur) and their 16-byte aligned uniform serializers.

#![allow(dead_code)]

use std::{collections::HashMap, rc::Rc};

use crate::{
    config::SupersampleFilter,
    render::{
        amdgpu::{
            device::AmdGpuDevice,
            pipeline::GpuShader,
            shaders_color::{emit_encode_tf_at_offsets, is_admitted_tf},
        },
        amdgpu_isa::{
            ir::{CmpOp, IrBuilder, Pred, SGroup, ShaderStage, VVal},
            lower::{compile_shader, CompiledShader},
            regalloc::CompileError,
        },
    },
};

fn write_f32x4_slices(out: &mut [u8], vecs: &[[f32; 4]]) {
    for (vec_idx, vec) in vecs.iter().enumerate() {
        for (lane_idx, &val) in vec.iter().enumerate() {
            let off = (vec_idx * 4 + lane_idx) * 4;
            out[off..off + 4].copy_from_slice(&val.to_le_bytes());
        }
    }
}

/// Uniforms for `build_masked_texture_ps` (`TextureMask` modes 0..=4), 80 bytes.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug)]
pub struct MaskedTexturePsUniforms {
    /// Offset 0: `[x, y, w, h]`
    pub outer_rect: [f32; 4],
    /// Offset 16: `[x, y, w, h]`
    pub inner_rect: [f32; 4],
    /// Offset 32: `[outer_radius, outer_power, inner_radius, inner_power]`
    pub radii_powers: [f32; 4],
    /// Offset 48: `[alpha, 0.0, 0.0, 0.0]`
    pub params: [f32; 4],
    /// Offset 64: `[clip_mode, 0, 0, 0]` (`clip_mode` in `0..=4`)
    pub clip_mode_pad: [u32; 4],
}
const _: () = assert!(core::mem::size_of::<MaskedTexturePsUniforms>() == 80);

impl MaskedTexturePsUniforms {
    pub fn to_le_bytes(&self) -> [u8; 80] {
        let mut out = [0u8; 80];
        write_f32x4_slices(
            &mut out[..64],
            &[self.outer_rect, self.inner_rect, self.radii_powers, self.params],
        );
        for (lane_idx, &val) in self.clip_mode_pad.iter().enumerate() {
            let off = 64 + lane_idx * 4;
            out[off..off + 4].copy_from_slice(&val.to_le_bytes());
        }
        out
    }
}

/// Uniforms for `build_border_ps`, 112 bytes.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug)]
pub struct BorderPsUniforms {
    /// Offset 0: `[x, y, w, h]`
    pub outer_rect: [f32; 4],
    /// Offset 16: `[x, y, w, h]`
    pub inner_rect: [f32; 4],
    /// Offset 32: `[outer_radius, outer_power, inner_radius, inner_power]`
    pub radii_powers: [f32; 4],
    /// Offset 48: premultiplied RGBA
    pub gradient_start: [f32; 4],
    /// Offset 64: premultiplied RGBA
    pub gradient_end: [f32; 4],
    /// Offset 80: `[item_w.max(1.0), item_h.max(1.0), angle_rad.cos(), angle_rad.sin()]`
    pub item_and_dir: [f32; 4],
    /// Offset 96: `[alpha, 0.0, 0.0, 0.0]`
    pub alpha_pad: [f32; 4],
}
const _: () = assert!(core::mem::size_of::<BorderPsUniforms>() == 112);

impl BorderPsUniforms {
    pub fn to_le_bytes(&self) -> [u8; 112] {
        let mut out = [0u8; 112];
        write_f32x4_slices(
            &mut out,
            &[
                self.outer_rect,
                self.inner_rect,
                self.radii_powers,
                self.gradient_start,
                self.gradient_end,
                self.item_and_dir,
                self.alpha_pad,
            ],
        );
        out
    }
}

/// Uniforms for `build_shadow_ps`, 48 bytes.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug)]
pub struct ShadowPsUniforms {
    /// Offset 0: `[x, y, w, h]`
    pub inner_rect: [f32; 4],
    /// Offset 16: premultiplied & coverage-scaled RGBA
    pub shadow_color: [f32; 4],
    /// Offset 32: `[corner_radius, rounding_power, shadow_range, shadow_power]`
    pub params: [f32; 4],
}
const _: () = assert!(core::mem::size_of::<ShadowPsUniforms>() == 48);

impl ShadowPsUniforms {
    pub fn to_le_bytes(&self) -> [u8; 48] {
        let mut out = [0u8; 48];
        write_f32x4_slices(&mut out, &[self.inner_rect, self.shadow_color, self.params]);
        out
    }
}

/// Uniforms for `build_dim_ps`, 32 bytes.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug)]
pub struct DimPsUniforms {
    /// Offset 0: `[0.0, 0.0, w, h]`
    pub outer_rect: [f32; 4],
    /// Offset 16: `[corner_radius, rounding_power, alpha, grow_px]`
    pub params: [f32; 4],
}
const _: () = assert!(core::mem::size_of::<DimPsUniforms>() == 32);

impl DimPsUniforms {
    pub fn to_le_bytes(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        write_f32x4_slices(&mut out, &[self.outer_rect, self.params]);
        out
    }
}

/// Uniforms for `build_kawase_down_ps` and `build_kawase_up_ps`, 16 bytes.
/// `scaled_halfpixel = [halfpixel_x * offset, halfpixel_y * offset, 0.0, 0.0]`.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug)]
pub struct KawasePsUniforms {
    pub scaled_halfpixel: [f32; 4],
}
const _: () = assert!(core::mem::size_of::<KawasePsUniforms>() == 16);

impl KawasePsUniforms {
    pub fn to_le_bytes(&self) -> [u8; 16] {
        let mut out = [0u8; 16];
        write_f32x4_slices(&mut out, &[self.scaled_halfpixel]);
        out
    }
}

/// Uniform buffer for the 2-pass separable linear-light downsample PS (`#[repr(C, align(16))]`, 32 bytes).
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug)]
pub(super) struct DownsamplePsUniforms {
    /// `[src_width, src_height]` in pixels (offsets 0, 4).
    pub src_size: [f32; 2],
    /// `[dst_width, dst_height]` in pixels (offsets 8, 12).
    pub dst_size: [f32; 2],
    /// `[1.0, 0.0]` for H pass, `[0.0, 1.0]` for V pass (offsets 16, 20).
    pub axis: [f32; 2],
    /// Parameterized `TF_BT1886` `lb / lw` (offset 24) and `TF_POWER` exponent (offset 28).
    pub dst_bt1886_lb_over_lw: f32,
    pub dst_power_exponent: f32,
}

const _: () = assert!(core::mem::size_of::<DownsamplePsUniforms>() == 32);

impl DownsamplePsUniforms {
    pub(super) fn to_le_bytes(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        out[0..4].copy_from_slice(&self.src_size[0].to_le_bytes());
        out[4..8].copy_from_slice(&self.src_size[1].to_le_bytes());
        out[8..12].copy_from_slice(&self.dst_size[0].to_le_bytes());
        out[12..16].copy_from_slice(&self.dst_size[1].to_le_bytes());
        out[16..20].copy_from_slice(&self.axis[0].to_le_bytes());
        out[20..24].copy_from_slice(&self.axis[1].to_le_bytes());
        out[24..28].copy_from_slice(&self.dst_bt1886_lb_over_lw.to_le_bytes());
        out[28..32].copy_from_slice(&self.dst_power_exponent.to_le_bytes());
        out
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct DownsampleShaderKey {
    pub filter: SupersampleFilter,
    /// `None` for Pass 1 (H pass, stays linear); `Some(tf_id)` for Pass 2 (V pass + encode_tf).
    pub encode_tf: Option<u32>,
}

impl std::hash::Hash for DownsampleShaderKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let tag: u8 = match self.filter {
            SupersampleFilter::Catmull => 0,
            SupersampleFilter::Lanczos2 => 1,
            SupersampleFilter::Mitchell => 2,
        };
        tag.hash(state);
        self.encode_tf.hash(state);
    }
}

/// On-demand cache of compiled and GPU-uploaded [`DownsampleShaderKey`] pixel shaders.
pub(super) struct DownsampleShaderCache {
    device: Rc<AmdGpuDevice>,
    shaders: HashMap<DownsampleShaderKey, Rc<GpuShader>>,
}

impl DownsampleShaderCache {
    pub(super) fn new(device: Rc<AmdGpuDevice>) -> Self {
        Self { device, shaders: HashMap::new() }
    }

    pub(super) fn get_or_compile(
        &mut self,
        key: DownsampleShaderKey,
    ) -> Result<Rc<GpuShader>, String> {
        if let Some(shader) = self.shaders.get(&key) {
            return Ok(Rc::clone(shader));
        }
        let compiled = build_downsample_ps(key)?;
        let gpu_shader = Rc::new(GpuShader::upload(&self.device, &compiled)?);
        self.shaders.insert(key, Rc::clone(&gpu_shader));
        Ok(gpu_shader)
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

/// Signed distance from `(px, py)` to superellipse rounded rectangle `rect` (`[x, y, w, h]`),
/// matching `src/render/shaders_common/rounded_rect.glsl::roundedRectDistance`.
pub fn emit_rounded_rect_distance(
    b: &mut IrBuilder,
    px: VVal,
    py: VVal,
    rect: [VVal; 4],
    radius: VVal,
    power: VVal,
) -> VVal {
    let zero = b.vconst_f32(0.0);
    let half = b.vconst_f32(0.5);
    let one = b.vconst_f32(1.0);
    let eps_power = b.vconst_f32(0.0001);
    let eps_norm = b.vconst_f32(1e-30);

    let half_x = b.vmul_f32(rect[2], half);
    let half_y = b.vmul_f32(rect[3], half);
    let min_half = b.vmin_f32(half_x, half_y);
    let r = b.clamp_f32(radius, zero, min_half);

    let center_x = b.vadd_f32(rect[0], half_x);
    let center_y = b.vadd_f32(rect[1], half_y);
    let dx_center = b.vsub_f32(px, center_x);
    let dy_center = b.vsub_f32(py, center_y);
    let abs_dx = b.vabs_f32(dx_center);
    let abs_dy = b.vabs_f32(dy_center);
    let inner_half_x = b.vsub_f32(half_x, r);
    let inner_half_y = b.vsub_f32(half_y, r);
    let qx = b.vsub_f32(abs_dx, inner_half_x);
    let qy = b.vsub_f32(abs_dy, inner_half_y);

    let max_q = b.vmax_f32(qx, qy);
    let edge_dist = b.vsub_f32(max_q, r);
    let result = b.new_mut_vval(edge_dist);

    let r_pos = b.vcmp_f32(CmpOp::Gt, r, zero);
    let qx_pos = b.vcmp_f32(CmpOp::Gt, qx, zero);
    let qy_pos = b.vcmp_f32(CmpOp::Gt, qy, zero);
    let q_pos = b.pred_and(qx_pos, qy_pos);
    let in_corner = b.pred_and(r_pos, q_pos);

    b.if_(in_corner);
    let p = b.vmax_f32(power, eps_power);
    let inv_p = b.div_f32(one, p);
    let qx_p = b.pow_safe(qx, p);
    let qy_p = b.pow_safe(qy, p);
    let sum_p = b.vadd_f32(qx_p, qy_p);
    let n = b.pow_safe(sum_p, inv_p);
    let n_safe = b.vmax_f32(n, eps_norm);
    let pm1 = b.vsub_f32(p, one);
    let qx_norm = b.div_f32(qx, n_safe);
    let qy_norm = b.div_f32(qy, n_safe);
    let gx = b.pow_safe(qx_norm, pm1);
    let gy = b.pow_safe(qy_norm, pm1);
    let g_len_raw = b.length2([gx, gy]);
    let grad_len = b.vmax_f32(g_len_raw, eps_power);
    let excess = b.vsub_f32(n, r);
    let corner_dist = b.div_f32(excess, grad_len);
    b.vassign(result, corner_dist);
    b.end_if();

    result
}

/// Pixel coverage inside a superellipse rounded rectangle grown outward by `grow` pixels,
/// matching `src/render/shaders_common/rounded_rect.glsl::roundedRectCoverageGrown`.
pub fn emit_rounded_rect_coverage_grown(
    b: &mut IrBuilder,
    px: VVal,
    py: VVal,
    rect: [VVal; 4],
    radius: VVal,
    power: VVal,
    grow: VVal,
) -> VVal {
    let zero = b.vconst_f32(0.0);
    let half = b.vconst_f32(0.5);
    let one = b.vconst_f32(1.0);
    let lo_snap = b.vconst_f32(0.001);
    let hi_snap = b.vconst_f32(0.999);

    let raw_dist = emit_rounded_rect_distance(b, px, py, rect, radius, power);
    let dist = b.vsub_f32(raw_dist, grow);
    let raw_cov = b.vsub_f32(half, dist);
    let cov = b.vclamp01_f32(raw_cov);
    let is_lo = b.vcmp_f32(CmpOp::Lt, cov, lo_snap);
    let is_hi = b.vcmp_f32(CmpOp::Gt, cov, hi_snap);
    let hi_snapped = b.vselect(is_hi, one, cov);
    b.vselect(is_lo, zero, hi_snapped)
}

/// Pixel coverage inside a superellipse rounded rectangle (`grow = 0.0`),
/// matching `src/render/shaders_common/rounded_rect.glsl::roundedRectCoverage`.
pub fn emit_rounded_rect_coverage(
    b: &mut IrBuilder,
    px: VVal,
    py: VVal,
    rect: [VVal; 4],
    radius: VVal,
    power: VVal,
) -> VVal {
    let zero = b.vconst_f32(0.0);
    emit_rounded_rect_coverage_grown(b, px, py, rect, radius, power, zero)
}

/// Half-open point-in-rectangle predicate `[rect.x, rect.x + rect.w) x [rect.y, rect.y + rect.h)`,
/// matching `texture.frag::pointInRect`.
pub fn emit_point_in_rect(b: &mut IrBuilder, px: VVal, py: VVal, rect: [VVal; 4]) -> Pred {
    let x_end = b.vadd_f32(rect[0], rect[2]);
    let y_end = b.vadd_f32(rect[1], rect[3]);
    let ge_x0 = b.vcmp_f32(CmpOp::Ge, px, rect[0]);
    let lt_x1 = b.vcmp_f32(CmpOp::Lt, px, x_end);
    let ge_y0 = b.vcmp_f32(CmpOp::Ge, py, rect[1]);
    let lt_y1 = b.vcmp_f32(CmpOp::Lt, py, y_end);
    let in_x = b.pred_and(ge_x0, lt_x1);
    let in_y = b.pred_and(ge_y0, lt_y1);
    b.pred_and(in_x, in_y)
}

/// Builds the GFX1100 Wave32 pixel shader for masked 2D textures (`TextureMask` modes `0..=4`).
///
/// User data ABI (`user_sgpr_count = 14`, `num_params = 1`, `col_format_fp16_packed = true`):
/// - `s[0:7]`: `SQ_IMG_RSRC`
/// - `s[8:11]`: `SQ_IMG_SAMP`
/// - `s[12:13]`: 64-bit GPU VA of [`MaskedTexturePsUniforms`]
pub fn build_masked_texture_ps() -> Result<CompiledShader, CompileError> {
    let mut b = IrBuilder::new(ShaderStage::Ps {
        user_sgpr_count: 14,
        num_params: 1,
        col_format_fp16_packed: true,
    });

    let img_desc = b.pinned_sgroup(0, 8);
    let samp_desc = b.pinned_sgroup(8, 4);
    let ubo_ptr = b.pinned_sgroup(12, 2);

    let u = b.interp_param(0, 0);
    let v = b.interp_param(0, 1);
    let lx = b.interp_param(0, 2);
    let ly = b.interp_param(0, 3);

    let outer_rect = load_vec4_from_ubo(&mut b, ubo_ptr, 0);
    let inner_rect = load_vec4_from_ubo(&mut b, ubo_ptr, 16);
    let radii_powers = load_vec4_from_ubo(&mut b, ubo_ptr, 32);
    let s_alpha = b.sload32(ubo_ptr, 48);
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
    let coverage = b.new_mut_vval(init_cov);

    // Flat sequential top-level branches keep rounded-rect temporaries disjoint so VGPR usage stays low.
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
    b.vassign(coverage, outer_cov);
    b.end_if();

    b.if_(is_m2);
    let inner_cov =
        emit_rounded_rect_coverage(&mut b, lx, ly, inner_rect, radii_powers[2], radii_powers[3]);
    let inv_inner = b.vsub_f32(one, inner_cov);
    let ring_cov = b.vmul_f32(coverage, inv_inner);
    b.vassign(coverage, ring_cov);
    b.end_if();

    let dead = b.vcmp_f32(CmpOp::Le, coverage, zero);
    b.discard_if(dead);

    let coords = b.vgroup_from(&[u, v]);
    let rgba = b.image_sample_lz(coords, img_desc, samp_desc, 0xF);
    let sample_r = b.vgroup_lane(rgba, 0);
    let sample_g = b.vgroup_lane(rgba, 1);
    let sample_b = b.vgroup_lane(rgba, 2);
    let sample_a = b.vgroup_lane(rgba, 3);
    let alpha = b.vfrom_s(s_alpha);
    let scale = b.vmul_f32(alpha, coverage);
    let out_r = b.vmul_f32(sample_r, scale);
    let out_g = b.vmul_f32(sample_g, scale);
    let out_b = b.vmul_f32(sample_b, scale);
    let out_a = b.vmul_f32(sample_a, scale);
    b.export_mrt0([out_r, out_g, out_b, out_a]);

    compile_shader(&b.finish())
}

/// Builds the GFX1100 Wave32 pixel shader for angled-gradient `WindowBorder`.
///
/// User data ABI (`user_sgpr_count = 2`, `num_params = 1`, `col_format_fp16_packed = true`):
/// - `s[0:1]`: 64-bit GPU VA of [`BorderPsUniforms`]
pub fn build_border_ps() -> Result<CompiledShader, CompileError> {
    let mut b = IrBuilder::new(ShaderStage::Ps {
        user_sgpr_count: 2,
        num_params: 1,
        col_format_fp16_packed: true,
    });

    let ubo_ptr = b.pinned_sgroup(0, 2);
    let lx = b.interp_param(0, 2);
    let ly = b.interp_param(0, 3);

    let outer_rect = load_vec4_from_ubo(&mut b, ubo_ptr, 0);
    let inner_rect = load_vec4_from_ubo(&mut b, ubo_ptr, 16);
    let radii_powers = load_vec4_from_ubo(&mut b, ubo_ptr, 32);

    let zero = b.vconst_f32(0.0);
    let half = b.vconst_f32(0.5);
    let one = b.vconst_f32(1.0);

    let outer_cov =
        emit_rounded_rect_coverage(&mut b, lx, ly, outer_rect, radii_powers[0], radii_powers[1]);
    let inner_cov =
        emit_rounded_rect_coverage(&mut b, lx, ly, inner_rect, radii_powers[2], radii_powers[3]);
    let inv_inner = b.vsub_f32(one, inner_cov);
    let cov = b.vmul_f32(outer_cov, inv_inner);
    let dead = b.vcmp_f32(CmpOp::Le, cov, zero);
    b.discard_if(dead);

    let grad_start = load_vec4_from_ubo(&mut b, ubo_ptr, 48);
    let grad_end = load_vec4_from_ubo(&mut b, ubo_ptr, 64);
    let item_and_dir = load_vec4_from_ubo(&mut b, ubo_ptr, 80);
    let s_alpha = b.sload32(ubo_ptr, 96);
    let alpha = b.vfrom_s(s_alpha);

    let item_w = b.vmax_f32(item_and_dir[0], one);
    let item_h = b.vmax_f32(item_and_dir[1], one);
    let lx_norm = b.div_f32(lx, item_w);
    let ly_norm = b.div_f32(ly, item_h);
    let nx = b.vsub_f32(lx_norm, half);
    let ny = b.vsub_f32(ly_norm, half);
    let projected = b.dot2([nx, ny], [item_and_dir[2], item_and_dir[3]]);
    let progress_raw = b.vadd_f32(projected, half);
    let progress = b.vclamp01_f32(progress_raw);

    let scale = b.vmul_f32(alpha, cov);
    let mix_r = b.mix_f32(grad_start[0], grad_end[0], progress);
    let mix_g = b.mix_f32(grad_start[1], grad_end[1], progress);
    let mix_b = b.mix_f32(grad_start[2], grad_end[2], progress);
    let mix_a = b.mix_f32(grad_start[3], grad_end[3], progress);
    let out_r = b.vmul_f32(mix_r, scale);
    let out_g = b.vmul_f32(mix_g, scale);
    let out_b = b.vmul_f32(mix_b, scale);
    let out_a = b.vmul_f32(mix_a, scale);
    b.export_mrt0([out_r, out_g, out_b, out_a]);

    compile_shader(&b.finish())
}

/// Builds the GFX1100 Wave32 pixel shader for superellipse `WindowShadow`.
///
/// User data ABI (`user_sgpr_count = 2`, `num_params = 1`, `col_format_fp16_packed = true`):
/// - `s[0:1]`: 64-bit GPU VA of [`ShadowPsUniforms`]
pub fn build_shadow_ps() -> Result<CompiledShader, CompileError> {
    let mut b = IrBuilder::new(ShaderStage::Ps {
        user_sgpr_count: 2,
        num_params: 1,
        col_format_fp16_packed: true,
    });

    let ubo_ptr = b.pinned_sgroup(0, 2);
    let lx = b.interp_param(0, 2);
    let ly = b.interp_param(0, 3);

    let inner_rect = load_vec4_from_ubo(&mut b, ubo_ptr, 0);
    let shadow_color = load_vec4_from_ubo(&mut b, ubo_ptr, 16);
    let params = load_vec4_from_ubo(&mut b, ubo_ptr, 32);

    let zero = b.vconst_f32(0.0);
    let half = b.vconst_f32(0.5);
    let one = b.vconst_f32(1.0);
    let eps_power = b.vconst_f32(0.0001);

    let min_side = b.vmin_f32(inner_rect[2], inner_rect[3]);
    let min_side_half = b.vmul_f32(min_side, half);
    let r = b.vmin_f32(params[0], min_side_half);
    let p = b.vmax_f32(params[1], eps_power);
    let shadow_range = params[2];
    let shadow_power = params[3];

    let win_cov = emit_rounded_rect_coverage(&mut b, lx, ly, inner_rect, r, p);
    let inside_window = b.vcmp_f32(CmpOp::Ge, win_cov, one);
    b.discard_if(inside_window);

    let rect_right = b.vadd_f32(inner_rect[0], inner_rect[2]);
    let rect_bottom = b.vadd_f32(inner_rect[1], inner_rect[3]);
    let left = b.vadd_f32(inner_rect[0], r);
    let top = b.vadd_f32(inner_rect[1], r);
    let right = b.vsub_f32(rect_right, r);
    let bottom = b.vsub_f32(rect_bottom, r);

    let is_lt_x = b.vcmp_f32(CmpOp::Lt, lx, inner_rect[0]);
    let is_ge_right = b.vcmp_f32(CmpOp::Ge, lx, rect_right);
    let is_lt_y = b.vcmp_f32(CmpOp::Lt, ly, inner_rect[1]);
    let is_ge_bottom = b.vcmp_f32(CmpOp::Ge, ly, rect_bottom);

    let d_left = b.vsub_f32(inner_rect[0], lx);
    let d_right = b.vsub_f32(lx, rect_right);
    let d_top = b.vsub_f32(inner_rect[1], ly);
    let d_bottom = b.vsub_f32(ly, rect_bottom);
    let edge_bottom = b.vselect(is_ge_bottom, d_bottom, zero);
    let edge_top = b.vselect(is_lt_y, d_top, edge_bottom);
    let edge_right = b.vselect(is_ge_right, d_right, edge_top);
    let edge_d = b.vselect(is_lt_x, d_left, edge_right);

    let dist_to_window = b.new_mut_vval(edge_d);

    let lt_left = b.vcmp_f32(CmpOp::Lt, lx, left);
    let ge_right = b.vcmp_f32(CmpOp::Ge, lx, right);
    let lt_top = b.vcmp_f32(CmpOp::Lt, ly, top);
    let ge_bottom = b.vcmp_f32(CmpOp::Ge, ly, bottom);
    let in_corner_x = b.pred_or(lt_left, ge_right);
    let in_corner_y = b.pred_or(lt_top, ge_bottom);
    let in_corner = b.pred_and(in_corner_x, in_corner_y);

    b.if_(in_corner);
    let cx = b.vselect(lt_left, left, right);
    let cy = b.vselect(lt_top, top, bottom);
    let rel_x = b.vsub_f32(lx, cx);
    let rel_y = b.vsub_f32(ly, cy);
    let dx = b.vabs_f32(rel_x);
    let dy = b.vabs_f32(rel_y);
    let inv_p = b.div_f32(one, p);
    let dx_p = b.pow_safe(dx, p);
    let dy_p = b.pow_safe(dy, p);
    let sum_p = b.vadd_f32(dx_p, dy_p);
    let norm_d = b.pow_safe(sum_p, inv_p);
    let excess = b.vsub_f32(norm_d, r);
    let corner_d = b.vmax_f32(excess, zero);
    b.vassign(dist_to_window, corner_d);
    b.end_if();

    let out_of_range = b.vcmp_f32(CmpOp::Ge, dist_to_window, shadow_range);
    b.discard_if(out_of_range);

    let ratio = b.div_f32(dist_to_window, shadow_range);
    let one_minus_ratio = b.vsub_f32(one, ratio);
    let falloff_base = b.vmax_f32(one_minus_ratio, zero);
    let falloff = b.pow_safe(falloff_base, shadow_power);
    let inv_win_cov = b.vsub_f32(one, win_cov);
    let scale = b.vmul_f32(falloff, inv_win_cov);

    let out_r = b.vmul_f32(shadow_color[0], scale);
    let out_g = b.vmul_f32(shadow_color[1], scale);
    let out_b = b.vmul_f32(shadow_color[2], scale);
    let out_a = b.vmul_f32(shadow_color[3], scale);
    b.export_mrt0([out_r, out_g, out_b, out_a]);

    compile_shader(&b.finish())
}

/// Builds the GFX1100 Wave32 pixel shader for rounded-rect `DimOverlay` and `TransparentCutout`.
///
/// User data ABI (`user_sgpr_count = 2`, `num_params = 1`, `col_format_fp16_packed = true`):
/// - `s[0:1]`: 64-bit GPU VA of [`DimPsUniforms`]
pub fn build_dim_ps() -> Result<CompiledShader, CompileError> {
    let mut b = IrBuilder::new(ShaderStage::Ps {
        user_sgpr_count: 2,
        num_params: 1,
        col_format_fp16_packed: true,
    });

    let ubo_ptr = b.pinned_sgroup(0, 2);
    let lx = b.interp_param(0, 2);
    let ly = b.interp_param(0, 3);

    let outer_rect = load_vec4_from_ubo(&mut b, ubo_ptr, 0);
    let params = load_vec4_from_ubo(&mut b, ubo_ptr, 16);

    let zero = b.vconst_f32(0.0);
    let in_rect = emit_point_in_rect(&mut b, lx, ly, outer_rect);
    let raw_cov = emit_rounded_rect_coverage_grown(
        &mut b, lx, ly, outer_rect, params[0], params[1], params[3],
    );
    let cov = b.vselect(in_rect, raw_cov, zero);
    let dead = b.vcmp_f32(CmpOp::Le, cov, zero);
    b.discard_if(dead);

    let out_a = b.vmul_f32(params[2], cov);
    b.export_mrt0([zero, zero, zero, out_a]);

    compile_shader(&b.finish())
}

/// Builds the GFX1100 Wave32 pixel shader for 5-tap Dual Kawase downsample (`blur_down.frag`).
///
/// User data ABI (`user_sgpr_count = 14`, `num_params = 1`, `col_format_fp16_packed = true`):
/// - `s[0:7]`: `SQ_IMG_RSRC`
/// - `s[8:11]`: `SQ_IMG_SAMP`
/// - `s[12:13]`: 64-bit GPU VA of [`KawasePsUniforms`]
pub fn build_kawase_down_ps() -> Result<CompiledShader, CompileError> {
    let mut b = IrBuilder::new(ShaderStage::Ps {
        user_sgpr_count: 14,
        num_params: 1,
        col_format_fp16_packed: true,
    });

    let img_desc = b.pinned_sgroup(0, 8);
    let samp_desc = b.pinned_sgroup(8, 4);
    let ubo_ptr = b.pinned_sgroup(12, 2);

    let u = b.interp_param(0, 0);
    let v = b.interp_param(0, 1);

    let s_ox = b.sload32(ubo_ptr, 0);
    let s_oy = b.sload32(ubo_ptr, 4);
    let ox = b.vfrom_s(s_ox);
    let oy = b.vfrom_s(s_oy);

    let four = b.vconst_f32(4.0);
    let scale = b.vconst_f32(0.125);

    let coords0 = b.vgroup_from(&[u, v]);
    let tap0 = b.image_sample_lz(coords0, img_desc, samp_desc, 0xF);
    let tap0_r = b.vgroup_lane(tap0, 0);
    let tap0_g = b.vgroup_lane(tap0, 1);
    let tap0_b = b.vgroup_lane(tap0, 2);
    let tap0_a = b.vgroup_lane(tap0, 3);
    let mut acc = [
        b.vmul_f32(tap0_r, four),
        b.vmul_f32(tap0_g, four),
        b.vmul_f32(tap0_b, four),
        b.vmul_f32(tap0_a, four),
    ];

    let u_minus = b.vsub_f32(u, ox);
    let u_plus = b.vadd_f32(u, ox);
    let v_minus = b.vsub_f32(v, oy);
    let v_plus = b.vadd_f32(v, oy);

    for (su, sv) in [(u_minus, v_minus), (u_plus, v_plus), (u_plus, v_minus), (u_minus, v_plus)] {
        let coords = b.vgroup_from(&[su, sv]);
        let tap = b.image_sample_lz(coords, img_desc, samp_desc, 0xF);
        for (ch, acc_ch) in acc.iter_mut().enumerate() {
            let sample_ch = b.vgroup_lane(tap, ch as u8);
            *acc_ch = b.vadd_f32(*acc_ch, sample_ch);
        }
    }

    for acc_ch in &mut acc {
        *acc_ch = b.vmul_f32(*acc_ch, scale);
    }

    b.export_mrt0(acc);

    compile_shader(&b.finish())
}

/// Builds the GFX1100 Wave32 pixel shader for 8-tap Dual Kawase upsample (`blur_up.frag`).
///
/// User data ABI (`user_sgpr_count = 14`, `num_params = 1`, `col_format_fp16_packed = true`):
/// - `s[0:7]`: `SQ_IMG_RSRC`
/// - `s[8:11]`: `SQ_IMG_SAMP`
/// - `s[12:13]`: 64-bit GPU VA of [`KawasePsUniforms`]
pub fn build_kawase_up_ps() -> Result<CompiledShader, CompileError> {
    let mut b = IrBuilder::new(ShaderStage::Ps {
        user_sgpr_count: 14,
        num_params: 1,
        col_format_fp16_packed: true,
    });

    let img_desc = b.pinned_sgroup(0, 8);
    let samp_desc = b.pinned_sgroup(8, 4);
    let ubo_ptr = b.pinned_sgroup(12, 2);

    let u = b.interp_param(0, 0);
    let v = b.interp_param(0, 1);

    let s_ox = b.sload32(ubo_ptr, 0);
    let s_oy = b.sload32(ubo_ptr, 4);
    let ox = b.vfrom_s(s_ox);
    let oy = b.vfrom_s(s_oy);

    let two = b.vconst_f32(2.0);
    let scale = b.vconst_f32(1.0 / 12.0);

    let ox2 = b.vmul_f32(ox, two);
    let oy2 = b.vmul_f32(oy, two);

    let u_minus = b.vsub_f32(u, ox);
    let u_plus = b.vadd_f32(u, ox);
    let v_minus = b.vsub_f32(v, oy);
    let v_plus = b.vadd_f32(v, oy);
    let u_minus2 = b.vsub_f32(u, ox2);
    let u_plus2 = b.vadd_f32(u, ox2);
    let v_minus2 = b.vsub_f32(v, oy2);
    let v_plus2 = b.vadd_f32(v, oy2);

    let coords0 = b.vgroup_from(&[u_minus2, v]);
    let tap0 = b.image_sample_lz(coords0, img_desc, samp_desc, 0xF);
    let mut acc = [
        b.vgroup_lane(tap0, 0),
        b.vgroup_lane(tap0, 1),
        b.vgroup_lane(tap0, 2),
        b.vgroup_lane(tap0, 3),
    ];

    for (su, sv) in [(u, v_plus2), (u_plus2, v), (u, v_minus2)] {
        let coords = b.vgroup_from(&[su, sv]);
        let tap = b.image_sample_lz(coords, img_desc, samp_desc, 0xF);
        for (ch, acc_ch) in acc.iter_mut().enumerate() {
            let sample_ch = b.vgroup_lane(tap, ch as u8);
            *acc_ch = b.vadd_f32(*acc_ch, sample_ch);
        }
    }

    for (su, sv) in [(u_minus, v_plus), (u_plus, v_plus), (u_plus, v_minus), (u_minus, v_minus)] {
        let coords = b.vgroup_from(&[su, sv]);
        let tap = b.image_sample_lz(coords, img_desc, samp_desc, 0xF);
        for (ch, acc_ch) in acc.iter_mut().enumerate() {
            let sample_ch = b.vgroup_lane(tap, ch as u8);
            *acc_ch = b.vfma_f32(sample_ch, two, *acc_ch);
        }
    }

    for acc_ch in &mut acc {
        *acc_ch = b.vmul_f32(*acc_ch, scale);
    }

    b.export_mrt0(acc);

    compile_shader(&b.finish())
}

fn emit_downsample_weight(b: &mut IrBuilder, filter: SupersampleFilter, d: VVal) -> VVal {
    let zero = b.vconst_f32(0.0);
    let one = b.vconst_f32(1.0);
    let two = b.vconst_f32(2.0);
    let lt1 = b.vcmp_f32(CmpOp::Lt, d, one);
    let lt2 = b.vcmp_f32(CmpOp::Lt, d, two);

    match filter {
        SupersampleFilter::Catmull => {
            let d2 = b.vmul_f32(d, d);
            // d < 1.0: (1.5 * d - 2.5) * d^2 + 1.0
            let k1_3 = b.vconst_f32(1.5);
            let k1_2 = b.vconst_f32(-2.5);
            let t1 = b.vfma_f32(k1_3, d, k1_2);
            let w1 = b.vfma_f32(t1, d2, one);

            // d < 2.0: ((-0.5 * d + 2.5) * d - 4.0) * d + 2.0
            let k2_3 = b.vconst_f32(-0.5);
            let k2_2 = b.vconst_f32(2.5);
            let k2_1 = b.vconst_f32(-4.0);
            let t2a = b.vfma_f32(k2_3, d, k2_2);
            let t2b = b.vfma_f32(t2a, d, k2_1);
            let w2 = b.vfma_f32(t2b, d, two);

            let w_12 = b.vselect(lt2, w2, zero);
            b.vselect(lt1, w1, w_12)
        }
        SupersampleFilter::Mitchell => {
            let d2 = b.vmul_f32(d, d);
            // d < 1.0: (7/6 * d - 2.0) * d^2 + 8/9
            let k1_3 = b.vconst_f32(7.0 / 6.0);
            let k1_2 = b.vconst_f32(-2.0);
            let k1_0 = b.vconst_f32(8.0 / 9.0);
            let t1 = b.vfma_f32(k1_3, d, k1_2);
            let w1 = b.vfma_f32(t1, d2, k1_0);

            // d < 2.0: ((-7/18 * d + 2.0) * d - 10/3) * d + 16/9
            let k2_3 = b.vconst_f32(-7.0 / 18.0);
            let k2_2 = b.vconst_f32(2.0);
            let k2_1 = b.vconst_f32(-10.0 / 3.0);
            let k2_0 = b.vconst_f32(16.0 / 9.0);
            let t2a = b.vfma_f32(k2_3, d, k2_2);
            let t2b = b.vfma_f32(t2a, d, k2_1);
            let w2 = b.vfma_f32(t2b, d, k2_0);

            let w_12 = b.vselect(lt2, w2, zero);
            b.vselect(lt1, w1, w_12)
        }
        SupersampleFilter::Lanczos2 => {
            let eps = b.vconst_f32(1e-5);
            let half = b.vconst_f32(0.5);
            let pi = b.vconst_f32(std::f32::consts::PI);

            let px = b.vmul_f32(pi, d);
            let half_px = b.vmul_f32(half, px);
            let sin1 = b.sin_rad(px);
            let den1 = b.vmax_f32(px, eps);
            let s1 = b.div_f32(sin1, den1);
            let sin2 = b.sin_rad(half_px);
            let den2 = b.vmax_f32(half_px, eps);
            let s2 = b.div_f32(sin2, den2);
            let s12 = b.vmul_f32(s1, s2);

            let is_tiny = b.vcmp_f32(CmpOp::Lt, d, eps);
            let w_nz = b.vselect(lt2, s12, zero);
            b.vselect(is_tiny, one, w_nz)
        }
    }
}

/// Builds the GFX1100 Wave32 pixel shader for 8-tap separable linear-light downsampling
/// (`Catmull`, `Lanczos2`, `Mitchell`) with optional transfer-function encoding.
///
/// User data ABI (`user_sgpr_count = 14`, `num_params = 1`, `col_format_fp16_packed = true`):
/// - `s[0:7]`: `SQ_IMG_RSRC`
/// - `s[8:11]`: `SQ_IMG_SAMP`
/// - `s[12:13]`: 64-bit GPU VA of [`DownsamplePsUniforms`]
pub(super) fn build_downsample_ps(key: DownsampleShaderKey) -> Result<CompiledShader, String> {
    if let Some(tf) = key.encode_tf {
        if !is_admitted_tf(tf) {
            return Err(format!("unsupported downsample encode_tf {tf}"));
        }
    }

    let mut b = IrBuilder::new(ShaderStage::Ps {
        user_sgpr_count: 14,
        num_params: 1,
        col_format_fp16_packed: true,
    });

    let img_desc = b.pinned_sgroup(0, 8);
    let samp_desc = b.pinned_sgroup(8, 4);
    let ubo_ptr = b.pinned_sgroup(12, 2);

    let u = b.interp_param(0, 0);
    let v = b.interp_param(0, 1);

    let sizes = load_vec4_from_ubo(&mut b, ubo_ptr, 0);
    let src_w = sizes[0];
    let src_h = sizes[1];
    let dst_w = sizes[2];
    let dst_h = sizes[3];
    let s_axis_x = b.sload32(ubo_ptr, 16);
    let s_axis_y = b.sload32(ubo_ptr, 20);
    let axis_x = b.vfrom_s(s_axis_x);
    let axis_y = b.vfrom_s(s_axis_y);

    let zero = b.vconst_f32(0.0);
    let half = b.vconst_f32(0.5);
    let one = b.vconst_f32(1.0);
    let eps = b.vconst_f32(1e-5);

    let src_axis = b.dot2([src_w, src_h], [axis_x, axis_y]);
    let dst_axis = b.dot2([dst_w, dst_h], [axis_x, axis_y]);
    let dst_axis_safe = b.vmax_f32(dst_axis, one);
    let raw_scale = b.div_f32(src_axis, dst_axis_safe);
    let scale = b.vmax_f32(raw_scale, one);
    let inv_scale = b.div_f32(one, scale);

    let uv_axis = b.dot2([u, v], [axis_x, axis_y]);
    let uv_scaled = b.vmul_f32(uv_axis, src_axis);
    let src_pos = b.vsub_f32(uv_scaled, half);
    let base = b.vfloor_f32(src_pos);
    let src_max = b.vsub_f32(src_axis, half);

    let mut acc: Option<[VVal; 4]> = None;
    let mut w_sum: Option<VVal> = None;

    for i in -3i32..=4i32 {
        let tap_pos = if i == 0 {
            base
        } else {
            let offset = b.vconst_f32(i as f32);
            b.vadd_f32(base, offset)
        };
        let tap_center = b.vadd_f32(tap_pos, half);
        let clamped_pos = b.clamp_f32(tap_center, half, src_max);
        let sample_uv_axis = b.div_f32(clamped_pos, src_axis);
        let su = b.mix_f32(u, sample_uv_axis, axis_x);
        let sv = b.mix_f32(v, sample_uv_axis, axis_y);

        let delta = b.vsub_f32(tap_pos, src_pos);
        let scaled_d = b.vmul_f32(delta, inv_scale);
        let d = b.vabs_f32(scaled_d);
        let w = emit_downsample_weight(&mut b, key.filter, d);

        let coords = b.vgroup_from(&[su, sv]);
        let tap = b.image_sample_lz(coords, img_desc, samp_desc, 0xF);
        let r = b.vgroup_lane(tap, 0);
        let g = b.vgroup_lane(tap, 1);
        let bl = b.vgroup_lane(tap, 2);
        let a = b.vgroup_lane(tap, 3);

        acc = Some(match acc {
            None => [b.vmul_f32(r, w), b.vmul_f32(g, w), b.vmul_f32(bl, w), b.vmul_f32(a, w)],
            Some([ar, ag, ab, aa]) => [
                b.vfma_f32(r, w, ar),
                b.vfma_f32(g, w, ag),
                b.vfma_f32(bl, w, ab),
                b.vfma_f32(a, w, aa),
            ],
        });
        w_sum = Some(match w_sum {
            None => w,
            Some(ws) => b.vadd_f32(ws, w),
        });
    }

    let acc = acc.expect("8 taps accumulated");
    let w_sum = w_sum.expect("8 weights accumulated");
    let safe_w = b.vmax_f32(w_sum, eps);
    let inv_w = b.div_f32(one, safe_w);
    let cr = b.vmul_f32(acc[0], inv_w);
    let cg = b.vmul_f32(acc[1], inv_w);
    let cb = b.vmul_f32(acc[2], inv_w);
    let ca = b.vmul_f32(acc[3], inv_w);

    let [out_r, out_g, out_b, out_a] = if let Some(tf) = key.encode_tf {
        let clamped_rgb = [b.vmax_f32(cr, zero), b.vmax_f32(cg, zero), b.vmax_f32(cb, zero)];
        let encoded = emit_encode_tf_at_offsets(&mut b, tf, clamped_rgb, ubo_ptr, 24, 28);
        let clamped_a = b.vclamp01_f32(ca);
        [encoded[0], encoded[1], encoded[2], clamped_a]
    } else {
        [cr, cg, cb, ca]
    };

    b.export_mrt0([out_r, out_g, out_b, out_a]);

    compile_shader(&b.finish()).map_err(|e| format!("compile downsample PS {key:?}: {e:?}"))
}

fn upload_effect_shader(
    device: &Rc<AmdGpuDevice>,
    name: &str,
    res: Result<CompiledShader, CompileError>,
) -> Result<GpuShader, String> {
    let compiled = res.map_err(|err| format!("failed to compile {name} shader: {err:?}"))?;
    GpuShader::upload(device, &compiled)
}

/// Precompiled and GPU-uploaded GFX1100 visual-effect pixel shaders.
pub struct EffectShaders {
    pub ps_masked_tex: GpuShader,
    pub ps_border: GpuShader,
    pub ps_shadow: GpuShader,
    pub ps_dim: GpuShader,
    pub ps_kawase_down: GpuShader,
    pub ps_kawase_up: GpuShader,
}

impl EffectShaders {
    pub fn compile_and_upload(device: &Rc<AmdGpuDevice>) -> Result<Self, String> {
        Ok(Self {
            ps_masked_tex: upload_effect_shader(
                device,
                "ps_masked_tex",
                build_masked_texture_ps(),
            )?,
            ps_border: upload_effect_shader(device, "ps_border", build_border_ps())?,
            ps_shadow: upload_effect_shader(device, "ps_shadow", build_shadow_ps())?,
            ps_dim: upload_effect_shader(device, "ps_dim", build_dim_ps())?,
            ps_kawase_down: upload_effect_shader(device, "ps_kawase_down", build_kawase_down_ps())?,
            ps_kawase_up: upload_effect_shader(device, "ps_kawase_up", build_kawase_up_ps())?,
        })
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::render::{
            amdgpu::open_test_navi31,
            amdgpu_isa::disassemble_gfx1100,
            color_pipeline::{
                TF_BT1886, TF_COMPOUND_POWER_2_4, TF_GAMMA22, TF_POWER, TF_ST2084_PQ,
            },
        },
    };

    #[test]
    fn downsample_ps_uniforms_layout_matches_offsets() {
        assert_eq!(core::mem::size_of::<DownsamplePsUniforms>(), 32);
        assert_eq!(core::mem::offset_of!(DownsamplePsUniforms, src_size), 0);
        assert_eq!(core::mem::offset_of!(DownsamplePsUniforms, dst_size), 8);
        assert_eq!(core::mem::offset_of!(DownsamplePsUniforms, axis), 16);
        assert_eq!(core::mem::offset_of!(DownsamplePsUniforms, dst_bt1886_lb_over_lw), 24);
        assert_eq!(core::mem::offset_of!(DownsamplePsUniforms, dst_power_exponent), 28);

        let u = DownsamplePsUniforms {
            src_size: [512.0, 288.0],
            dst_size: [384.0, 216.0],
            axis: [0.0, 1.0],
            dst_bt1886_lb_over_lw: 0.015,
            dst_power_exponent: 2.4,
        };
        let bytes = u.to_le_bytes();
        assert_eq!(f32::from_le_bytes(bytes[0..4].try_into().unwrap()), 512.0);
        assert_eq!(f32::from_le_bytes(bytes[4..8].try_into().unwrap()), 288.0);
        assert_eq!(f32::from_le_bytes(bytes[8..12].try_into().unwrap()), 384.0);
        assert_eq!(f32::from_le_bytes(bytes[12..16].try_into().unwrap()), 216.0);
        assert_eq!(f32::from_le_bytes(bytes[16..20].try_into().unwrap()), 0.0);
        assert_eq!(f32::from_le_bytes(bytes[20..24].try_into().unwrap()), 1.0);
        assert_eq!(f32::from_le_bytes(bytes[24..28].try_into().unwrap()), 0.015);
        assert_eq!(f32::from_le_bytes(bytes[28..32].try_into().unwrap()), 2.4);
    }

    #[test]
    fn downsample_ps_compiles_for_all_filters_and_transfer_functions() {
        let filters =
            [SupersampleFilter::Catmull, SupersampleFilter::Lanczos2, SupersampleFilter::Mitchell];
        let encode_tfs = [
            None,
            Some(TF_COMPOUND_POWER_2_4),
            Some(TF_GAMMA22),
            Some(TF_ST2084_PQ),
            Some(TF_BT1886),
            Some(TF_POWER),
        ];

        assert!(build_downsample_ps(DownsampleShaderKey {
            filter: SupersampleFilter::Catmull,
            encode_tf: Some(99),
        })
        .is_err());

        let mut llvm_mc_checked = false;
        for filter in filters {
            for encode_tf in encode_tfs {
                let key = DownsampleShaderKey { filter, encode_tf };
                let shader = build_downsample_ps(key)
                    .unwrap_or_else(|e| panic!("failed to compile {key:?}: {e}"));
                assert!(!shader.uses_discard, "{key:?} uses_discard");
                assert_eq!(shader.num_params, 1, "{key:?} num_params");
                assert!(
                    matches!(
                        shader.stage,
                        ShaderStage::Ps {
                            user_sgpr_count: 14,
                            num_params: 1,
                            col_format_fp16_packed: true,
                        }
                    ),
                    "{key:?} unexpected stage: {:?}",
                    shader.stage
                );
                assert!(
                    shader.num_vgprs <= 256,
                    "{key:?} num_vgprs {} exceeds 256",
                    shader.num_vgprs
                );
                assert!(
                    shader.num_sgprs <= 106,
                    "{key:?} num_sgprs {} exceeds 106",
                    shader.num_sgprs
                );

                if let Some(disasm) = disassemble_gfx1100(&shader.code) {
                    llvm_mc_checked = true;
                    assert!(
                        disasm.trim_end().ends_with("s_endpgm"),
                        "{key:?} missing trailing s_endpgm:\n{disasm}"
                    );
                    assert_eq!(
                        disasm.matches("image_sample_lz").count(),
                        8,
                        "{key:?} expected 8 image_sample_lz instructions:\n{disasm}"
                    );
                    assert!(disasm.contains("exp mrt0"), "{key:?} missing exp mrt0:\n{disasm}");
                }
            }
        }
        if !llvm_mc_checked {
            eprintln!("skipping llvm-mc verification: llvm-mc not found in PATH");
        }
    }

    #[test]
    fn kawase_ps_uniforms_layout_matches_offsets() {
        assert_eq!(core::mem::size_of::<KawasePsUniforms>(), 16);
        assert_eq!(core::mem::offset_of!(KawasePsUniforms, scaled_halfpixel), 0);

        let u = KawasePsUniforms { scaled_halfpixel: [0.0125, 0.025, 0.0, 0.0] };
        let bytes = u.to_le_bytes();
        assert_eq!(f32::from_le_bytes(bytes[0..4].try_into().unwrap()), 0.0125);
        assert_eq!(f32::from_le_bytes(bytes[4..8].try_into().unwrap()), 0.025);
        assert_eq!(f32::from_le_bytes(bytes[8..12].try_into().unwrap()), 0.0);
        assert_eq!(f32::from_le_bytes(bytes[12..16].try_into().unwrap()), 0.0);
    }

    #[test]
    fn effect_shaders_compile_and_disassemble_on_gfx1100() {
        let masked_tex = build_masked_texture_ps().expect("compile ps_masked_tex");
        let border = build_border_ps().expect("compile ps_border");
        let shadow = build_shadow_ps().expect("compile ps_shadow");
        let dim = build_dim_ps().expect("compile ps_dim");
        let kawase_down = build_kawase_down_ps().expect("compile ps_kawase_down");
        let kawase_up = build_kawase_up_ps().expect("compile ps_kawase_up");

        let cases = [
            ("ps_masked_tex", &masked_tex, true, Some(1)),
            ("ps_border", &border, true, None),
            ("ps_shadow", &shadow, true, None),
            ("ps_dim", &dim, true, None),
            ("ps_kawase_down", &kawase_down, false, Some(5)),
            ("ps_kawase_up", &kawase_up, false, Some(8)),
        ];

        for (name, shader, expected_discard, expected_image_samples) in cases {
            assert_eq!(shader.uses_discard, expected_discard, "{name} uses_discard mismatch");
            assert_eq!(shader.num_params, 1, "{name} num_params mismatch");
            assert!(
                matches!(
                    shader.stage,
                    ShaderStage::Ps { num_params: 1, col_format_fp16_packed: true, .. }
                ),
                "{name} unexpected stage: {:?}",
                shader.stage
            );
            assert!(shader.num_vgprs <= 256, "{name} num_vgprs {} exceeds 256", shader.num_vgprs);
            assert!(shader.num_sgprs <= 106, "{name} num_sgprs {} exceeds 106", shader.num_sgprs);

            let Some(disasm) = disassemble_gfx1100(&shader.code) else {
                eprintln!("skipping llvm-mc verification: llvm-mc not found in PATH");
                return;
            };
            assert!(
                disasm.trim_end().ends_with("s_endpgm"),
                "{name} missing trailing s_endpgm:\n{disasm}"
            );
            assert!(disasm.contains("lds_param_load"), "{name}:\n{disasm}");
            assert!(disasm.contains("v_cvt_pk_rtz_f16_f32"), "{name}:\n{disasm}");
            assert!(disasm.contains("exp mrt0"), "{name}:\n{disasm}");
            let has_discard = disasm.contains("exp mrt0 off, off, off, off done")
                || disasm.contains("exp mrt0, off, off, off, off done");
            if expected_discard {
                assert!(has_discard, "{name} missing discard epilogue:\n{disasm}");
            } else {
                assert!(!has_discard, "{name} unexpected discard epilogue:\n{disasm}");
            }
            if let Some(expected_count) = expected_image_samples {
                assert_eq!(
                    disasm.matches("image_sample_lz").count(),
                    expected_count,
                    "{name} image_sample_lz count mismatch:\n{disasm}"
                );
            } else {
                assert!(!disasm.contains("image_sample_lz"), "{name}:\n{disasm}");
            }
        }
    }

    #[test]
    fn live_upload_effect_shaders_on_navi31() {
        let Some(dev) = open_test_navi31() else {
            return;
        };
        let shaders =
            EffectShaders::compile_and_upload(&dev).expect("compile and upload EffectShaders");
        for (name, shader, expected_discard) in [
            ("ps_masked_tex", &shaders.ps_masked_tex, true),
            ("ps_border", &shaders.ps_border, true),
            ("ps_shadow", &shaders.ps_shadow, true),
            ("ps_dim", &shaders.ps_dim, true),
            ("ps_kawase_down", &shaders.ps_kawase_down, false),
            ("ps_kawase_up", &shaders.ps_kawase_up, false),
        ] {
            assert_ne!(shader.va(), 0, "{name} VA should be non-zero");
            assert_eq!(shader.uses_discard(), expected_discard, "{name} uses_discard");
            assert_eq!(shader.num_params(), 1, "{name} num_params");
            assert!(shader.col_format_fp16_packed(), "{name} col_format_fp16_packed");
        }
    }
}
