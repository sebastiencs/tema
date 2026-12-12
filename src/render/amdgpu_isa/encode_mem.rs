//! GFX1100 (RDNA 3) memory, interpolation, and export binary encoders:
//! LDS_PARAM_LOAD, VINTERP, MUBUF, MIMG, and EXP.

use crate::render::amdgpu_isa::{encode_scalar::CodeBuf, operand::SSrc};

/// `EXP` target: render target color 0 (`mrt0`).
pub const EXP_MRT0: u8 = 0;

/// `EXP` target: vertex position 0 (`pos0`).
pub const EXP_POS0: u8 = 12;

/// `EXP` target: NGG primitive connectivity (`prim`).
pub const EXP_PRIM: u8 = 20;

/// GFX1100 `VINTERP` opcodes.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VinterpOp {
    P10F32 = 0,
    P2F32 = 1,
}

/// GFX1100 `MUBUF` store opcodes.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MubufStoreOp {
    B32 = 0x1A,
    B128 = 0x1D,
}

/// Cache policy and addressing flags for GFX1100 `MUBUF` instructions.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MubufFlags {
    pub glc: bool,
    pub dlc: bool,
    pub slc: bool,
    pub offen: bool,
}

/// Emits a 32-bit `LDS_PARAM_LOAD` instruction (`lds_param_load vdst, attr{attr}.{chan} wait_vdst:{wait_vdst}`).
pub fn lds_param_load(buf: &mut CodeBuf, vdst: u8, attr: u8, chan: u8, wait_vdst: u8) {
    assert!(attr <= 0x3F, "LDS_PARAM_LOAD attr out of range (0..=63): {attr}");
    assert!(chan <= 0x03, "LDS_PARAM_LOAD chan out of range (0..=3): {chan}");
    assert!(wait_vdst <= 0x0F, "LDS_PARAM_LOAD wait_vdst out of range (0..=15): {wait_vdst}");
    buf.push(
        0xCE00_0000
            | (u32::from(wait_vdst & 0x0F) << 16)
            | (u32::from(attr & 0x3F) << 10)
            | (u32::from(chan & 0x03) << 8)
            | u32::from(vdst),
    );
}

/// Emits a 64-bit `VINTERP` instruction (`v_interp_p10_f32` or `v_interp_p2_f32`).
pub fn encode_vinterp(
    buf: &mut CodeBuf,
    op: VinterpOp,
    vdst: u8,
    wait_exp: u8,
    src0: u8,
    src1: u8,
    src2: u8,
) {
    assert!(wait_exp <= 0x07, "VINTERP wait_exp out of range (0..=7): {wait_exp}");
    let dw0 = 0xCD00_0000
        | (u32::from(op as u8) << 16)
        | (u32::from(wait_exp & 0x07) << 8)
        | u32::from(vdst);
    let dw1 = (((256 + u32::from(src2)) & 0x1FF) << 18)
        | (((256 + u32::from(src1)) & 0x1FF) << 9)
        | ((256 + u32::from(src0)) & 0x1FF);
    buf.push(dw0);
    buf.push(dw1);
}

pub fn v_interp_p10_f32(buf: &mut CodeBuf, vdst: u8, src0: u8, src1: u8, src2: u8, wait_exp: u8) {
    encode_vinterp(buf, VinterpOp::P10F32, vdst, wait_exp, src0, src1, src2);
}

pub fn v_interp_p2_f32(buf: &mut CodeBuf, vdst: u8, src0: u8, src1: u8, src2: u8, wait_exp: u8) {
    encode_vinterp(buf, VinterpOp::P2F32, vdst, wait_exp, src0, src1, src2);
}

/// Emits a 64-bit `MUBUF` `buffer_store_b32` or `buffer_store_b128` instruction.
#[allow(clippy::too_many_arguments)]
pub fn encode_mubuf_store(
    buf: &mut CodeBuf,
    op: MubufStoreOp,
    vdata: u8,
    vaddr: u8,
    srsrc_sgpr: u8,
    soffset: SSrc,
    offset: u16,
    flags: MubufFlags,
) {
    assert!(!matches!(soffset, SSrc::Literal(_)), "MUBUF soffset cannot be a 32-bit literal");
    assert!(
        srsrc_sgpr % 4 == 0 && srsrc_sgpr <= 100,
        "MUBUF srsrc must be 4-aligned SGPR <= 100: {srsrc_sgpr}"
    );
    assert!(offset <= 0x0FFF, "MUBUF 12-bit offset out of range (0..=4095): {offset}");
    if matches!(op, MubufStoreOp::B128) {
        assert!(vdata <= 252, "buffer_store_b128 vdata out of VGPR range (0..=252): {vdata}");
    }

    let dw0 = (0x38u32 << 26)
        | (u32::from(op as u8) << 18)
        | (u32::from(flags.glc) << 14)
        | (u32::from(flags.dlc) << 13)
        | (u32::from(flags.slc) << 12)
        | u32::from(offset & 0x0FFF);
    let dw1 = (u32::from(soffset.encode_u8()) << 24)
        | (u32::from(flags.offen) << 22)
        | (u32::from((srsrc_sgpr >> 2) & 0x1F) << 16)
        | (u32::from(vdata) << 8)
        | u32::from(vaddr);
    buf.push(dw0);
    buf.push(dw1);
}

pub fn buffer_store_b32(
    buf: &mut CodeBuf,
    vdata: u8,
    vaddr: u8,
    srsrc_sgpr: u8,
    soffset: SSrc,
    offset: u16,
    flags: MubufFlags,
) {
    encode_mubuf_store(buf, MubufStoreOp::B32, vdata, vaddr, srsrc_sgpr, soffset, offset, flags);
}

pub fn buffer_store_b128(
    buf: &mut CodeBuf,
    vdata: u8,
    vaddr: u8,
    srsrc_sgpr: u8,
    soffset: SSrc,
    offset: u16,
    flags: MubufFlags,
) {
    encode_mubuf_store(buf, MubufStoreOp::B128, vdata, vaddr, srsrc_sgpr, soffset, offset, flags);
}

/// Emits a 64-bit `MIMG` `image_sample_lz` instruction for a 2D image (`SQ_RSRC_IMG_2D`).
pub fn image_sample_lz_2d(
    buf: &mut CodeBuf,
    vdata: u8,
    vaddr: u8,
    srsrc_sgpr: u8,
    ssamp_sgpr: u8,
    dmask: u8,
) {
    assert!(
        srsrc_sgpr % 4 == 0 && srsrc_sgpr <= 96,
        "MIMG 8-SGPR srsrc must be 4-aligned <= 96: {srsrc_sgpr}"
    );
    assert!(
        ssamp_sgpr % 4 == 0 && ssamp_sgpr <= 100,
        "MIMG 4-SGPR ssamp must be 4-aligned <= 100: {ssamp_sgpr}"
    );
    assert!(vaddr <= 254, "MIMG 2D vaddr pair out of VGPR range (0..=254): {vaddr}");
    assert!(dmask != 0 && dmask <= 0x0F, "MIMG dmask out of range (1..=15): {dmask:#x}");
    assert!(
        u16::from(vdata) + u16::from(dmask.count_ones() as u8) <= 256,
        "MIMG vdata v{vdata} overflows VGPR bound for dmask {dmask:#x}"
    );

    let dw0 = (0x3Cu32 << 26) | (0x1Fu32 << 18) | (u32::from(dmask & 0x0F) << 8) | (1u32 << 2);
    let dw1 = (u32::from((ssamp_sgpr >> 2) & 0x1F) << 26)
        | (u32::from((srsrc_sgpr >> 2) & 0x1F) << 16)
        | (u32::from(vdata) << 8)
        | u32::from(vaddr);
    buf.push(dw0);
    buf.push(dw1);
}

/// Emits a 64-bit `EXP` instruction (`exp target, vsrc0, vsrc1, vsrc2, vsrc3 [done]`).
pub fn encode_exp(buf: &mut CodeBuf, target: u8, en_mask: u8, done: bool, vsrc: [u8; 4]) {
    assert!(target <= 0x3F, "EXP target out of range (0..=63): {target}");
    assert!(en_mask <= 0x0F, "EXP en_mask out of range (0..=15): {en_mask}");

    let dw0 = (0x3Eu32 << 26)
        | (u32::from(done) << 11)
        | (u32::from(target & 0x3F) << 4)
        | u32::from(en_mask & 0x0F);
    let dw1 = (u32::from(vsrc[3]) << 24)
        | (u32::from(vsrc[2]) << 16)
        | (u32::from(vsrc[1]) << 8)
        | u32::from(vsrc[0]);
    buf.push(dw0);
    buf.push(dw1);
}

pub fn exp_prim(buf: &mut CodeBuf, prim_word: u8, done: bool) {
    encode_exp(buf, EXP_PRIM, 0x01, done, [prim_word, 0, 0, 0]);
}

pub fn exp_pos0(buf: &mut CodeBuf, xyzw: [u8; 4], done: bool) {
    encode_exp(buf, EXP_POS0, 0x0F, done, xyzw);
}

pub fn exp_mrt0(buf: &mut CodeBuf, en_mask: u8, vsrc: [u8; 4], done: bool) {
    encode_exp(buf, EXP_MRT0, en_mask, done, vsrc);
}
