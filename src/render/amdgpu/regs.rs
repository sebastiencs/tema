//! Verified GC 11.0.0 (GFX1100 / Navi 31) absolute dword register offsets and bitfield constants.

#![allow(dead_code)]

// --- SH Registers (0x2C00..0x3000) ---

pub const SPI_SHADER_PGM_RSRC4_PS: u32 = 0x2C01;
pub const SPI_SHADER_PGM_RSRC3_PS: u32 = 0x2C07;
pub const SPI_SHADER_PGM_LO_PS: u32 = 0x2C08;
pub const SPI_SHADER_PGM_HI_PS: u32 = 0x2C09;
pub const SPI_SHADER_PGM_RSRC1_PS: u32 = 0x2C0A;
pub const SPI_SHADER_PGM_RSRC2_PS: u32 = 0x2C0B;
pub const SPI_SHADER_USER_DATA_PS_0: u32 = 0x2C0C;
pub const SPI_SHADER_REQ_CTRL_PS: u32 = 0x2C30;
pub const SPI_SHADER_USER_ACCUM_PS_0: u32 = 0x2C32;

pub const SPI_SHADER_PGM_RSRC4_GS: u32 = 0x2C81;
pub const SPI_SHADER_PGM_RSRC3_GS: u32 = 0x2C87;
pub const SPI_SHADER_PGM_LO_GS: u32 = 0x2C88;
pub const SPI_SHADER_PGM_HI_GS: u32 = 0x2C89;
pub const SPI_SHADER_PGM_RSRC1_GS: u32 = 0x2C8A;
pub const SPI_SHADER_PGM_RSRC2_GS: u32 = 0x2C8B;
pub const SPI_SHADER_USER_DATA_GS_0: u32 = 0x2C8C;
pub const SPI_SHADER_USER_ACCUM_ESGS_0: u32 = 0x2CB2;
pub const SPI_SHADER_PGM_LO_ES: u32 = 0x2CC8;
pub const SPI_SHADER_PGM_HI_ES: u32 = 0x2CC9;

// --- Context Registers (0xA000..0xA400) ---

pub const DB_RENDER_CONTROL: u32 = 0xA000;
pub const DB_COUNT_CONTROL: u32 = 0xA001;
pub const DB_RENDER_OVERRIDE: u32 = 0xA003;
pub const DB_RENDER_OVERRIDE2: u32 = 0xA004;
pub const PA_SC_SCREEN_SCISSOR_TL: u32 = 0xA00C;
pub const PA_SC_SCREEN_SCISSOR_BR: u32 = 0xA00D;
pub const DB_Z_INFO: u32 = 0xA010;
pub const DB_STENCIL_INFO: u32 = 0xA011;
pub const DB_RMI_L2_CACHE_CONTROL: u32 = 0xA01F;
pub const PA_SC_WINDOW_OFFSET: u32 = 0xA080;
pub const PA_SC_WINDOW_SCISSOR_TL: u32 = 0xA081;
pub const PA_SC_WINDOW_SCISSOR_BR: u32 = 0xA082;
pub const PA_SC_CLIPRECT_RULE: u32 = 0xA083;
pub const PA_SC_EDGERULE: u32 = 0xA08C;
pub const PA_SU_HARDWARE_SCREEN_OFFSET: u32 = 0xA08D;
pub const CB_TARGET_MASK: u32 = 0xA08E;
pub const CB_SHADER_MASK: u32 = 0xA08F;
pub const PA_SC_GENERIC_SCISSOR_TL: u32 = 0xA090;
pub const PA_SC_GENERIC_SCISSOR_BR: u32 = 0xA091;
pub const PA_SC_VPORT_SCISSOR_0_TL: u32 = 0xA094;
pub const PA_SC_VPORT_SCISSOR_0_BR: u32 = 0xA095;
pub const PA_SC_VPORT_ZMIN_0: u32 = 0xA0B4;
pub const PA_SC_VPORT_ZMAX_0: u32 = 0xA0B5;
pub const CB_RMI_GL2_CACHE_CONTROL: u32 = 0xA104;
pub const CB_BLEND_RED: u32 = 0xA105;
pub const DB_STENCIL_CONTROL: u32 = 0xA10B;
pub const PA_CL_VPORT_XSCALE: u32 = 0xA10F;
pub const SPI_PS_INPUT_CNTL_0: u32 = 0xA191;
pub const SPI_VS_OUT_CONFIG: u32 = 0xA1B1;
pub const SPI_PS_INPUT_ENA: u32 = 0xA1B3;
pub const SPI_PS_INPUT_ADDR: u32 = 0xA1B4;
pub const SPI_INTERP_CONTROL_0: u32 = 0xA1B5;
pub const SPI_PS_IN_CONTROL: u32 = 0xA1B6;
pub const SPI_BARYC_CNTL: u32 = 0xA1B8;
pub const SPI_TMPRING_SIZE: u32 = 0xA1BA;
pub const SPI_SHADER_IDX_FORMAT: u32 = 0xA1C2;
pub const SPI_SHADER_POS_FORMAT: u32 = 0xA1C3;
pub const SPI_SHADER_Z_FORMAT: u32 = 0xA1C4;
pub const SPI_SHADER_COL_FORMAT: u32 = 0xA1C5;
pub const SX_PS_DOWNCONVERT_CONTROL: u32 = 0xA1D4;
pub const SX_PS_DOWNCONVERT: u32 = 0xA1D5;
pub const SX_BLEND_OPT_EPSILON: u32 = 0xA1D6;
pub const SX_BLEND_OPT_CONTROL: u32 = 0xA1D7;
pub const CB_BLEND0_CONTROL: u32 = 0xA1E0;
pub const GE_MAX_OUTPUT_PER_SUBGROUP: u32 = 0xA1FF;
pub const DB_DEPTH_CONTROL: u32 = 0xA200;
pub const DB_EQAA: u32 = 0xA201;
pub const CB_COLOR_CONTROL: u32 = 0xA202;
pub const DB_SHADER_CONTROL: u32 = 0xA203;
pub const PA_CL_CLIP_CNTL: u32 = 0xA204;
pub const PA_SU_SC_MODE_CNTL: u32 = 0xA205;
pub const PA_CL_VTE_CNTL: u32 = 0xA206;
pub const PA_CL_VS_OUT_CNTL: u32 = 0xA207;
pub const PA_SU_SMALL_PRIM_FILTER_CNTL: u32 = 0xA20C;
pub const PA_CL_NGG_CNTL: u32 = 0xA20E;
pub const PA_SC_MODE_CNTL_0: u32 = 0xA292;
pub const PA_SC_MODE_CNTL_1: u32 = 0xA293;
pub const VGT_PRIMITIVEID_EN: u32 = 0xA2A1;
pub const VGT_DRAW_PAYLOAD_CNTL: u32 = 0xA2A6;
pub const VGT_ESGS_RING_ITEMSIZE: u32 = 0xA2AB;
pub const VGT_REUSE_OFF: u32 = 0xA2AD;
pub const VGT_GS_MAX_VERT_OUT: u32 = 0xA2CE;
pub const GE_NGG_SUBGRP_CNTL: u32 = 0xA2D3;
pub const VGT_SHADER_STAGES_EN: u32 = 0xA2D5;
pub const DB_ALPHA_TO_MASK: u32 = 0xA2DC;
pub const VGT_GS_INSTANCE_CNT: u32 = 0xA2E4;
pub const PA_SC_CENTROID_PRIORITY_0: u32 = 0xA2F5;
pub const PA_SC_LINE_CNTL: u32 = 0xA2F7;
pub const PA_SC_AA_CONFIG: u32 = 0xA2F8;
pub const PA_SU_VTX_CNTL: u32 = 0xA2F9;
pub const PA_CL_GB_VERT_CLIP_ADJ: u32 = 0xA2FA;
pub const PA_SC_AA_MASK_X0Y0_X1Y0: u32 = 0xA30E;
pub const PA_SC_SHADER_CONTROL: u32 = 0xA310;
pub const PA_SC_BINNER_CNTL_0: u32 = 0xA311;
pub const PA_SC_BINNER_CNTL_1: u32 = 0xA312;
pub const PA_SC_NGG_MODE_CNTL: u32 = 0xA314;
pub const PA_SC_BINNER_CNTL_2: u32 = 0xA315;
pub const CB_COLOR0_BASE: u32 = 0xA318;
pub const CB_COLOR0_VIEW: u32 = 0xA31B;
pub const CB_COLOR0_INFO: u32 = 0xA31C;
pub const CB_COLOR0_ATTRIB: u32 = 0xA31D;
pub const CB_COLOR0_FDCC_CONTROL: u32 = 0xA31E;
pub const CB_COLOR0_DCC_BASE: u32 = 0xA325;
pub const CB_COLOR0_BASE_EXT: u32 = 0xA390;
pub const CB_COLOR0_DCC_BASE_EXT: u32 = 0xA3A8;
pub const CB_COLOR0_ATTRIB2: u32 = 0xA3B0;
pub const CB_COLOR0_ATTRIB3: u32 = 0xA3B8;

// --- UCONFIG Registers (0xC000..0xC800) ---

pub const VGT_PRIMITIVE_TYPE: u32 = 0xC242;
pub const GE_MIN_VTX_INDX: u32 = 0xC249;
pub const GE_INDX_OFFSET: u32 = 0xC24A;
pub const GE_MULTI_PRIM_IB_RESET_EN: u32 = 0xC24B;
pub const GE_MAX_VTX_INDX: u32 = 0xC259;
pub const VGT_INSTANCE_BASE_ID: u32 = 0xC25A;
pub const GE_CNTL: u32 = 0xC25B;
pub const GE_STEREO_CNTL: u32 = 0xC25F;
pub const GE_PC_ALLOC: u32 = 0xC260;
pub const GE_USER_VGPR_EN: u32 = 0xC262;
pub const VGT_GS_OUT_PRIM_TYPE: u32 = 0xC266;
pub const PA_SU_LINE_STIPPLE_VALUE: u32 = 0xC280;
pub const PA_SC_LINE_STIPPLE_STATE: u32 = 0xC281;
pub const SPI_GS_THROTTLE_CNTL1: u32 = 0xC444;
pub const SPI_GS_THROTTLE_CNTL2: u32 = 0xC445;
pub const SPI_ATTRIBUTE_RING_BASE: u32 = 0xC446;
pub const SPI_ATTRIBUTE_RING_SIZE: u32 = 0xC447;

// --- Named Bitfield & Enum Constants ---

/// `GL2_WB | GL2_INV | GL1_INV | GLV_INV | GLK_INV | GLM_INV | GLM_WB | GLI_INV` (`GL2_RANGE = 0 = ALL`).
pub const GCR_CNTL_INV_ALL: u32 = 0x0000_C3B1;

pub const DI_PT_TRILIST: u32 = 4;
pub const DI_PT_TRISTRIP: u32 = 6;
pub const VGT_GS_OUT_PRIM_TRISTRIP: u32 = 2;

pub const SPI_SHADER_COL_FORMAT_32_ABGR: u32 = 9;
pub const SPI_SHADER_COL_FORMAT_FP16_ABGR: u32 = 4;

/// `ES_EN=2 | PRIMGEN_EN | MAX_PRIMGRP_IN_WAVE=2 | GS_W32_EN | PRIMGEN_PASSTHRU_EN | PRIMGEN_PASSTHRU_NO_MSG`.
pub const VGT_SHADER_STAGES_EN_NGG_PASSTHRU_W32: u32 = 0x0641_2010;

/// Hardware color-buffer blend mode encoded into `CB_BLEND0_CONTROL`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlendMode {
    None,
    Premultiplied,
    SrcOver,
    DstOut,
}

impl BlendMode {
    pub const fn cb_blend0_control(self) -> u32 {
        match self {
            Self::None => 0x0000_0000,
            Self::Premultiplied => 0x6501_0501,
            Self::SrcOver => 0x6501_0504,
            Self::DstOut => 0x6500_0500,
        }
    }
}
