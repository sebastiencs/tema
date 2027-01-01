//! GFX1100 GPU shader uploader, sub-1 TiB attribute ring, and 3D pipeline state emitter.

#![allow(dead_code)]

use std::rc::Rc;

use crate::render::{
    amdgpu::{
        descriptors::{build_attr_ring_buf_rsrc, CbColorTargetRegs},
        device::AmdGpuDevice,
        memory::{BoDomain, GpuBo},
        pm4::Pm4Builder,
        regs::{
            BlendMode, CB_BLEND0_CONTROL, CB_COLOR0_ATTRIB2, CB_COLOR0_ATTRIB3, CB_COLOR0_BASE,
            CB_COLOR0_BASE_EXT, CB_COLOR0_DCC_BASE, CB_COLOR0_DCC_BASE_EXT, CB_COLOR0_VIEW,
            CB_RMI_GL2_CACHE_CONTROL, DB_ALPHA_TO_MASK, DB_DEPTH_CONTROL, DB_RENDER_CONTROL,
            DB_RENDER_OVERRIDE, DB_RMI_L2_CACHE_CONTROL, DB_SHADER_CONTROL, DB_STENCIL_CONTROL,
            DB_Z_INFO, DI_PT_TRISTRIP, GCR_CNTL_INV_ALL, GE_MAX_OUTPUT_PER_SUBGROUP,
            GE_MAX_VTX_INDX, GE_MIN_VTX_INDX, GE_NGG_SUBGRP_CNTL, GE_STEREO_CNTL, GE_USER_VGPR_EN,
            PA_CL_CLIP_CNTL, PA_CL_NGG_CNTL, PA_CL_VPORT_XSCALE, PA_SC_AA_MASK_X0Y0_X1Y0,
            PA_SC_CENTROID_PRIORITY_0, PA_SC_CLIPRECT_RULE, PA_SC_EDGERULE, PA_SC_MODE_CNTL_0,
            PA_SC_NGG_MODE_CNTL, PA_SC_SCREEN_SCISSOR_TL, PA_SC_VPORT_SCISSOR_0_TL,
            PA_SC_VPORT_ZMIN_0, PA_SC_WINDOW_OFFSET, PA_SC_WINDOW_SCISSOR_TL,
            PA_SU_LINE_STIPPLE_VALUE, PA_SU_SMALL_PRIM_FILTER_CNTL, SPI_BARYC_CNTL,
            SPI_GS_THROTTLE_CNTL1, SPI_PS_INPUT_CNTL_0, SPI_PS_INPUT_ENA, SPI_PS_IN_CONTROL,
            SPI_SHADER_COL_FORMAT, SPI_SHADER_IDX_FORMAT, SPI_SHADER_PGM_LO_ES,
            SPI_SHADER_PGM_LO_GS, SPI_SHADER_PGM_RSRC1_GS, SPI_SHADER_PGM_RSRC3_GS,
            SPI_SHADER_PGM_RSRC3_PS, SPI_SHADER_PGM_RSRC4_GS, SPI_SHADER_PGM_RSRC4_PS,
            SPI_SHADER_REQ_CTRL_PS, SPI_SHADER_USER_ACCUM_ESGS_0, SPI_SHADER_USER_ACCUM_PS_0,
            SPI_SHADER_USER_DATA_GS_0, SPI_SHADER_USER_DATA_PS_0, SPI_TMPRING_SIZE,
            SPI_VS_OUT_CONFIG, SX_BLEND_OPT_EPSILON, SX_PS_DOWNCONVERT, SX_PS_DOWNCONVERT_CONTROL,
            VGT_DRAW_PAYLOAD_CNTL, VGT_ESGS_RING_ITEMSIZE, VGT_GS_INSTANCE_CNT,
            VGT_GS_MAX_VERT_OUT, VGT_GS_OUT_PRIM_TRISTRIP, VGT_GS_OUT_PRIM_TYPE,
            VGT_PRIMITIVEID_EN, VGT_PRIMITIVE_TYPE, VGT_REUSE_OFF, VGT_SHADER_STAGES_EN,
            VGT_SHADER_STAGES_EN_NGG_PASSTHRU_W32,
        },
        va::VaZone,
    },
    amdgpu_isa::{ir::ShaderStage, lower::CompiledShader},
};

pub const SHADER_PREFETCH_PAD_DWORDS: usize = 96; // 384 bytes of s_code_end (0xBF9F_0000)
pub const S_CODE_END: u32 = 0xBF9F_0000;
pub const ATTR_RING_SIZE_PER_SE: u32 = 512 * 1024; // 512 KiB per SE (8 * 64 KiB; 3 MiB total on 6-SE Navi 31)

const MAX_ATTR_RING_BYTES: u32 = 16 * 1024 * 1024;
const MAX_SCISSOR_COORD: u32 = 16384;

pub struct GpuShader {
    bo: GpuBo,
    stage: ShaderStage,
    pgm_rsrc1: u32,
    pgm_rsrc2: u32,
    inst_pref_size: u32,
    uses_discard: bool,
    num_params: u8,
}

impl GpuShader {
    pub fn upload(device: &Rc<AmdGpuDevice>, compiled: &CompiledShader) -> Result<Self, String> {
        if compiled.code.is_empty() {
            return Err("cannot upload empty compiled shader".to_string());
        }
        if compiled.num_params > 32 {
            return Err(format!(
                "compiled shader num_params ({}) exceeds hardware limit 32",
                compiled.num_params
            ));
        }

        let code_bytes = compiled
            .code
            .len()
            .checked_mul(4)
            .ok_or_else(|| "compiled shader byte size overflow".to_string())?;
        let pad_bytes = SHADER_PREFETCH_PAD_DWORDS * 4;
        let needed_bytes = code_bytes
            .checked_add(pad_bytes)
            .ok_or_else(|| "compiled shader padded byte size overflow".to_string())?;
        let total_bytes = (needed_bytes as u64).max(4096);

        let mut bo = device.alloc_bo(
            BoDomain::GttWriteCombined,
            VaZone::Main,
            total_bytes,
            256,
            true,
            true,
        )?;
        let _va = bo
            .va()
            .ok_or_else(|| "shader BO missing GPU VA".to_string())?;
        let dst = bo
            .as_mut_slice()
            .ok_or_else(|| "shader BO missing CPU mapping".to_string())?;
        if dst.len() < needed_bytes {
            return Err(format!(
                "shader BO CPU mapping ({} bytes) smaller than required ({needed_bytes} bytes)",
                dst.len()
            ));
        }

        for (i, &dword) in compiled.code.iter().enumerate() {
            let off = i * 4;
            dst[off..off + 4].copy_from_slice(&dword.to_le_bytes());
        }
        let s_code_end_le = S_CODE_END.to_le_bytes();
        for i in 0..SHADER_PREFETCH_PAD_DWORDS {
            let off = code_bytes + i * 4;
            dst[off..off + 4].copy_from_slice(&s_code_end_le);
        }

        let inst_pref_size = u32::try_from(code_bytes.div_ceil(128))
            .unwrap_or(63)
            .min(63);

        Ok(Self {
            bo,
            stage: compiled.stage,
            pgm_rsrc1: compiled.pgm_rsrc1,
            pgm_rsrc2: compiled.pgm_rsrc2,
            inst_pref_size,
            uses_discard: compiled.uses_discard,
            num_params: compiled.num_params,
        })
    }

    pub fn va(&self) -> u64 {
        self.bo.va().expect("shader BO has GPU VA")
    }

    pub fn stage(&self) -> ShaderStage {
        self.stage
    }

    pub fn pgm_rsrc1(&self) -> u32 {
        self.pgm_rsrc1
    }

    pub fn pgm_rsrc2(&self) -> u32 {
        self.pgm_rsrc2
    }

    pub fn inst_pref_size(&self) -> u32 {
        self.inst_pref_size
    }

    pub fn uses_discard(&self) -> bool {
        self.uses_discard
    }

    pub fn num_params(&self) -> u8 {
        self.num_params
    }

    pub fn col_format_fp16_packed(&self) -> bool {
        matches!(self.stage, ShaderStage::Ps { col_format_fp16_packed: true, .. })
    }
}

pub struct AttributeRing {
    bo: GpuBo,
    size_per_se: u32,
    total_bytes: u32,
    buf_rsrc: [u32; 4],
}

impl AttributeRing {
    pub fn new(device: &Rc<AmdGpuDevice>) -> Result<Self, String> {
        let num_se = device.info().num_shader_engines.max(1);
        let size_per_se = ATTR_RING_SIZE_PER_SE;
        let total_bytes = size_per_se
            .checked_mul(num_se)
            .ok_or_else(|| format!("attribute ring total_bytes overflows u32 for {num_se} SEs"))?;
        if total_bytes > MAX_ATTR_RING_BYTES {
            return Err(format!(
                "attribute ring total_bytes ({total_bytes}) exceeds 16 MiB limit ({MAX_ATTR_RING_BYTES})"
            ));
        }

        let bo = device.alloc_bo(
            BoDomain::Vram,
            VaZone::Low32BitBase,
            u64::from(total_bytes),
            65536,
            false,
            false,
        )?;
        let va = bo
            .va()
            .ok_or_else(|| "attribute ring BO missing GPU VA".to_string())?;
        let buf_rsrc = build_attr_ring_buf_rsrc(va, total_bytes)?;

        Ok(Self { bo, size_per_se, total_bytes, buf_rsrc })
    }

    pub fn va(&self) -> u64 {
        self.bo.va().expect("attribute ring BO has GPU VA")
    }

    pub fn size_per_se(&self) -> u32 {
        self.size_per_se
    }

    pub fn total_bytes(&self) -> u32 {
        self.total_bytes
    }

    pub fn buf_rsrc(&self) -> [u32; 4] {
        self.buf_rsrc
    }

    pub fn spi_attribute_ring_base(&self) -> u32 {
        (self.va() >> 16) as u32
    }

    pub fn spi_attribute_ring_size(&self) -> u32 {
        (((self.size_per_se >> 16) - 1) & 0xFF) | (1 << 17)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScissorRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

pub fn emit_3d_preamble(pm4: &mut Pm4Builder, attr_ring: &AttributeRing) {
    pm4.context_control();
    pm4.clear_state();
    pm4.acquire_mem_gcr(GCR_CNTL_INV_ALL);
    pm4.num_instances(1);

    // Attribute ring & GS throttle UCONFIG registers (0xC444..=0xC447)
    pm4.set_uconfig_reg_seq(
        SPI_GS_THROTTLE_CNTL1,
        &[
            0x1235_5123,
            0x0001_544D,
            attr_ring.spi_attribute_ring_base(),
            attr_ring.spi_attribute_ring_size(),
        ],
    );

    // UCONFIG static defaults
    pm4.set_uconfig_reg(VGT_PRIMITIVE_TYPE, DI_PT_TRISTRIP);
    pm4.set_uconfig_reg_seq(GE_MIN_VTX_INDX, &[0, 0, 4]);
    pm4.set_uconfig_reg_seq(GE_MAX_VTX_INDX, &[0xFFFF_FFFF, 0, 0x1F81_0080]);
    pm4.set_uconfig_reg_seq(GE_STEREO_CNTL, &[0, 0]);
    pm4.set_uconfig_reg(GE_USER_VGPR_EN, 0);
    pm4.set_uconfig_reg(VGT_GS_OUT_PRIM_TYPE, VGT_GS_OUT_PRIM_TRISTRIP);
    pm4.set_uconfig_reg_seq(PA_SU_LINE_STIPPLE_VALUE, &[0, 0]);

    // SH static defaults
    pm4.set_sh_reg(SPI_SHADER_REQ_CTRL_PS, 0x0000_0007);
    pm4.set_sh_reg_seq(SPI_SHADER_USER_ACCUM_PS_0, &[0; 4]);
    pm4.set_sh_reg_seq(SPI_SHADER_USER_ACCUM_ESGS_0, &[0; 4]);
    pm4.set_sh_reg_seq(SPI_SHADER_PGM_LO_GS, &[0, 0]);

    // Context static defaults (verified against gc_11_0_0_{offset,sh_mask}.h & clearstate_gfx11.h)
    pm4.set_context_reg_seq(DB_RENDER_CONTROL, &[0, 0]);
    pm4.set_context_reg_seq(DB_RENDER_OVERRIDE, &[0, 0]);
    pm4.set_context_reg_seq(DB_Z_INFO, &[0, 0]);
    pm4.set_context_reg(DB_RMI_L2_CACHE_CONTROL, 0x0015_0055);
    pm4.set_context_reg(DB_STENCIL_CONTROL, 0);
    pm4.set_context_reg_seq(DB_DEPTH_CONTROL, &[0, 0, 0x00CC_0010]);
    pm4.set_context_reg(DB_ALPHA_TO_MASK, 0);

    pm4.set_context_reg(PA_SC_WINDOW_OFFSET, 0);
    pm4.set_context_reg(PA_SC_CLIPRECT_RULE, 0x0000_FFFF);
    pm4.set_context_reg_seq(PA_SC_EDGERULE, &[0xAA99_AAAA, 0, 0xF, 0xF, 0x8000_0000, 0x4000_4000]);
    pm4.set_context_reg_seq(PA_SC_VPORT_ZMIN_0, &[0.0f32.to_bits(), 1.0f32.to_bits()]);
    pm4.set_context_reg_seq(CB_RMI_GL2_CACHE_CONTROL, &[0x0055_0055, 0, 0, 0, 0]);

    pm4.set_context_reg(SX_PS_DOWNCONVERT_CONTROL, 0xFF);
    pm4.set_context_reg_seq(SX_BLEND_OPT_EPSILON, &[0, 0]);

    pm4.set_context_reg_seq(PA_CL_CLIP_CNTL, &[0x0C08_0000, 0, 0x0000_043F, 0]);
    pm4.set_context_reg(PA_SU_SMALL_PRIM_FILTER_CNTL, 1);
    pm4.set_context_reg(PA_CL_NGG_CNTL, 0);
    pm4.set_context_reg_seq(PA_SC_MODE_CNTL_0, &[2, 0]);

    let one_f32_bits = 1.0f32.to_bits();
    pm4.set_context_reg_seq(
        PA_SC_CENTROID_PRIORITY_0,
        &[0, 0, 0x1000, 0, 0x5, one_f32_bits, one_f32_bits, one_f32_bits, one_f32_bits],
    );
    pm4.set_context_reg_seq(
        PA_SC_AA_MASK_X0Y0_X1Y0,
        &[0xFFFF_FFFF, 0xFFFF_FFFF, 0, 0x19FC_0123, 0x03FF_0010],
    );
    pm4.set_context_reg_seq(PA_SC_NGG_MODE_CNTL, &[0x0000_0010, 0]);

    pm4.set_context_reg(GE_MAX_OUTPUT_PER_SUBGROUP, 128);
    pm4.set_context_reg(GE_NGG_SUBGRP_CNTL, 1);
    pm4.set_context_reg(VGT_ESGS_RING_ITEMSIZE, 1);
    pm4.set_context_reg(VGT_REUSE_OFF, 0);
    pm4.set_context_reg(VGT_DRAW_PAYLOAD_CNTL, 0);
    pm4.set_context_reg(VGT_PRIMITIVEID_EN, 0);
    pm4.set_context_reg(VGT_GS_MAX_VERT_OUT, 0);
    pm4.set_context_reg(VGT_GS_INSTANCE_CNT, 4);
    pm4.set_context_reg(VGT_SHADER_STAGES_EN, VGT_SHADER_STAGES_EN_NGG_PASSTHRU_W32);

    pm4.set_context_reg_seq(SPI_SHADER_IDX_FORMAT, &[1, 4, 0]);
    pm4.set_context_reg_seq(SPI_PS_INPUT_ENA, &[2, 2, 0]);
    pm4.set_context_reg(SPI_BARYC_CNTL, 0);
    pm4.set_context_reg(SPI_TMPRING_SIZE, 0);
}

pub fn emit_bind_color_target(
    pm4: &mut Pm4Builder,
    regs: &CbColorTargetRegs,
    width: u32,
    height: u32,
) {
    pm4.set_context_reg(CB_COLOR0_BASE, regs.base);
    pm4.set_context_reg_seq(
        CB_COLOR0_VIEW,
        &[regs.view, regs.info, regs.attrib, regs.fdcc_control],
    );
    pm4.set_context_reg(CB_COLOR0_DCC_BASE, regs.dcc_base);
    pm4.set_context_reg(CB_COLOR0_BASE_EXT, regs.base_ext);
    pm4.set_context_reg(CB_COLOR0_DCC_BASE_EXT, regs.dcc_base_ext);
    pm4.set_context_reg(CB_COLOR0_ATTRIB2, regs.attrib2);
    pm4.set_context_reg(CB_COLOR0_ATTRIB3, regs.attrib3);

    pm4.set_context_reg(SPI_SHADER_COL_FORMAT, regs.spi_col_format);
    pm4.set_context_reg(SX_PS_DOWNCONVERT, regs.sx_downconvert);

    let w = width.min(MAX_SCISSOR_COORD);
    let h = height.min(MAX_SCISSOR_COORD);
    let br = (h << 16) | w;
    pm4.set_context_reg_seq(PA_SC_SCREEN_SCISSOR_TL, &[0, br]);
    pm4.set_context_reg_seq(PA_SC_WINDOW_SCISSOR_TL, &[0x8000_0000, br]);

    let half_w = (width as f32 * 0.5).to_bits();
    let half_h = (height as f32 * 0.5).to_bits();
    pm4.set_context_reg_seq(
        PA_CL_VPORT_XSCALE,
        &[half_w, half_w, half_h, half_h, 1.0f32.to_bits(), 0.0f32.to_bits()],
    );

    emit_scissor(pm4, ScissorRect { x: 0, y: 0, width, height });
}

pub fn emit_scissor(pm4: &mut Pm4Builder, scissor: ScissorRect) {
    let x0 = scissor.x.min(MAX_SCISSOR_COORD);
    let y0 = scissor.y.min(MAX_SCISSOR_COORD);
    let x1 = scissor
        .x
        .saturating_add(scissor.width)
        .min(MAX_SCISSOR_COORD);
    let y1 = scissor
        .y
        .saturating_add(scissor.height)
        .min(MAX_SCISSOR_COORD);
    let tl = (1u32 << 31) | (y0 << 16) | x0;
    let br = (y1 << 16) | x1;
    pm4.set_context_reg_seq(PA_SC_VPORT_SCISSOR_0_TL, &[tl, br]);
}

pub fn emit_blend_mode(pm4: &mut Pm4Builder, mode: BlendMode) {
    pm4.set_context_reg(CB_BLEND0_CONTROL, mode.cb_blend0_control());
}

pub fn emit_bind_shaders(pm4: &mut Pm4Builder, gs: &GpuShader, ps: &GpuShader) {
    assert!(
        matches!(gs.stage(), ShaderStage::NggGs { .. }),
        "gs must have ShaderStage::NggGs, got {:?}",
        gs.stage()
    );
    assert!(
        matches!(ps.stage(), ShaderStage::Ps { .. }),
        "ps must have ShaderStage::Ps, got {:?}",
        ps.stage()
    );
    assert!(gs.num_params() <= 32, "GS num_params ({}) exceeds hardware limit 32", gs.num_params());
    assert!(
        gs.num_params() >= ps.num_params(),
        "GS num_params ({}) must be >= PS num_params ({})",
        gs.num_params(),
        ps.num_params()
    );

    let gs_va = gs.va();
    pm4.set_sh_reg_seq(SPI_SHADER_PGM_LO_ES, &[(gs_va >> 8) as u32, ((gs_va >> 40) & 0xFF) as u32]);
    pm4.set_sh_reg_seq(SPI_SHADER_PGM_RSRC1_GS, &[gs.pgm_rsrc1(), gs.pgm_rsrc2()]);
    pm4.set_sh_reg(SPI_SHADER_PGM_RSRC3_GS, 0x003F_FFFF);
    pm4.set_sh_reg(SPI_SHADER_PGM_RSRC4_GS, 0x0000_0001 | ((gs.inst_pref_size() & 0x3F) << 23));

    let ps_va = ps.va();
    pm4.set_sh_reg_seq(
        SPI_SHADER_PGM_RSRC3_PS,
        &[
            0x007F_FFFF,
            (ps_va >> 8) as u32,
            ((ps_va >> 40) & 0xFF) as u32,
            ps.pgm_rsrc1(),
            ps.pgm_rsrc2(),
        ],
    );
    pm4.set_sh_reg(SPI_SHADER_PGM_RSRC4_PS, 0x0000_FFFF | ((ps.inst_pref_size() & 0x3F) << 16));

    const PS_INPUT_CNTLS: [u32; 32] = [
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24,
        25, 26, 27, 28, 29, 30, 31,
    ];
    let gs_params = u32::from(gs.num_params());
    let ps_params = u32::from(ps.num_params());
    let spi_vs_out_config = ((gs_params.max(1) - 1) << 1) | if gs_params == 0 { 1 << 7 } else { 0 };
    pm4.set_context_reg(SPI_VS_OUT_CONFIG, spi_vs_out_config);
    pm4.set_context_reg(SPI_PS_IN_CONTROL, 0x0000_8000 | ps_params);
    if ps_params > 0 {
        pm4.set_context_reg_seq(SPI_PS_INPUT_CNTL_0, &PS_INPUT_CNTLS[..ps_params as usize]);
    }
    pm4.set_context_reg(DB_SHADER_CONTROL, (1 << 4) | if ps.uses_discard() { 1 << 6 } else { 0 });
}

pub fn emit_gs_user_data(pm4: &mut Pm4Builder, start_slot: u32, dwords: &[u32]) {
    if dwords.is_empty() {
        return;
    }
    assert!(
        (start_slot as usize) + dwords.len() <= 32,
        "GS user data range out of bounds: start_slot={start_slot}, len={}",
        dwords.len()
    );
    pm4.set_sh_reg_seq(SPI_SHADER_USER_DATA_GS_0 + start_slot, dwords);
}

pub fn emit_ps_user_data(pm4: &mut Pm4Builder, start_slot: u32, dwords: &[u32]) {
    if dwords.is_empty() {
        return;
    }
    assert!(
        (start_slot as usize) + dwords.len() <= 32,
        "PS user data range out of bounds: start_slot={start_slot}, len={}",
        dwords.len()
    );
    pm4.set_sh_reg_seq(SPI_SHADER_USER_DATA_PS_0 + start_slot, dwords);
}

pub fn emit_draw_quad(pm4: &mut Pm4Builder) {
    pm4.draw_index_auto(4);
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use {
        super::*,
        crate::render::{
            amdgpu::{
                descriptors::{build_cb_color0_linear, LinearColorFormat, LinearSurfaceDesc},
                open_test_navi31,
                pm4::{
                    pkt3_header, DI_SRC_SEL_AUTO_INDEX, PKT3_ACQUIRE_MEM, PKT3_CLEAR_STATE,
                    PKT3_CONTEXT_CONTROL, PKT3_DRAW_INDEX_AUTO, PKT3_NUM_INSTANCES,
                    PKT3_SET_CONTEXT_REG, PKT3_SET_SH_REG, PKT3_SET_UCONFIG_REG,
                },
                regs::{
                    CB_BLEND_RED, CB_COLOR0_ATTRIB, CB_COLOR0_FDCC_CONTROL, CB_COLOR0_INFO,
                    CB_COLOR_CONTROL, CB_SHADER_MASK, CB_TARGET_MASK, DB_COUNT_CONTROL, DB_EQAA,
                    DB_RENDER_OVERRIDE2, DB_STENCIL_INFO, GE_CNTL, GE_INDX_OFFSET,
                    GE_MULTI_PRIM_IB_RESET_EN, GE_PC_ALLOC, PA_CL_GB_VERT_CLIP_ADJ,
                    PA_CL_VS_OUT_CNTL, PA_CL_VTE_CNTL, PA_SC_AA_CONFIG, PA_SC_BINNER_CNTL_0,
                    PA_SC_BINNER_CNTL_1, PA_SC_BINNER_CNTL_2, PA_SC_GENERIC_SCISSOR_BR,
                    PA_SC_GENERIC_SCISSOR_TL, PA_SC_LINE_CNTL, PA_SC_LINE_STIPPLE_STATE,
                    PA_SC_MODE_CNTL_1, PA_SC_SCREEN_SCISSOR_BR, PA_SC_SHADER_CONTROL,
                    PA_SC_VPORT_SCISSOR_0_BR, PA_SC_VPORT_ZMAX_0, PA_SC_WINDOW_SCISSOR_BR,
                    PA_SU_HARDWARE_SCREEN_OFFSET, PA_SU_SC_MODE_CNTL, PA_SU_VTX_CNTL,
                    SPI_ATTRIBUTE_RING_BASE, SPI_ATTRIBUTE_RING_SIZE, SPI_GS_THROTTLE_CNTL2,
                    SPI_INTERP_CONTROL_0, SPI_PS_INPUT_ADDR, SPI_SHADER_PGM_HI_ES,
                    SPI_SHADER_PGM_HI_GS, SPI_SHADER_PGM_HI_PS, SPI_SHADER_PGM_LO_PS,
                    SPI_SHADER_PGM_RSRC1_PS, SPI_SHADER_PGM_RSRC2_GS, SPI_SHADER_PGM_RSRC2_PS,
                    SPI_SHADER_POS_FORMAT, SPI_SHADER_Z_FORMAT, SX_BLEND_OPT_CONTROL,
                    VGT_INSTANCE_BASE_ID,
                },
            },
            amdgpu_isa::{ir::IrBuilder, lower::compile_shader},
        },
    };

    #[derive(Default)]
    struct DecodedPm4 {
        opcodes: Vec<u8>,
        sh_regs: BTreeMap<u32, u32>,
        context_regs: BTreeMap<u32, u32>,
        uconfig_regs: BTreeMap<u32, u32>,
        acquire_gcr: Vec<u32>,
        num_instances: Vec<u32>,
        draws: Vec<(u32, u32)>,
    }

    fn decode_pm4(words: &[u32]) -> DecodedPm4 {
        let mut out = DecodedPm4::default();
        let mut idx = 0;
        while idx < words.len() {
            let hdr = words[idx];
            assert_eq!(hdr >> 30, 3, "expected Type-3 PM4 packet at dword {idx}: {hdr:#010x}");
            let opcode = ((hdr >> 8) & 0xFF) as u8;
            let body_dwords = (((hdr >> 16) & 0x3FFF) + 1) as usize;
            let body = &words[idx + 1..idx + 1 + body_dwords];
            out.opcodes.push(opcode);

            match opcode {
                PKT3_CONTEXT_CONTROL => assert_eq!(body, &[0x8000_0000, 0x8000_0000]),
                PKT3_CLEAR_STATE => assert_eq!(body, &[0]),
                PKT3_NUM_INSTANCES => {
                    assert_eq!(body.len(), 1);
                    out.num_instances.push(body[0]);
                }
                PKT3_ACQUIRE_MEM => {
                    assert_eq!(body.len(), 7);
                    out.acquire_gcr.push(body[6]);
                }
                PKT3_SET_SH_REG => {
                    let base = 0x2C00 + body[0];
                    for (i, &val) in body[1..].iter().enumerate() {
                        out.sh_regs.insert(base + i as u32, val);
                    }
                }
                PKT3_SET_CONTEXT_REG => {
                    let base = 0xA000 + body[0];
                    for (i, &val) in body[1..].iter().enumerate() {
                        out.context_regs.insert(base + i as u32, val);
                    }
                }
                PKT3_SET_UCONFIG_REG => {
                    let base = 0xC000 + body[0];
                    for (i, &val) in body[1..].iter().enumerate() {
                        out.uconfig_regs.insert(base + i as u32, val);
                    }
                }
                PKT3_DRAW_INDEX_AUTO => {
                    assert_eq!(body.len(), 2);
                    out.draws.push((body[0], body[1]));
                }
                other => panic!("unexpected PM4 opcode {other:#04x}"),
            }
            idx += 1 + body_dwords;
        }
        out
    }

    fn dummy_compiled_gs(num_params: u8, code_dwords: usize) -> CompiledShader {
        CompiledShader {
            stage: ShaderStage::NggGs { user_sgpr_count: 6, pinned_vgpr_count: 6, num_params },
            code: vec![0xBF81_0000; code_dwords],
            num_sgprs: 16,
            num_vgprs: 8,
            pgm_rsrc1: (0xF0 << 12) | (1 << 21) | (1 << 25) | (1 << 27),
            pgm_rsrc2: 6 << 1,
            uses_discard: false,
            num_params,
        }
    }

    fn dummy_compiled_ps(
        num_params: u8,
        uses_discard: bool,
        col_format_fp16_packed: bool,
        code_dwords: usize,
    ) -> CompiledShader {
        CompiledShader {
            stage: ShaderStage::Ps { user_sgpr_count: 4, num_params, col_format_fp16_packed },
            code: vec![0xBF81_0000; code_dwords],
            num_sgprs: 16,
            num_vgprs: 8,
            pgm_rsrc1: (0xF0 << 12) | (1 << 21) | (1 << 25),
            pgm_rsrc2: 4 << 1,
            uses_discard,
            num_params,
        }
    }

    #[test]
    fn pipeline_preamble_and_state_emission_match_gfx1100() {
        let Some(dev) = open_test_navi31() else {
            // Even without live Navi 31 hardware, verify all stateless emitters directly.
            verify_stateless_emitters();
            return;
        };

        verify_stateless_emitters();

        let attr_ring = AttributeRing::new(&dev).expect("allocate AttributeRing on Navi 31");
        let mut preamble = Pm4Builder::new();
        emit_3d_preamble(&mut preamble, &attr_ring);
        let d = decode_pm4(preamble.as_slice());

        assert_eq!(
            &d.opcodes[..4],
            &[PKT3_CONTEXT_CONTROL, PKT3_CLEAR_STATE, PKT3_ACQUIRE_MEM, PKT3_NUM_INSTANCES]
        );
        assert_eq!(d.acquire_gcr, vec![GCR_CNTL_INV_ALL]);
        assert_eq!(d.num_instances, vec![1]);

        assert_eq!(d.uconfig_regs[&SPI_GS_THROTTLE_CNTL1], 0x1235_5123);
        assert_eq!(d.uconfig_regs[&SPI_GS_THROTTLE_CNTL2], 0x0001_544D);
        assert_eq!(d.uconfig_regs[&SPI_ATTRIBUTE_RING_BASE], attr_ring.spi_attribute_ring_base());
        assert_eq!(d.uconfig_regs[&SPI_ATTRIBUTE_RING_SIZE], attr_ring.spi_attribute_ring_size());
        assert_eq!(d.uconfig_regs[&VGT_PRIMITIVE_TYPE], DI_PT_TRISTRIP);
        assert_eq!(d.uconfig_regs[&GE_MIN_VTX_INDX], 0);
        assert_eq!(d.uconfig_regs[&GE_INDX_OFFSET], 0);
        assert_eq!(d.uconfig_regs[&GE_MULTI_PRIM_IB_RESET_EN], 4);
        assert_eq!(d.uconfig_regs[&GE_MAX_VTX_INDX], 0xFFFF_FFFF);
        assert_eq!(d.uconfig_regs[&VGT_INSTANCE_BASE_ID], 0);
        assert_eq!(d.uconfig_regs[&GE_CNTL], 0x1F81_0080);
        assert_eq!(d.uconfig_regs[&GE_STEREO_CNTL], 0);
        assert_eq!(d.uconfig_regs[&GE_PC_ALLOC], 0);
        assert_eq!(d.uconfig_regs[&GE_USER_VGPR_EN], 0);
        assert_eq!(d.uconfig_regs[&VGT_GS_OUT_PRIM_TYPE], VGT_GS_OUT_PRIM_TRISTRIP);
        assert_eq!(d.uconfig_regs[&PA_SU_LINE_STIPPLE_VALUE], 0);
        assert_eq!(d.uconfig_regs[&PA_SC_LINE_STIPPLE_STATE], 0);

        assert_eq!(d.sh_regs[&SPI_SHADER_REQ_CTRL_PS], 0x0000_0007);
        for i in 0..4 {
            assert_eq!(d.sh_regs[&(SPI_SHADER_USER_ACCUM_PS_0 + i)], 0);
            assert_eq!(d.sh_regs[&(SPI_SHADER_USER_ACCUM_ESGS_0 + i)], 0);
        }
        assert_eq!(d.sh_regs[&SPI_SHADER_PGM_LO_GS], 0);
        assert_eq!(d.sh_regs[&SPI_SHADER_PGM_HI_GS], 0);

        assert_eq!(d.context_regs[&DB_RENDER_CONTROL], 0);
        assert_eq!(d.context_regs[&DB_COUNT_CONTROL], 0);
        assert_eq!(d.context_regs[&DB_RENDER_OVERRIDE], 0);
        assert_eq!(d.context_regs[&DB_RENDER_OVERRIDE2], 0);
        assert_eq!(d.context_regs[&DB_Z_INFO], 0);
        assert_eq!(d.context_regs[&DB_STENCIL_INFO], 0);
        assert_eq!(d.context_regs[&DB_RMI_L2_CACHE_CONTROL], 0x0015_0055);
        assert_eq!(d.context_regs[&DB_STENCIL_CONTROL], 0);
        assert_eq!(d.context_regs[&DB_DEPTH_CONTROL], 0);
        assert_eq!(d.context_regs[&DB_EQAA], 0);
        assert_eq!(d.context_regs[&DB_ALPHA_TO_MASK], 0);
        assert_eq!(d.context_regs[&PA_SC_WINDOW_OFFSET], 0);
        assert_eq!(d.context_regs[&PA_SC_CLIPRECT_RULE], 0x0000_FFFF);
        assert_eq!(d.context_regs[&PA_SC_EDGERULE], 0xAA99_AAAA);
        assert_eq!(d.context_regs[&PA_SU_HARDWARE_SCREEN_OFFSET], 0);
        assert_eq!(d.context_regs[&PA_SC_GENERIC_SCISSOR_TL], 0x8000_0000);
        assert_eq!(d.context_regs[&PA_SC_GENERIC_SCISSOR_BR], 0x4000_4000);
        assert_eq!(d.context_regs[&PA_SC_VPORT_ZMIN_0], 0.0f32.to_bits());
        assert_eq!(d.context_regs[&PA_SC_VPORT_ZMAX_0], 1.0f32.to_bits());
        assert_eq!(d.context_regs[&CB_TARGET_MASK], 0xF);
        assert_eq!(d.context_regs[&CB_SHADER_MASK], 0xF);
        assert_eq!(d.context_regs[&CB_RMI_GL2_CACHE_CONTROL], 0x0055_0055);
        assert_eq!(d.context_regs[&CB_BLEND_RED], 0);
        assert_eq!(d.context_regs[&(CB_BLEND_RED + 1)], 0);
        assert_eq!(d.context_regs[&(CB_BLEND_RED + 2)], 0);
        assert_eq!(d.context_regs[&(CB_BLEND_RED + 3)], 0);
        assert_eq!(d.context_regs[&SX_PS_DOWNCONVERT_CONTROL], 0xFF);
        assert_eq!(d.context_regs[&SX_BLEND_OPT_EPSILON], 0);
        assert_eq!(d.context_regs[&SX_BLEND_OPT_CONTROL], 0);
        assert_eq!(d.context_regs[&CB_COLOR_CONTROL], 0x00CC_0010);
        assert_eq!(d.context_regs[&PA_CL_CLIP_CNTL], 0x0C08_0000);
        assert_eq!(d.context_regs[&PA_SU_SC_MODE_CNTL], 0);
        assert_eq!(d.context_regs[&PA_CL_VTE_CNTL], 0x0000_043F);
        assert_eq!(d.context_regs[&PA_CL_VS_OUT_CNTL], 0);
        assert_eq!(d.context_regs[&PA_SU_SMALL_PRIM_FILTER_CNTL], 1);
        assert_eq!(d.context_regs[&PA_CL_NGG_CNTL], 0);
        assert_eq!(d.context_regs[&PA_SC_MODE_CNTL_0], 2);
        assert_eq!(d.context_regs[&PA_SC_MODE_CNTL_1], 0);
        assert_eq!(d.context_regs[&PA_SC_CENTROID_PRIORITY_0], 0);
        assert_eq!(d.context_regs[&(PA_SC_CENTROID_PRIORITY_0 + 1)], 0);
        assert_eq!(d.context_regs[&PA_SC_LINE_CNTL], 0x1000);
        assert_eq!(d.context_regs[&PA_SC_AA_CONFIG], 0);
        assert_eq!(d.context_regs[&PA_SU_VTX_CNTL], 0x5);
        assert_eq!(d.context_regs[&PA_CL_GB_VERT_CLIP_ADJ], 1.0f32.to_bits());
        assert_eq!(d.context_regs[&(PA_CL_GB_VERT_CLIP_ADJ + 1)], 1.0f32.to_bits());
        assert_eq!(d.context_regs[&(PA_CL_GB_VERT_CLIP_ADJ + 2)], 1.0f32.to_bits());
        assert_eq!(d.context_regs[&(PA_CL_GB_VERT_CLIP_ADJ + 3)], 1.0f32.to_bits());
        assert_eq!(d.context_regs[&PA_SC_AA_MASK_X0Y0_X1Y0], 0xFFFF_FFFF);
        assert_eq!(d.context_regs[&(PA_SC_AA_MASK_X0Y0_X1Y0 + 1)], 0xFFFF_FFFF);
        assert_eq!(d.context_regs[&PA_SC_SHADER_CONTROL], 0);
        assert_eq!(d.context_regs[&PA_SC_BINNER_CNTL_0], 0x19FC_0123);
        assert_eq!(d.context_regs[&PA_SC_BINNER_CNTL_1], 0x03FF_0010);
        assert_eq!(d.context_regs[&PA_SC_NGG_MODE_CNTL], 0x0000_0010);
        assert_eq!(d.context_regs[&PA_SC_BINNER_CNTL_2], 0);
        assert_eq!(d.context_regs[&GE_MAX_OUTPUT_PER_SUBGROUP], 128);
        assert_eq!(d.context_regs[&GE_NGG_SUBGRP_CNTL], 1);
        assert_eq!(d.context_regs[&VGT_ESGS_RING_ITEMSIZE], 1);
        assert_eq!(d.context_regs[&VGT_REUSE_OFF], 0);
        assert_eq!(d.context_regs[&VGT_DRAW_PAYLOAD_CNTL], 0);
        assert_eq!(d.context_regs[&VGT_PRIMITIVEID_EN], 0);
        assert_eq!(d.context_regs[&VGT_GS_MAX_VERT_OUT], 0);
        assert_eq!(d.context_regs[&VGT_GS_INSTANCE_CNT], 4);
        assert_eq!(d.context_regs[&VGT_SHADER_STAGES_EN], VGT_SHADER_STAGES_EN_NGG_PASSTHRU_W32);
        assert_eq!(d.context_regs[&SPI_SHADER_IDX_FORMAT], 1);
        assert_eq!(d.context_regs[&SPI_SHADER_POS_FORMAT], 4);
        assert_eq!(d.context_regs[&SPI_SHADER_Z_FORMAT], 0);
        assert_eq!(d.context_regs[&SPI_PS_INPUT_ENA], 2);
        assert_eq!(d.context_regs[&SPI_PS_INPUT_ADDR], 2);
        assert_eq!(d.context_regs[&SPI_INTERP_CONTROL_0], 0);
        assert_eq!(d.context_regs[&SPI_BARYC_CNTL], 0);
        assert_eq!(d.context_regs[&SPI_TMPRING_SIZE], 0);

        // Verify emit_bind_shaders with live uploaded shaders (0 params and 2 params + discard)
        let gs0 = GpuShader::upload(&dev, &dummy_compiled_gs(0, 16)).unwrap();
        let ps0 = GpuShader::upload(&dev, &dummy_compiled_ps(0, false, false, 10)).unwrap();
        let mut sh0 = Pm4Builder::new();
        emit_bind_shaders(&mut sh0, &gs0, &ps0);
        let d0 = decode_pm4(sh0.as_slice());
        assert_eq!(d0.sh_regs[&SPI_SHADER_PGM_LO_ES], (gs0.va() >> 8) as u32);
        assert_eq!(d0.sh_regs[&SPI_SHADER_PGM_HI_ES], ((gs0.va() >> 40) & 0xFF) as u32);
        assert_ne!(d0.sh_regs[&SPI_SHADER_PGM_RSRC1_GS] & (1 << 27), 0); // WGP_MODE preserved
        assert_eq!(d0.sh_regs[&SPI_SHADER_PGM_RSRC2_GS], gs0.pgm_rsrc2());
        assert_eq!(d0.sh_regs[&SPI_SHADER_PGM_RSRC3_GS], 0x003F_FFFF);
        assert_eq!(
            d0.sh_regs[&SPI_SHADER_PGM_RSRC4_GS],
            0x0000_0001 | ((gs0.inst_pref_size() & 0x3F) << 23)
        );
        assert_eq!(d0.sh_regs[&SPI_SHADER_PGM_LO_PS], (ps0.va() >> 8) as u32);
        assert_eq!(d0.sh_regs[&SPI_SHADER_PGM_HI_PS], ((ps0.va() >> 40) & 0xFF) as u32);
        assert_eq!(d0.sh_regs[&SPI_SHADER_PGM_RSRC1_PS], ps0.pgm_rsrc1());
        assert_eq!(d0.sh_regs[&SPI_SHADER_PGM_RSRC2_PS], ps0.pgm_rsrc2());
        assert_eq!(d0.sh_regs[&SPI_SHADER_PGM_RSRC3_PS], 0x007F_FFFF);
        assert_eq!(
            d0.sh_regs[&SPI_SHADER_PGM_RSRC4_PS],
            0x0000_FFFF | ((ps0.inst_pref_size() & 0x3F) << 16)
        );
        assert_eq!(d0.context_regs[&SPI_VS_OUT_CONFIG], 1 << 7);
        assert_eq!(d0.context_regs[&SPI_PS_IN_CONTROL], 0x0000_8000);
        assert!(!d0.context_regs.contains_key(&SPI_PS_INPUT_CNTL_0));
        assert_eq!(d0.context_regs[&DB_SHADER_CONTROL], 1 << 4);

        let gs2 = GpuShader::upload(&dev, &dummy_compiled_gs(2, 64)).unwrap();
        let ps1 = GpuShader::upload(&dev, &dummy_compiled_ps(1, true, true, 40)).unwrap();
        assert!(ps1.col_format_fp16_packed());
        assert!(!ps0.col_format_fp16_packed());
        assert!(!gs2.col_format_fp16_packed());
        let mut sh2 = Pm4Builder::new();
        emit_bind_shaders(&mut sh2, &gs2, &ps1);
        let d2 = decode_pm4(sh2.as_slice());
        // SPI_VS_OUT_CONFIG derived from gs.num_params() (2 -> (2 - 1) << 1 = 2)
        assert_eq!(d2.context_regs[&SPI_VS_OUT_CONFIG], 2);
        // SPI_PS_IN_CONTROL derived from ps.num_params() (1)
        assert_eq!(d2.context_regs[&SPI_PS_IN_CONTROL], 0x0000_8001);
        assert_eq!(d2.context_regs[&SPI_PS_INPUT_CNTL_0], 0);
        assert!(!d2.context_regs.contains_key(&(SPI_PS_INPUT_CNTL_0 + 1)));
        assert_eq!(d2.context_regs[&DB_SHADER_CONTROL], (1 << 4) | (1 << 6));
    }

    fn verify_stateless_emitters() {
        let surf = LinearSurfaceDesc {
            va: 0x0000_1234_5678_9A00,
            width: 800,
            height: 600,
            stride_bytes: 832 * 4,
        };
        let cb_regs = build_cb_color0_linear(surf, LinearColorFormat::Argb8888).unwrap();

        let mut b = Pm4Builder::new();
        emit_bind_color_target(&mut b, &cb_regs, 800, 600);
        let d = decode_pm4(b.as_slice());

        assert_eq!(d.context_regs[&CB_COLOR0_BASE], cb_regs.base);
        assert_eq!(d.context_regs[&CB_COLOR0_VIEW], cb_regs.view);
        assert_eq!(d.context_regs[&CB_COLOR0_INFO], cb_regs.info);
        assert_eq!(d.context_regs[&CB_COLOR0_ATTRIB], cb_regs.attrib);
        assert_eq!(d.context_regs[&CB_COLOR0_FDCC_CONTROL], cb_regs.fdcc_control);
        assert_eq!(d.context_regs[&CB_COLOR0_DCC_BASE], cb_regs.dcc_base);
        assert_eq!(d.context_regs[&CB_COLOR0_BASE_EXT], cb_regs.base_ext);
        assert_eq!(d.context_regs[&CB_COLOR0_DCC_BASE_EXT], cb_regs.dcc_base_ext);
        assert_eq!(d.context_regs[&CB_COLOR0_ATTRIB2], cb_regs.attrib2);
        assert_eq!(d.context_regs[&CB_COLOR0_ATTRIB3], cb_regs.attrib3);
        assert_eq!(d.context_regs[&SPI_SHADER_COL_FORMAT], cb_regs.spi_col_format);
        assert_eq!(d.context_regs[&SX_PS_DOWNCONVERT], cb_regs.sx_downconvert);

        assert_eq!(d.context_regs[&PA_SC_SCREEN_SCISSOR_TL], 0);
        assert_eq!(d.context_regs[&PA_SC_SCREEN_SCISSOR_BR], (600 << 16) | 800);
        assert_eq!(d.context_regs[&PA_SC_WINDOW_SCISSOR_TL], 0x8000_0000);
        assert_eq!(d.context_regs[&PA_SC_WINDOW_SCISSOR_BR], (600 << 16) | 800);

        assert_eq!(d.context_regs[&PA_CL_VPORT_XSCALE], 400.0f32.to_bits());
        assert_eq!(d.context_regs[&(PA_CL_VPORT_XSCALE + 1)], 400.0f32.to_bits());
        assert_eq!(d.context_regs[&(PA_CL_VPORT_XSCALE + 2)], 300.0f32.to_bits());
        assert_eq!(d.context_regs[&(PA_CL_VPORT_XSCALE + 3)], 300.0f32.to_bits());
        assert_eq!(d.context_regs[&(PA_CL_VPORT_XSCALE + 4)], 1.0f32.to_bits());
        assert_eq!(d.context_regs[&(PA_CL_VPORT_XSCALE + 5)], 0.0f32.to_bits());

        assert_eq!(d.context_regs[&PA_SC_VPORT_SCISSOR_0_TL], 0x8000_0000);
        assert_eq!(d.context_regs[&PA_SC_VPORT_SCISSOR_0_BR], (600 << 16) | 800);

        let mut sc = Pm4Builder::new();
        emit_scissor(&mut sc, ScissorRect { x: 10, y: 20, width: 100, height: 200 });
        emit_scissor(&mut sc, ScissorRect { x: 16380, y: 16385, width: 100, height: 100 });
        assert_eq!(
            sc.as_slice(),
            &[
                pkt3_header(PKT3_SET_CONTEXT_REG, 3),
                PA_SC_VPORT_SCISSOR_0_TL - 0xA000,
                0x8000_0000 | (20 << 16) | 10,
                (220 << 16) | 110,
                pkt3_header(PKT3_SET_CONTEXT_REG, 3),
                PA_SC_VPORT_SCISSOR_0_TL - 0xA000,
                0x8000_0000 | (16384 << 16) | 16380,
                (16384 << 16) | 16384,
            ]
        );

        let mut bl = Pm4Builder::new();
        emit_blend_mode(&mut bl, BlendMode::None);
        emit_blend_mode(&mut bl, BlendMode::Premultiplied);
        emit_blend_mode(&mut bl, BlendMode::SrcOver);
        emit_blend_mode(&mut bl, BlendMode::DstOut);
        assert_eq!(
            bl.as_slice(),
            &[
                pkt3_header(PKT3_SET_CONTEXT_REG, 2),
                CB_BLEND0_CONTROL - 0xA000,
                0x0000_0000,
                pkt3_header(PKT3_SET_CONTEXT_REG, 2),
                CB_BLEND0_CONTROL - 0xA000,
                0x6501_0501,
                pkt3_header(PKT3_SET_CONTEXT_REG, 2),
                CB_BLEND0_CONTROL - 0xA000,
                0x6501_0504,
                pkt3_header(PKT3_SET_CONTEXT_REG, 2),
                CB_BLEND0_CONTROL - 0xA000,
                0x6500_0500,
            ]
        );

        let mut ud = Pm4Builder::new();
        emit_gs_user_data(&mut ud, 0, &[]);
        emit_ps_user_data(&mut ud, 0, &[]);
        assert!(ud.is_empty());
        emit_gs_user_data(&mut ud, 2, &[0x1111_2222, 0x3333_4444]);
        emit_ps_user_data(&mut ud, 4, &[0xAAAA_BBBB]);
        emit_draw_quad(&mut ud);
        assert_eq!(
            ud.as_slice(),
            &[
                pkt3_header(PKT3_SET_SH_REG, 3),
                (SPI_SHADER_USER_DATA_GS_0 + 2) - 0x2C00,
                0x1111_2222,
                0x3333_4444,
                pkt3_header(PKT3_SET_SH_REG, 2),
                (SPI_SHADER_USER_DATA_PS_0 + 4) - 0x2C00,
                0xAAAA_BBBB,
                pkt3_header(PKT3_DRAW_INDEX_AUTO, 2),
                4,
                DI_SRC_SEL_AUTO_INDEX,
            ]
        );
    }

    #[test]
    fn live_upload_shader_and_alloc_attribute_ring() {
        let Some(dev) = open_test_navi31() else {
            return;
        };

        // Reject empty compiled shader or num_params > 32
        let empty = dummy_compiled_gs(0, 0);
        assert!(GpuShader::upload(&dev, &empty).is_err());
        let too_many_params = dummy_compiled_gs(33, 4);
        assert!(GpuShader::upload(&dev, &too_many_params).is_err());

        // Compile a real M2 shader and upload it
        let mut b = IrBuilder::new(ShaderStage::Ps {
            user_sgpr_count: 4,
            num_params: 0,
            col_format_fp16_packed: false,
        });
        let s0 = b.pinned_sgpr(0);
        let s1 = b.pinned_sgpr(1);
        let s2 = b.pinned_sgpr(2);
        let s3 = b.pinned_sgpr(3);
        let r = b.vfrom_s(s0);
        let g = b.vfrom_s(s1);
        let bl = b.vfrom_s(s2);
        let a = b.vfrom_s(s3);
        b.export_mrt0([r, g, bl, a]);
        let compiled = compile_shader(&b.finish()).expect("compile solid PS");

        let shader = GpuShader::upload(&dev, &compiled).expect("upload shader BO");
        assert_eq!(shader.va() % 256, 0);
        let code_bytes = compiled.code.len() * 4;
        assert_eq!(shader.inst_pref_size(), ((code_bytes as u32).div_ceil(128)).min(63));
        assert!(!shader.col_format_fp16_packed());
        assert_eq!(shader.num_params(), 0);
        assert!(!shader.uses_discard());

        let mapped = shader.bo.as_slice().expect("shader BO has CPU slice");
        for (i, &dw) in compiled.code.iter().enumerate() {
            let off = i * 4;
            assert_eq!(
                u32::from_le_bytes(mapped[off..off + 4].try_into().unwrap()),
                dw,
                "code dword mismatch at {i}"
            );
        }
        for i in 0..SHADER_PREFETCH_PAD_DWORDS {
            let off = code_bytes + i * 4;
            assert_eq!(
                u32::from_le_bytes(mapped[off..off + 4].try_into().unwrap()),
                S_CODE_END,
                "s_code_end pad mismatch at {i}"
            );
        }

        // Test inst_pref_size saturation at 63 for large shaders (> 8 KiB)
        let big = dummy_compiled_ps(0, false, false, 3000);
        let big_shader = GpuShader::upload(&dev, &big).expect("upload big shader");
        assert_eq!(big_shader.inst_pref_size(), 63);

        // Allocate AttributeRing and verify < 1 TiB VA, 64 KiB alignment, and descriptor/regs
        let attr_ring = AttributeRing::new(&dev).expect("allocate AttributeRing");
        let one_tib = 1u64 << 40;
        assert!(attr_ring.va() < one_tib, "attribute ring VA {:#x} >= 1 TiB", attr_ring.va());
        assert_eq!(attr_ring.va() % 65536, 0, "attribute ring VA not 64 KiB aligned");
        assert_eq!(attr_ring.size_per_se(), ATTR_RING_SIZE_PER_SE);
        assert_eq!(
            attr_ring.total_bytes(),
            ATTR_RING_SIZE_PER_SE * dev.info().num_shader_engines.max(1)
        );
        assert_eq!(attr_ring.spi_attribute_ring_base(), (attr_ring.va() >> 16) as u32);
        assert_eq!(attr_ring.spi_attribute_ring_size(), 0x0002_0007);
        assert_eq!(
            attr_ring.buf_rsrc(),
            [
                attr_ring.va() as u32,
                ((attr_ring.va() >> 32) as u32) & 0xFFFF,
                attr_ring.total_bytes(),
                0x3003_FFAC,
            ]
        );
    }
}
