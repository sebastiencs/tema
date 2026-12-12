//! Pure-Rust GFX1100 Wave32 visual-effect pixel shaders (superellipse rounded-rect
//! masks, angled-gradient borders, superellipse shadows, dim overlays, and 5-tap
//! separable Gaussian blur) and their 16-byte aligned uniform serializers.

#![allow(dead_code)]

use std::rc::Rc;

use crate::render::{
    amdgpu::{device::AmdGpuDevice, pipeline::GpuShader},
    amdgpu_isa::{
        ir::{CmpOp, IrBuilder, Pred, SGroup, ShaderStage, VVal},
        lower::{compile_shader, CompiledShader},
        regalloc::CompileError,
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
    /// Offset 16: `[corner_radius, rounding_power, alpha, 0.0]`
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

/// Uniforms for `build_blur_ps`, 32 bytes.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug)]
pub struct BlurPsUniforms {
    /// Offset 0: `[direction_x, direction_y, texel_w, texel_h]`
    pub dir_texel: [f32; 4],
    /// Offset 16: `[radius.max(1.0), 0.0, 0.0, 0.0]`
    pub radius_pad: [f32; 4],
}
const _: () = assert!(core::mem::size_of::<BlurPsUniforms>() == 32);

impl BlurPsUniforms {
    pub fn to_le_bytes(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        write_f32x4_slices(&mut out, &[self.dir_texel, self.radius_pad]);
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

/// Builds the GFX1100 Wave32 pixel shader for rounded-rect `DimOverlay`.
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
    let cov = emit_rounded_rect_coverage(&mut b, lx, ly, outer_rect, params[0], params[1]);
    let dead = b.vcmp_f32(CmpOp::Le, cov, zero);
    b.discard_if(dead);

    let out_a = b.vmul_f32(params[2], cov);
    b.export_mrt0([zero, zero, zero, out_a]);

    compile_shader(&b.finish())
}

/// Builds the GFX1100 Wave32 pixel shader for 5-tap separable Gaussian blur (`blur.frag`).
///
/// User data ABI (`user_sgpr_count = 14`, `num_params = 1`, `col_format_fp16_packed = true`):
/// - `s[0:7]`: `SQ_IMG_RSRC`
/// - `s[8:11]`: `SQ_IMG_SAMP`
/// - `s[12:13]`: 64-bit GPU VA of [`BlurPsUniforms`]
pub fn build_blur_ps() -> Result<CompiledShader, CompileError> {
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

    let dir_texel = load_vec4_from_ubo(&mut b, ubo_ptr, 0);
    let s_radius = b.sload32(ubo_ptr, 16);
    let radius_raw = b.vfrom_s(s_radius);

    let one = b.vconst_f32(1.0);
    let radius = b.vmax_f32(radius_raw, one);

    let k1 = b.vconst_f32(1.384615);
    let k2 = b.vconst_f32(3.230769);
    let w0 = b.vconst_f32(0.227027);
    let w1 = b.vconst_f32(0.316216);
    let w2 = b.vconst_f32(0.070270);

    let step_x = b.vmul_f32(dir_texel[0], dir_texel[2]);
    let step_y = b.vmul_f32(dir_texel[1], dir_texel[3]);
    let scale1 = b.vmul_f32(k1, radius);
    let scale2 = b.vmul_f32(k2, radius);
    let off1_x = b.vmul_f32(step_x, scale1);
    let off1_y = b.vmul_f32(step_y, scale1);
    let off2_x = b.vmul_f32(step_x, scale2);
    let off2_y = b.vmul_f32(step_y, scale2);

    let coords0 = b.vgroup_from(&[u, v]);
    let tap0 = b.image_sample_lz(coords0, img_desc, samp_desc, 0xF);
    let tap0_r = b.vgroup_lane(tap0, 0);
    let tap0_g = b.vgroup_lane(tap0, 1);
    let tap0_b = b.vgroup_lane(tap0, 2);
    let tap0_a = b.vgroup_lane(tap0, 3);
    let mut acc = [
        b.vmul_f32(tap0_r, w0),
        b.vmul_f32(tap0_g, w0),
        b.vmul_f32(tap0_b, w0),
        b.vmul_f32(tap0_a, w0),
    ];

    let offsets = [
        (b.vadd_f32(u, off1_x), b.vadd_f32(v, off1_y), w1),
        (b.vsub_f32(u, off1_x), b.vsub_f32(v, off1_y), w1),
        (b.vadd_f32(u, off2_x), b.vadd_f32(v, off2_y), w2),
        (b.vsub_f32(u, off2_x), b.vsub_f32(v, off2_y), w2),
    ];
    for (su, sv, weight) in offsets {
        let coords = b.vgroup_from(&[su, sv]);
        let tap = b.image_sample_lz(coords, img_desc, samp_desc, 0xF);
        for (ch, acc_ch) in acc.iter_mut().enumerate() {
            let sample_ch = b.vgroup_lane(tap, ch as u8);
            *acc_ch = b.vfma_f32(sample_ch, weight, *acc_ch);
        }
    }

    b.export_mrt0(acc);

    compile_shader(&b.finish())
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
    pub ps_blur: GpuShader,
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
            ps_blur: upload_effect_shader(device, "ps_blur", build_blur_ps())?,
        })
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::render::{amdgpu::open_test_navi31, amdgpu_isa::disassemble_gfx1100},
    };

    #[test]
    fn effect_shaders_compile_and_disassemble_on_gfx1100() {
        let masked_tex = build_masked_texture_ps().expect("compile ps_masked_tex");
        let border = build_border_ps().expect("compile ps_border");
        let shadow = build_shadow_ps().expect("compile ps_shadow");
        let dim = build_dim_ps().expect("compile ps_dim");
        let blur = build_blur_ps().expect("compile ps_blur");

        let cases = [
            ("ps_masked_tex", &masked_tex, true, true),
            ("ps_border", &border, true, false),
            ("ps_shadow", &shadow, true, false),
            ("ps_dim", &dim, true, false),
            ("ps_blur", &blur, false, true),
        ];

        for (name, shader, expected_discard, expects_image_sample) in cases {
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
            if expected_discard {
                assert!(
                    disasm.contains("exp mrt0 off, off, off, off done"),
                    "{name} missing discard epilogue:\n{disasm}"
                );
            } else {
                assert!(
                    !disasm.contains("exp mrt0 off, off, off, off done"),
                    "{name} unexpected discard epilogue:\n{disasm}"
                );
            }
            if expects_image_sample {
                assert!(disasm.contains("image_sample_lz"), "{name}:\n{disasm}");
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
            ("ps_blur", &shaders.ps_blur, false),
        ] {
            assert_ne!(shader.va(), 0, "{name} VA should be non-zero");
            assert_eq!(shader.uses_discard(), expected_discard, "{name} uses_discard");
            assert_eq!(shader.num_params(), 1, "{name} num_params");
            assert!(shader.col_format_fp16_packed(), "{name} col_format_fp16_packed");
        }
    }
}
