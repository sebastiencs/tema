//! Procedural quad NGG ES-GS and minimal solid/textured pixel shaders, 3D readback,
//! and live Navi 31 pixel-verified hardware rendering tests.

#![allow(dead_code)]

use std::{any::Any, rc::Rc, time::Duration};

use crate::render::{
    amdgpu::{
        descriptors::{
            build_cb_color0_linear, build_sq_img_rsrc_linear, build_sq_img_samp_2d,
            LinearColorFormat, LinearSurfaceDesc, LinearTexFormat, SamplerFilter,
            GFX11_LINEAR_ALIGN_BYTES,
        },
        device::AmdGpuDevice,
        memory::{BoDomain, GpuBo},
        pipeline::{
            emit_3d_preamble, emit_bind_color_target, emit_bind_shaders, emit_blend_mode,
            emit_draw_quad, emit_gs_user_data, emit_ps_user_data, AttributeRing, GpuShader,
        },
        pm4::Pm4Builder,
        regs::BlendMode,
        submit::{PendingFrame, QueueSubmitter, SubmitRequest},
        va::VaZone,
    },
    amdgpu_isa::{
        ir::{CmpOp, IrBuilder, ShaderStage},
        lower::{compile_shader, CompiledShader},
        regalloc::CompileError,
    },
};

const READBACK_TIMEOUT: Duration = Duration::from_secs(5);

/// Reusable 2D affine quad UBO matching `texture.vert` columns 0..2 plus `item_size`.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug)]
pub struct QuadVertexUniforms {
    /// Offset 0: Clip-space column 0 `[dx_x, dx_y, 0.0, 0.0]`
    pub transform_c0: [f32; 4],
    /// Offset 16: Clip-space column 1 `[dy_x, dy_y, 0.0, 0.0]`
    pub transform_c1: [f32; 4],
    /// Offset 32: Clip-space column 2 (origin) `[ox, oy, 0.0, 0.0]`
    pub transform_c2: [f32; 4],
    /// Offset 48: Texture-space column 0 `[du_x, dv_x, 0.0, 0.0]`
    pub tex_c0: [f32; 4],
    /// Offset 64: Texture-space column 1 `[du_y, dv_y, 0.0, 0.0]`
    pub tex_c1: [f32; 4],
    /// Offset 80: Texture-space column 2 (origin) `[u0, v0, 0.0, 0.0]`
    pub tex_c2: [f32; 4],
    /// Offset 96: `[item_width, item_height, 0.0, 0.0]`
    pub item_size: [f32; 4],
}
const _: () = assert!(core::mem::size_of::<QuadVertexUniforms>() == 112);

impl QuadVertexUniforms {
    /// Returns uniforms mapping `(0..1, 0..1)` to fullscreen clip `(-1..+1, -1..+1)` and UVs `(0..1, 0..1)`.
    pub fn fullscreen() -> Self {
        Self {
            transform_c0: [2.0, 0.0, 0.0, 0.0],
            transform_c1: [0.0, 2.0, 0.0, 0.0],
            transform_c2: [-1.0, -1.0, 0.0, 0.0],
            tex_c0: [1.0, 0.0, 0.0, 0.0],
            tex_c1: [0.0, 1.0, 0.0, 0.0],
            tex_c2: [0.0, 0.0, 0.0, 0.0],
            item_size: [1.0, 1.0, 0.0, 0.0],
        }
    }

    /// Returns uniforms mapping `(0..1, 0..1)` to pixel rect `[x..x+w, y..y+h]` on a `target_w x target_h` surface.
    pub fn pixel_rect(x: f32, y: f32, w: f32, h: f32, target_w: f32, target_h: f32) -> Self {
        Self {
            transform_c0: [2.0 * w / target_w, 0.0, 0.0, 0.0],
            transform_c1: [0.0, 2.0 * h / target_h, 0.0, 0.0],
            transform_c2: [2.0 * x / target_w - 1.0, 2.0 * y / target_h - 1.0, 0.0, 0.0],
            tex_c0: [1.0, 0.0, 0.0, 0.0],
            tex_c1: [0.0, 1.0, 0.0, 0.0],
            tex_c2: [0.0, 0.0, 0.0, 0.0],
            item_size: [w, h, 0.0, 0.0],
        }
    }

    /// Serializes all 28 `f32` fields in little-endian wire order matching the 112-byte GPU UBO layout.
    pub fn to_le_bytes(&self) -> [u8; 112] {
        let mut out = [0u8; 112];
        let cols = [
            self.transform_c0,
            self.transform_c1,
            self.transform_c2,
            self.tex_c0,
            self.tex_c1,
            self.tex_c2,
            self.item_size,
        ];
        for (col_idx, col) in cols.iter().enumerate() {
            for (lane_idx, &val) in col.iter().enumerate() {
                let off = (col_idx * 4 + lane_idx) * 4;
                out[off..off + 4].copy_from_slice(&val.to_le_bytes());
            }
        }
        out
    }
}

/// Builds a merged Wave32 NGG passthrough ES-GS shader for a 4-vertex quad `DI_PT_TRISTRIP`.
///
/// Precondition: single-quad draw with `es_verts < 32` and `gs_prims < 32` because GFX11
/// `s_lshl_b32` masks shift counts to 5 bits.
pub fn build_quad_ngg_gs(num_params: u8) -> Result<CompiledShader, CompileError> {
    if num_params > 1 {
        return Err(CompileError::InvalidOperand("quad NGG GS supports at most 1 param"));
    }

    let mut b =
        IrBuilder::new(ShaderStage::NggGs { user_sgpr_count: 6, pinned_vgpr_count: 6, num_params });

    let s3 = b.pinned_sgpr(3);
    let s5 = b.pinned_sgpr(5);
    let attr_ring_desc = b.pinned_sgroup(8, 4);
    let ubo_ptr = b.pinned_sgroup(12, 2);
    let v0 = b.pinned_vgpr(0);
    let v5 = b.pinned_vgpr(5);

    let s_ff = b.sconst_u32(0xFF);
    let s_one = b.sconst_u32(1);
    let s_eight = b.sconst_u32(8);

    let es_verts = b.sand_b32(s3, s_ff);
    let es_shifted = b.slshl(s_one, es_verts);
    let es_mask = b.ssub_u32(es_shifted, s_one);
    let pred_es = b.pred_from_s(es_mask);

    let gs_shifted = b.slshr(s3, s_eight);
    let gs_prims = b.sand_b32(gs_shifted, s_ff);
    let gs_mask_shifted = b.slshl(s_one, gs_prims);
    let gs_mask = b.ssub_u32(gs_mask_shifted, s_one);
    let pred_gs = b.pred_from_s(gs_mask);

    b.if_(pred_gs);
    b.export_prim(v0, true);
    b.end_if();

    b.if_(pred_es);
    let v_one_u = b.vconst_u32(1);
    let vx_u = b.vand_b32(v5, v_one_u);
    let vx = b.vcvt_f32_u32(vx_u);
    let vy_shifted = b.vlshr_u32(v5, v_one_u);
    let vy_u = b.vand_b32(vy_shifted, v_one_u);
    let vy = b.vcvt_f32_u32(vy_u);

    let c0 = b.sload_group(ubo_ptr, 0, 4);
    let c1 = b.sload_group(ubo_ptr, 16, 4);
    let c2 = b.sload_group(ubo_ptr, 32, 4);
    let c0_xs = b.sgroup_lane(c0, 0);
    let c0_ys = b.sgroup_lane(c0, 1);
    let c1_xs = b.sgroup_lane(c1, 0);
    let c1_ys = b.sgroup_lane(c1, 1);
    let c2_xs = b.sgroup_lane(c2, 0);
    let c2_ys = b.sgroup_lane(c2, 1);
    let c0_x = b.vfrom_s(c0_xs);
    let c0_y = b.vfrom_s(c0_ys);
    let c1_x = b.vfrom_s(c1_xs);
    let c1_y = b.vfrom_s(c1_ys);
    let c2_x = b.vfrom_s(c2_xs);
    let c2_y = b.vfrom_s(c2_ys);

    let y_c1_x = b.vfma_f32(vy, c1_x, c2_x);
    let clip_x = b.vfma_f32(vx, c0_x, y_c1_x);
    let y_c1_y = b.vfma_f32(vy, c1_y, c2_y);
    let clip_y = b.vfma_f32(vx, c0_y, y_c1_y);
    let z = b.vconst_f32(0.0);
    let w = b.vconst_f32(1.0);

    if num_params > 0 {
        let tc0 = b.sload_group(ubo_ptr, 48, 4);
        let tc1 = b.sload_group(ubo_ptr, 64, 4);
        let tc2 = b.sload_group(ubo_ptr, 80, 4);
        let sz = b.sload_group(ubo_ptr, 96, 4);
        let tc0_xs = b.sgroup_lane(tc0, 0);
        let tc0_ys = b.sgroup_lane(tc0, 1);
        let tc1_xs = b.sgroup_lane(tc1, 0);
        let tc1_ys = b.sgroup_lane(tc1, 1);
        let tc2_xs = b.sgroup_lane(tc2, 0);
        let tc2_ys = b.sgroup_lane(tc2, 1);
        let sz_xs = b.sgroup_lane(sz, 0);
        let sz_ys = b.sgroup_lane(sz, 1);
        let tc0_x = b.vfrom_s(tc0_xs);
        let tc0_y = b.vfrom_s(tc0_ys);
        let tc1_x = b.vfrom_s(tc1_xs);
        let tc1_y = b.vfrom_s(tc1_ys);
        let tc2_x = b.vfrom_s(tc2_xs);
        let tc2_y = b.vfrom_s(tc2_ys);
        let sz_x = b.vfrom_s(sz_xs);
        let sz_y = b.vfrom_s(sz_ys);

        let y_tc1_x = b.vfma_f32(vy, tc1_x, tc2_x);
        let u = b.vfma_f32(vx, tc0_x, y_tc1_x);
        let y_tc1_y = b.vfma_f32(vy, tc1_y, tc2_y);
        let v = b.vfma_f32(vx, tc0_y, y_tc1_y);
        let lx = b.vmul_f32(vx, sz_x);
        let ly = b.vmul_f32(vy, sz_y);

        let s_7fff = b.sconst_u32(0x7FFF);
        let s_nine = b.sconst_u32(9);
        let s5_masked = b.sand_b32(s5, s_7fff);
        let soffset = b.slshl(s5_masked, s_nine);
        let v_four = b.vconst_u32(4);
        let voffset = b.vlshl_u32(v5, v_four);
        let attr0 = b.vgroup_from(&[u, v, lx, ly]);
        b.attr_ring_store128(attr0, voffset, attr_ring_desc, soffset, 0);
    }

    b.export_pos0([clip_x, clip_y, z, w], true);
    b.end_if();

    compile_shader(&b.finish())
}

/// Builds a solid-color pixel shader reading RGBA floats directly from `SPI_SHADER_USER_DATA_PS_0..3`.
pub fn build_solid_ps(fp16_packed: bool) -> Result<CompiledShader, CompileError> {
    let mut b = IrBuilder::new(ShaderStage::Ps {
        user_sgpr_count: 4,
        num_params: 0,
        col_format_fp16_packed: fp16_packed,
    });
    let s_r = b.pinned_sgpr(0);
    let s_g = b.pinned_sgpr(1);
    let s_b = b.pinned_sgpr(2);
    let s_a = b.pinned_sgpr(3);

    let r = b.vfrom_s(s_r);
    let g = b.vfrom_s(s_g);
    let bl = b.vfrom_s(s_b);
    let a = b.vfrom_s(s_a);
    b.export_mrt0([r, g, bl, a]);

    compile_shader(&b.finish())
}

/// Builds a 2D textured pixel shader reading `SQ_IMG_RSRC` (`s[0:7]`), `SQ_IMG_SAMP` (`s[8:11]`),
/// `alpha` (`s12`), and `force_opaque_alpha` (`s13`).
pub fn build_textured_ps(fp16_packed: bool) -> Result<CompiledShader, CompileError> {
    let mut b = IrBuilder::new(ShaderStage::Ps {
        user_sgpr_count: 14,
        num_params: 1,
        col_format_fp16_packed: fp16_packed,
    });

    let img_desc = b.pinned_sgroup(0, 8);
    let samp_desc = b.pinned_sgroup(8, 4);
    let s_alpha = b.pinned_sgpr(12);
    let s_force_opaque = b.pinned_sgpr(13);

    let u = b.interp_param(0, 0);
    let v = b.interp_param(0, 1);
    let coords = b.vgroup_from(&[u, v]);

    let rgba = b.image_sample_lz(coords, img_desc, samp_desc, 0xF);
    let sample_r = b.vgroup_lane(rgba, 0);
    let sample_g = b.vgroup_lane(rgba, 1);
    let sample_b = b.vgroup_lane(rgba, 2);
    let sample_a = b.vgroup_lane(rgba, 3);

    let alpha_v = b.vfrom_s(s_alpha);
    let out_r = b.vmul_f32(sample_r, alpha_v);
    let out_g = b.vmul_f32(sample_g, alpha_v);
    let out_b = b.vmul_f32(sample_b, alpha_v);
    let scaled_a = b.vmul_f32(sample_a, alpha_v);

    let force_opaque_v = b.vfrom_s(s_force_opaque);
    let zero_u = b.vconst_u32(0);
    let is_opaque = b.vcmp_u32(CmpOp::Ne, force_opaque_v, zero_u);
    let one_f = b.vconst_f32(1.0);
    let out_a = b.vselect(is_opaque, one_f, scaled_a);
    b.export_mrt0([out_r, out_g, out_b, out_a]);

    compile_shader(&b.finish())
}

fn compile_and_upload(
    device: &Rc<AmdGpuDevice>,
    name: &str,
    res: Result<CompiledShader, CompileError>,
) -> Result<GpuShader, String> {
    let compiled = res.map_err(|err| format!("failed to compile {name} shader: {err:?}"))?;
    GpuShader::upload(device, &compiled)
}

/// Self-contained GFX1100 3D context holding basic quad/PS shaders, attribute ring, and submitter.
pub struct Basic3dContext {
    pub device: Rc<AmdGpuDevice>,
    pub submitter: QueueSubmitter,
    pub attr_ring: AttributeRing,
    pub gs_no_param: GpuShader,
    pub gs_1_param: GpuShader,
    pub ps_solid_f32: GpuShader,
    pub ps_solid_fp16: GpuShader,
    pub ps_tex_f32: GpuShader,
    pub ps_tex_fp16: GpuShader,
}

impl Basic3dContext {
    pub fn new(device: Rc<AmdGpuDevice>) -> Result<Self, String> {
        let submitter = QueueSubmitter::new(&device)?;
        let attr_ring = AttributeRing::new(&device)?;
        let gs_no_param = compile_and_upload(&device, "gs_no_param", build_quad_ngg_gs(0))?;
        let gs_1_param = compile_and_upload(&device, "gs_1_param", build_quad_ngg_gs(1))?;
        let ps_solid_f32 = compile_and_upload(&device, "ps_solid_f32", build_solid_ps(false))?;
        let ps_solid_fp16 = compile_and_upload(&device, "ps_solid_fp16", build_solid_ps(true))?;
        let ps_tex_f32 = compile_and_upload(&device, "ps_tex_f32", build_textured_ps(false))?;
        let ps_tex_fp16 = compile_and_upload(&device, "ps_tex_fp16", build_textured_ps(true))?;

        Ok(Self {
            device,
            submitter,
            attr_ring,
            gs_no_param,
            gs_1_param,
            ps_solid_f32,
            ps_solid_fp16,
            ps_tex_f32,
            ps_tex_fp16,
        })
    }

    pub fn upload_ubo_bytes(&self, bytes: &[u8]) -> Result<GpuBo, String> {
        if bytes.is_empty() {
            return Err("cannot upload empty UBO payload".to_string());
        }
        let alloc_size = (bytes.len() as u64).max(4096);
        let mut bo = self.device.alloc_bo(
            BoDomain::GttWriteCombined,
            VaZone::Main,
            alloc_size,
            256,
            true,
            false,
        )?;
        let _va = bo.va().ok_or_else(|| "UBO BO missing GPU VA".to_string())?;
        let dst = bo
            .as_mut_slice()
            .ok_or_else(|| "UBO BO missing CPU mapping".to_string())?;
        if dst.len() < bytes.len() {
            return Err(format!(
                "UBO BO mapping ({} bytes) smaller than payload ({} bytes)",
                dst.len(),
                bytes.len()
            ));
        }
        dst[..bytes.len()].copy_from_slice(bytes);
        Ok(bo)
    }

    pub fn upload_quad_ubo(&self, data: &QuadVertexUniforms) -> Result<GpuBo, String> {
        self.upload_ubo_bytes(&data.to_le_bytes())
    }

    /// Submits a recorded PM4 buffer, retaining `retained` until GPU completion.
    ///
    /// Safety contract: `self` (specifically `attr_ring` and shader BOs referenced by the IB) must
    /// outlive any returned `PendingFrame` until that frame completes.
    pub fn submit_pm4(
        &mut self,
        pm4: &mut Pm4Builder,
        retained: Box<dyn Any>,
    ) -> Result<PendingFrame, String> {
        if pm4.is_empty() {
            return Err("cannot submit empty PM4 buffer".to_string());
        }
        pm4.pad_to_dwords(8);

        let byte_len =
            pm4.len()
                .checked_mul(4)
                .ok_or_else(|| "PM4 IB byte length overflow".to_string())? as u64;
        let mut ib_bo = self.device.alloc_bo(
            BoDomain::GttWriteCombined,
            VaZone::Main,
            byte_len.max(4096),
            32,
            true,
            true,
        )?;
        let ib_va = ib_bo
            .va()
            .ok_or_else(|| "IB BO missing GPU VA".to_string())?;
        let dst = ib_bo
            .as_mut_slice()
            .ok_or_else(|| "IB BO missing CPU mapping".to_string())?;
        for (i, &dword) in pm4.as_slice().iter().enumerate() {
            let off = i * 4;
            dst[off..off + 4].copy_from_slice(&dword.to_le_bytes());
        }

        let ib_dwords = u32::try_from(pm4.len())
            .map_err(|_| format!("PM4 IB dword count ({}) overflows u32", pm4.len()))?;
        let request = SubmitRequest {
            ib_va,
            ib_dwords,
            foreign_read_bos: &[],
            foreign_write_bos: &[],
            wait_syncobjs: &[],
            vm_timeline_point: self.device.latest_vm_timeline_point(),
        };
        self.submitter.submit(&request, Box::new((ib_bo, retained)))
    }

    pub fn readback_to_rgba8_via_3d_copy(
        &mut self,
        src: LinearSurfaceDesc,
        src_format: LinearColorFormat,
    ) -> Result<Vec<u8>, String> {
        let src_img_rsrc = build_sq_img_rsrc_linear(src, LinearTexFormat::Color(src_format))?;
        let row_bytes = usize::try_from(src.width)
            .ok()
            .and_then(|w| w.checked_mul(4))
            .ok_or_else(|| "readback row byte count overflow".to_string())?;
        let dst_stride = u32::try_from(
            u64::from(src.width)
                .checked_mul(4)
                .ok_or_else(|| "readback stride overflow".to_string())?
                .next_multiple_of(GFX11_LINEAR_ALIGN_BYTES),
        )
        .map_err(|_| "readback dst_stride overflows u32".to_string())?;
        let staging_bytes = u64::from(dst_stride)
            .checked_mul(u64::from(src.height))
            .ok_or_else(|| "readback staging buffer size overflow".to_string())?
            .max(4096);

        // Declare staging_bo before frame so PendingFrame::drop drains the GPU before freeing it.
        let staging_bo = self.device.alloc_bo(
            BoDomain::GttCacheable,
            VaZone::Main,
            staging_bytes,
            256,
            true,
            false,
        )?;
        let staging_va = staging_bo
            .va()
            .ok_or_else(|| "staging BO missing GPU VA".to_string())?;

        let dst_regs = build_cb_color0_linear(
            LinearSurfaceDesc {
                va: staging_va,
                width: src.width,
                height: src.height,
                stride_bytes: dst_stride,
            },
            LinearColorFormat::Abgr8888,
        )?;
        let ubo_bo = self.upload_quad_ubo(&QuadVertexUniforms::fullscreen())?;
        let ubo_va = ubo_bo
            .va()
            .ok_or_else(|| "UBO BO missing GPU VA".to_string())?;

        let mut pm4 = Pm4Builder::new();
        emit_3d_preamble(&mut pm4, &self.attr_ring);
        emit_bind_color_target(&mut pm4, &dst_regs, src.width, src.height);
        emit_blend_mode(&mut pm4, BlendMode::None);
        let ps_copy =
            if dst_regs.fp16_packed_export { &self.ps_tex_fp16 } else { &self.ps_tex_f32 };
        emit_bind_shaders(&mut pm4, &self.gs_1_param, ps_copy);

        let r = self.attr_ring.buf_rsrc();
        emit_gs_user_data(
            &mut pm4,
            0,
            &[r[0], r[1], r[2], r[3], ubo_va as u32, (ubo_va >> 32) as u32],
        );

        let samp = build_sq_img_samp_2d(SamplerFilter::Nearest);
        let mut ps_user_data = [0u32; 14];
        ps_user_data[..8].copy_from_slice(&src_img_rsrc);
        ps_user_data[8..12].copy_from_slice(&samp);
        ps_user_data[12] = 1.0f32.to_bits();
        ps_user_data[13] = 0;
        emit_ps_user_data(&mut pm4, 0, &ps_user_data);

        emit_draw_quad(&mut pm4);
        pm4.pws_cb_flush_and_wait(false, false);

        let frame = self.submit_pm4(&mut pm4, Box::new(ubo_bo))?;
        frame.wait_cpu(READBACK_TIMEOUT)?;

        let mapped = staging_bo
            .as_slice()
            .ok_or_else(|| "staging BO missing CPU mapping".to_string())?;
        let mut out = vec![0u8; row_bytes * src.height as usize];
        let dst_stride_usize = dst_stride as usize;
        for y in 0..src.height as usize {
            let src_off = y * dst_stride_usize;
            let dst_off = y * row_bytes;
            out[dst_off..dst_off + row_bytes]
                .copy_from_slice(&mapped[src_off..src_off + row_bytes]);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::render::{
            amdgpu::{
                descriptors::CbColorTargetRegs,
                open_test_navi31,
                pipeline::{emit_scissor, ScissorRect},
            },
            amdgpu_isa::disassemble_gfx1100,
        },
    };

    struct LinearVramTarget {
        bo: GpuBo,
        surf: LinearSurfaceDesc,
        cb_regs: CbColorTargetRegs,
    }

    impl LinearVramTarget {
        fn new(
            device: &Rc<AmdGpuDevice>,
            width: u32,
            height: u32,
            format: LinearColorFormat,
        ) -> Self {
            let bpp = format.bytes_per_pixel();
            let stride_bytes =
                u64::from(width * bpp).next_multiple_of(GFX11_LINEAR_ALIGN_BYTES) as u32;
            let size = (u64::from(stride_bytes) * u64::from(height)).max(4096);
            let bo = device
                .alloc_bo(BoDomain::Vram, VaZone::Main, size, 256, false, false)
                .expect("alloc VRAM render target");
            let va = bo.va().expect("VRAM render target has VA");
            let surf = LinearSurfaceDesc { va, width, height, stride_bytes };
            let cb_regs = build_cb_color0_linear(surf, format).expect("build CB_COLOR0 regs");
            Self { bo, surf, cb_regs }
        }
    }

    fn emit_solid_quad(
        ctx: &Basic3dContext,
        pm4: &mut Pm4Builder,
        ubo: &QuadVertexUniforms,
        rgba: [f32; 4],
        fp16_packed: bool,
    ) -> GpuBo {
        let ubo_bo = ctx.upload_quad_ubo(ubo).expect("upload solid quad UBO");
        let ubo_va = ubo_bo.va().expect("UBO VA");
        let ps = if fp16_packed { &ctx.ps_solid_fp16 } else { &ctx.ps_solid_f32 };
        emit_bind_shaders(pm4, &ctx.gs_no_param, ps);
        let r = ctx.attr_ring.buf_rsrc();
        emit_gs_user_data(pm4, 0, &[r[0], r[1], r[2], r[3], ubo_va as u32, (ubo_va >> 32) as u32]);
        emit_ps_user_data(
            pm4,
            0,
            &[rgba[0].to_bits(), rgba[1].to_bits(), rgba[2].to_bits(), rgba[3].to_bits()],
        );
        emit_draw_quad(pm4);
        ubo_bo
    }

    fn emit_textured_quad(
        ctx: &Basic3dContext,
        pm4: &mut Pm4Builder,
        ubo: &QuadVertexUniforms,
        src_surf: LinearSurfaceDesc,
        src_format: LinearColorFormat,
        filter: SamplerFilter,
        alpha: f32,
        force_opaque_alpha: bool,
        fp16_packed: bool,
    ) -> GpuBo {
        let ubo_bo = ctx.upload_quad_ubo(ubo).expect("upload textured quad UBO");
        let ubo_va = ubo_bo.va().expect("UBO VA");
        let img_rsrc = build_sq_img_rsrc_linear(src_surf, LinearTexFormat::Color(src_format))
            .expect("build source SQ_IMG_RSRC");
        let samp = build_sq_img_samp_2d(filter);

        let ps = if fp16_packed { &ctx.ps_tex_fp16 } else { &ctx.ps_tex_f32 };
        emit_bind_shaders(pm4, &ctx.gs_1_param, ps);
        let r = ctx.attr_ring.buf_rsrc();
        emit_gs_user_data(pm4, 0, &[r[0], r[1], r[2], r[3], ubo_va as u32, (ubo_va >> 32) as u32]);

        let mut ps_data = [0u32; 14];
        ps_data[..8].copy_from_slice(&img_rsrc);
        ps_data[8..12].copy_from_slice(&samp);
        ps_data[12] = alpha.to_bits();
        ps_data[13] = u32::from(force_opaque_alpha);
        emit_ps_user_data(pm4, 0, &ps_data);
        emit_draw_quad(pm4);
        ubo_bo
    }

    fn pixel_at(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let off = ((y * width + x) * 4) as usize;
        [rgba[off], rgba[off + 1], rgba[off + 2], rgba[off + 3]]
    }

    fn assert_pixel_near(actual: [u8; 4], expected: [u8; 4], tol: u8, label: &str) {
        for ch in 0..4 {
            let diff = actual[ch].abs_diff(expected[ch]);
            assert!(
                diff <= tol,
                "{label}: channel {ch} mismatch: actual={actual:?}, expected={expected:?} (tol={tol})"
            );
        }
    }

    #[test]
    fn basic_shaders_compile_and_disassemble_on_gfx1100() {
        assert_eq!(
            build_quad_ngg_gs(2).unwrap_err(),
            CompileError::InvalidOperand("quad NGG GS supports at most 1 param")
        );

        let gs0 = build_quad_ngg_gs(0).expect("compile gs_no_param");
        let gs1 = build_quad_ngg_gs(1).expect("compile gs_1_param");
        let ps_solid_f32 = build_solid_ps(false).expect("compile ps_solid_f32");
        let ps_solid_fp16 = build_solid_ps(true).expect("compile ps_solid_fp16");
        let ps_tex_f32 = build_textured_ps(false).expect("compile ps_tex_f32");
        let ps_tex_fp16 = build_textured_ps(true).expect("compile ps_tex_fp16");

        assert_eq!(gs0.num_params, 0);
        assert_eq!(gs1.num_params, 1);
        assert_eq!(ps_solid_f32.num_params, 0);
        assert_eq!(ps_solid_fp16.num_params, 0);
        assert_eq!(ps_tex_f32.num_params, 1);
        assert_eq!(ps_tex_fp16.num_params, 1);

        for (name, shader) in [
            ("gs_no_param", &gs0),
            ("gs_1_param", &gs1),
            ("ps_solid_f32", &ps_solid_f32),
            ("ps_solid_fp16", &ps_solid_fp16),
            ("ps_tex_f32", &ps_tex_f32),
            ("ps_tex_fp16", &ps_tex_fp16),
        ] {
            let Some(disasm) = disassemble_gfx1100(&shader.code) else {
                eprintln!("skipping llvm-mc verification: llvm-mc not found in PATH");
                return;
            };
            assert!(
                disasm.trim_end().ends_with("s_endpgm"),
                "{name} missing trailing s_endpgm:\n{disasm}"
            );
            match shader.stage {
                ShaderStage::NggGs { num_params, .. } => {
                    assert!(disasm.contains("s_mov_b32 exec_lo, -1"), "{name}:\n{disasm}");
                    assert!(disasm.contains("s_and_saveexec_b32"), "{name}:\n{disasm}");
                    assert!(disasm.contains("exp prim"), "{name}:\n{disasm}");
                    assert!(disasm.contains("exp pos0"), "{name}:\n{disasm}");
                    if num_params > 0 {
                        assert!(disasm.contains("buffer_store_b128"), "{name}:\n{disasm}");
                    } else {
                        assert!(!disasm.contains("buffer_store_b128"), "{name}:\n{disasm}");
                    }
                }
                ShaderStage::Ps { num_params, col_format_fp16_packed, .. } => {
                    assert!(disasm.contains("exp mrt0"), "{name}:\n{disasm}");
                    if num_params > 0 {
                        assert!(disasm.contains("lds_param_load"), "{name}:\n{disasm}");
                        assert!(disasm.contains("image_sample_lz"), "{name}:\n{disasm}");
                    }
                    if col_format_fp16_packed {
                        assert!(disasm.contains("v_cvt_pk_rtz_f16_f32"), "{name}:\n{disasm}");
                    }
                }
            }
        }
    }

    #[test]
    fn live_3d_solid_clear_quad_and_scissor_on_navi31() {
        let Some(dev) = open_test_navi31() else {
            return;
        };
        let mut ctx = Basic3dContext::new(dev.clone()).expect("create Basic3dContext");
        assert!(ctx.upload_ubo_bytes(&[]).is_err());
        let target = LinearVramTarget::new(&dev, 64, 64, LinearColorFormat::Argb8888);

        let mut pm4 = Pm4Builder::new();
        emit_3d_preamble(&mut pm4, &ctx.attr_ring);
        emit_bind_color_target(&mut pm4, &target.cb_regs, 64, 64);
        emit_blend_mode(&mut pm4, BlendMode::None);

        let ubo_clear = emit_solid_quad(
            &ctx,
            &mut pm4,
            &QuadVertexUniforms::fullscreen(),
            [0.2, 0.4, 0.6, 1.0],
            target.cb_regs.fp16_packed_export,
        );
        let ubo_red = emit_solid_quad(
            &ctx,
            &mut pm4,
            &QuadVertexUniforms::pixel_rect(10.0, 10.0, 20.0, 20.0, 64.0, 64.0),
            [1.0, 0.0, 0.0, 1.0],
            target.cb_regs.fp16_packed_export,
        );
        emit_scissor(&mut pm4, ScissorRect { x: 30, y: 30, width: 15, height: 15 });
        let ubo_green = emit_solid_quad(
            &ctx,
            &mut pm4,
            &QuadVertexUniforms::pixel_rect(25.0, 25.0, 30.0, 30.0, 64.0, 64.0),
            [0.0, 1.0, 0.0, 1.0],
            target.cb_regs.fp16_packed_export,
        );
        pm4.pws_cb_flush_and_wait(false, false);

        let frame = ctx
            .submit_pm4(&mut pm4, Box::new((ubo_clear, ubo_red, ubo_green)))
            .expect("submit solid/scissor IB");
        frame
            .wait_cpu(READBACK_TIMEOUT)
            .expect("wait solid/scissor IB");

        let pixels = ctx
            .readback_to_rgba8_via_3d_copy(target.surf, LinearColorFormat::Argb8888)
            .expect("readback solid/scissor target");

        let bg = [51, 102, 153, 255];
        let red = [255, 0, 0, 255];
        let green = [0, 255, 0, 255];

        assert_pixel_near(pixel_at(&pixels, 64, 2, 2), bg, 1, "clear background");
        assert_pixel_near(pixel_at(&pixels, 64, 9, 15), bg, 1, "left of red quad");
        assert_pixel_near(pixel_at(&pixels, 64, 10, 10), red, 1, "red quad top-left");
        assert_pixel_near(pixel_at(&pixels, 64, 15, 15), red, 1, "red quad center");
        assert_pixel_near(pixel_at(&pixels, 64, 29, 29), red, 1, "red quad bottom-right");
        assert_pixel_near(pixel_at(&pixels, 64, 30, 15), bg, 1, "right of red quad");

        assert_pixel_near(pixel_at(&pixels, 64, 26, 35), bg, 1, "clipped left of scissor");
        assert_pixel_near(pixel_at(&pixels, 64, 35, 26), bg, 1, "clipped above scissor");
        assert_pixel_near(pixel_at(&pixels, 64, 30, 30), green, 1, "scissor top-left");
        assert_pixel_near(pixel_at(&pixels, 64, 44, 44), green, 1, "scissor bottom-right");
        assert_pixel_near(pixel_at(&pixels, 64, 45, 35), bg, 1, "clipped right of scissor");
        assert_pixel_near(pixel_at(&pixels, 64, 35, 45), bg, 1, "clipped below scissor");
    }

    #[test]
    fn live_3d_hardware_blend_modes_on_navi31() {
        let Some(dev) = open_test_navi31() else {
            return;
        };
        let mut ctx = Basic3dContext::new(dev.clone()).expect("create Basic3dContext");
        assert!(ctx.upload_ubo_bytes(&[]).is_err());
        let target = LinearVramTarget::new(&dev, 64, 64, LinearColorFormat::Argb8888);

        let mut pm4 = Pm4Builder::new();
        emit_3d_preamble(&mut pm4, &ctx.attr_ring);
        emit_bind_color_target(&mut pm4, &target.cb_regs, 64, 64);

        // Background: (0.2, 0.4, 0.8, 1.0)
        emit_blend_mode(&mut pm4, BlendMode::None);
        let ubo_bg = emit_solid_quad(
            &ctx,
            &mut pm4,
            &QuadVertexUniforms::fullscreen(),
            [0.2, 0.4, 0.8, 1.0],
            target.cb_regs.fp16_packed_export,
        );

        // BlendMode::None at x=[0..20]: src=(0.8, 0.2, 0.1, 0.5) -> overwrites directly
        emit_blend_mode(&mut pm4, BlendMode::None);
        let ubo_none = emit_solid_quad(
            &ctx,
            &mut pm4,
            &QuadVertexUniforms::pixel_rect(0.0, 0.0, 20.0, 64.0, 64.0, 64.0),
            [0.8, 0.2, 0.1, 0.5],
            target.cb_regs.fp16_packed_export,
        );

        // BlendMode::Premultiplied at x=[20..42]: src=(0.5, 0.1, 0.0, 0.5)
        // out = src + dst * (1 - 0.5) = (0.5 + 0.1, 0.1 + 0.2, 0.0 + 0.4, 0.5 + 0.5) = (0.6, 0.3, 0.4, 1.0)
        emit_blend_mode(&mut pm4, BlendMode::Premultiplied);
        let ubo_premul = emit_solid_quad(
            &ctx,
            &mut pm4,
            &QuadVertexUniforms::pixel_rect(20.0, 0.0, 22.0, 64.0, 64.0, 64.0),
            [0.5, 0.1, 0.0, 0.5],
            target.cb_regs.fp16_packed_export,
        );

        // BlendMode::SrcOver at x=[42..64]: src=(1.0, 0.2, 0.0, 0.5)
        // out.rgb = src.rgb * 0.5 + dst.rgb * 0.5 = (0.6, 0.3, 0.4), out.a = 0.5 + 1.0 * 0.5 = 1.0
        emit_blend_mode(&mut pm4, BlendMode::SrcOver);
        let ubo_srcover = emit_solid_quad(
            &ctx,
            &mut pm4,
            &QuadVertexUniforms::pixel_rect(42.0, 0.0, 22.0, 64.0, 64.0, 64.0),
            [1.0, 0.2, 0.0, 0.5],
            target.cb_regs.fp16_packed_export,
        );
        pm4.pws_cb_flush_and_wait(false, false);

        let frame = ctx
            .submit_pm4(&mut pm4, Box::new((ubo_bg, ubo_none, ubo_premul, ubo_srcover)))
            .expect("submit blend IB");
        frame.wait_cpu(READBACK_TIMEOUT).expect("wait blend IB");

        let pixels = ctx
            .readback_to_rgba8_via_3d_copy(target.surf, LinearColorFormat::Argb8888)
            .expect("readback blend target");

        assert_pixel_near(pixel_at(&pixels, 64, 10, 32), [204, 51, 26, 128], 1, "BlendMode::None");
        assert_pixel_near(
            pixel_at(&pixels, 64, 30, 32),
            [153, 77, 102, 255],
            1,
            "BlendMode::Premultiplied",
        );
        assert_pixel_near(
            pixel_at(&pixels, 64, 52, 32),
            [153, 77, 102, 255],
            1,
            "BlendMode::SrcOver",
        );
    }

    #[test]
    fn live_3d_textured_quad_nearest_and_bilinear_on_navi31() {
        let Some(dev) = open_test_navi31() else {
            return;
        };
        let mut ctx = Basic3dContext::new(dev.clone()).expect("create Basic3dContext");
        assert!(ctx.upload_ubo_bytes(&[]).is_err());

        // 2x2 checkerboard texture in GttWriteCombined (stride=256)
        let tex_stride = 256u32;
        let mut tex_bo = dev
            .alloc_bo(
                BoDomain::GttWriteCombined,
                VaZone::Main,
                u64::from(tex_stride * 2).max(4096),
                256,
                true,
                false,
            )
            .expect("alloc 2x2 texture BO");
        let tex_va = tex_bo.va().expect("texture VA");
        {
            let slice = tex_bo.as_mut_slice().expect("texture mapped");
            // (0,0) = Red, (1,0) = Green
            slice[0..4].copy_from_slice(&[255, 0, 0, 255]);
            slice[4..8].copy_from_slice(&[0, 255, 0, 255]);
            // (0,1) = Blue, (1,1) = White
            let row1 = tex_stride as usize;
            slice[row1..row1 + 4].copy_from_slice(&[0, 0, 255, 255]);
            slice[row1 + 4..row1 + 8].copy_from_slice(&[255, 255, 255, 255]);
        }
        let tex_surf =
            LinearSurfaceDesc { va: tex_va, width: 2, height: 2, stride_bytes: tex_stride };

        let target = LinearVramTarget::new(&dev, 64, 32, LinearColorFormat::Abgr8888);
        let mut pm4 = Pm4Builder::new();
        emit_3d_preamble(&mut pm4, &ctx.attr_ring);
        emit_bind_color_target(&mut pm4, &target.cb_regs, 64, 32);
        emit_blend_mode(&mut pm4, BlendMode::None);

        // Left half [0..32, 0..32]: Nearest
        let ubo_nearest = emit_textured_quad(
            &ctx,
            &mut pm4,
            &QuadVertexUniforms::pixel_rect(0.0, 0.0, 32.0, 32.0, 64.0, 32.0),
            tex_surf,
            LinearColorFormat::Abgr8888,
            SamplerFilter::Nearest,
            1.0,
            false,
            target.cb_regs.fp16_packed_export,
        );
        // Right half [32..63, 0..31]: Bilinear (odd 31x31 size so pixel (47, 15) center is exact u=0.5, v=0.5)
        let ubo_linear = emit_textured_quad(
            &ctx,
            &mut pm4,
            &QuadVertexUniforms::pixel_rect(32.0, 0.0, 31.0, 31.0, 64.0, 32.0),
            tex_surf,
            LinearColorFormat::Abgr8888,
            SamplerFilter::Linear,
            1.0,
            false,
            target.cb_regs.fp16_packed_export,
        );
        pm4.pws_cb_flush_and_wait(false, false);

        let frame = ctx
            .submit_pm4(&mut pm4, Box::new((tex_bo, ubo_nearest, ubo_linear)))
            .expect("submit textured quad IB");
        frame
            .wait_cpu(READBACK_TIMEOUT)
            .expect("wait textured quad IB");

        let pixels = ctx
            .readback_to_rgba8_via_3d_copy(target.surf, LinearColorFormat::Abgr8888)
            .expect("readback textured target");

        assert_eq!(pixel_at(&pixels, 64, 8, 8), [255, 0, 0, 255]);
        assert_eq!(pixel_at(&pixels, 64, 24, 8), [0, 255, 0, 255]);
        assert_eq!(pixel_at(&pixels, 64, 8, 24), [0, 0, 255, 255]);
        assert_eq!(pixel_at(&pixels, 64, 24, 24), [255, 255, 255, 255]);

        // Pixel (47, 15) has center (47.5, 15.5) -> u = 15.5/31 = 0.5, v = 15.5/31 = 0.5 exact!
        let lin_center = pixel_at(&pixels, 64, 47, 15);
        assert_pixel_near(lin_center, [128, 128, 128, 255], 2, "bilinear midpoint");
        // Verify bilinear at (40, 8) (center of top-left texel, u=8.5/31=0.274, clamped near texel (0,0) = Red)
        assert_pixel_near(
            pixel_at(&pixels, 64, 39, 7),
            [255, 0, 0, 255],
            4,
            "bilinear top-left texel",
        );
    }

    #[test]
    fn live_3d_two_pass_rtt_with_pws_barrier_on_navi31() {
        let Some(dev) = open_test_navi31() else {
            return;
        };
        let mut ctx = Basic3dContext::new(dev.clone()).expect("create Basic3dContext");
        assert!(ctx.upload_ubo_bytes(&[]).is_err());
        let target_a = LinearVramTarget::new(&dev, 64, 64, LinearColorFormat::Argb8888);
        let target_b = LinearVramTarget::new(&dev, 64, 64, LinearColorFormat::Argb8888);

        let mut pm4 = Pm4Builder::new();
        emit_3d_preamble(&mut pm4, &ctx.attr_ring);

        // Pass 1: Render 4 solid quadrants into Target A
        emit_bind_color_target(&mut pm4, &target_a.cb_regs, 64, 64);
        emit_blend_mode(&mut pm4, BlendMode::None);
        let ubo_tl = emit_solid_quad(
            &ctx,
            &mut pm4,
            &QuadVertexUniforms::pixel_rect(0.0, 0.0, 32.0, 32.0, 64.0, 64.0),
            [1.0, 0.0, 0.0, 1.0],
            target_a.cb_regs.fp16_packed_export,
        );
        let ubo_tr = emit_solid_quad(
            &ctx,
            &mut pm4,
            &QuadVertexUniforms::pixel_rect(32.0, 0.0, 32.0, 32.0, 64.0, 64.0),
            [0.0, 1.0, 0.0, 1.0],
            target_a.cb_regs.fp16_packed_export,
        );
        let ubo_bl = emit_solid_quad(
            &ctx,
            &mut pm4,
            &QuadVertexUniforms::pixel_rect(0.0, 32.0, 32.0, 32.0, 64.0, 64.0),
            [0.0, 0.0, 1.0, 1.0],
            target_a.cb_regs.fp16_packed_export,
        );
        let ubo_br = emit_solid_quad(
            &ctx,
            &mut pm4,
            &QuadVertexUniforms::pixel_rect(32.0, 32.0, 32.0, 32.0, 64.0, 64.0),
            [1.0, 1.0, 0.0, 1.0],
            target_a.cb_regs.fp16_packed_export,
        );

        // CB -> GL2 -> TCP barrier inside the SAME IB
        pm4.pws_cb_flush_and_wait(false, false);

        // Pass 2: Sample Target A into Target B (with alpha=0.5, force_opaque_alpha=true)
        emit_bind_color_target(&mut pm4, &target_b.cb_regs, 64, 64);
        emit_blend_mode(&mut pm4, BlendMode::None);
        let ubo_copy = emit_textured_quad(
            &ctx,
            &mut pm4,
            &QuadVertexUniforms::fullscreen(),
            target_a.surf,
            LinearColorFormat::Argb8888,
            SamplerFilter::Nearest,
            0.5,
            true,
            target_b.cb_regs.fp16_packed_export,
        );
        pm4.pws_cb_flush_and_wait(false, false);

        let frame = ctx
            .submit_pm4(&mut pm4, Box::new((ubo_tl, ubo_tr, ubo_bl, ubo_br, ubo_copy)))
            .expect("submit 2-pass RTT IB");
        frame
            .wait_cpu(READBACK_TIMEOUT)
            .expect("wait 2-pass RTT IB");

        let pixels = ctx
            .readback_to_rgba8_via_3d_copy(target_b.surf, LinearColorFormat::Argb8888)
            .expect("readback Target B");

        assert_pixel_near(pixel_at(&pixels, 64, 16, 16), [128, 0, 0, 255], 1, "RTT TL");
        assert_pixel_near(pixel_at(&pixels, 64, 48, 16), [0, 128, 0, 255], 1, "RTT TR");
        assert_pixel_near(pixel_at(&pixels, 64, 16, 48), [0, 0, 128, 255], 1, "RTT BL");
        assert_pixel_near(pixel_at(&pixels, 64, 48, 48), [128, 128, 0, 255], 1, "RTT BR");
    }

    #[test]
    fn live_3d_multiformat_targets_xrgb8_10bit_fp16_on_navi31() {
        let Some(dev) = open_test_navi31() else {
            return;
        };
        let mut ctx = Basic3dContext::new(dev.clone()).expect("create Basic3dContext");
        assert!(ctx.upload_ubo_bytes(&[]).is_err());

        let cases = [
            (LinearColorFormat::Xrgb8888, [0.8, 0.4, 0.2, 0.25], [204, 102, 51, 255]),
            (LinearColorFormat::Argb2101010, [0.8, 0.4, 0.2, 1.0], [204, 102, 51, 255]),
            (LinearColorFormat::Abgr16161616F, [0.75, 0.5, 0.25, 0.8], [191, 128, 64, 204]),
        ];

        for (fmt, input_rgba, expected_u8) in cases {
            let target = LinearVramTarget::new(&dev, 32, 32, fmt);
            assert!(target.cb_regs.fp16_packed_export);
            let mut pm4 = Pm4Builder::new();
            emit_3d_preamble(&mut pm4, &ctx.attr_ring);
            emit_bind_color_target(&mut pm4, &target.cb_regs, 32, 32);
            emit_blend_mode(&mut pm4, BlendMode::None);
            let ubo = emit_solid_quad(
                &ctx,
                &mut pm4,
                &QuadVertexUniforms::fullscreen(),
                input_rgba,
                target.cb_regs.fp16_packed_export,
            );
            pm4.pws_cb_flush_and_wait(false, false);

            let frame = ctx
                .submit_pm4(&mut pm4, Box::new(ubo))
                .expect("submit multiformat IB");
            frame
                .wait_cpu(READBACK_TIMEOUT)
                .expect("wait multiformat IB");

            let pixels = ctx
                .readback_to_rgba8_via_3d_copy(target.surf, fmt)
                .expect("readback multiformat target");
            assert_pixel_near(
                pixel_at(&pixels, 32, 16, 16),
                expected_u8,
                1,
                &format!("format {fmt:?}"),
            );
        }
    }
}
