//! GFX1100 (RDNA 3) scalar, SOPP, SOPK, and SMEM binary encoders.

use crate::render::amdgpu_isa::operand::{SSrc, SREG_EXEC_LO, SREG_M0, SREG_NULL, SREG_VCC_LO};

/// `s_waitcnt_depctr depctr_va_vdst(0)` (`VALUTransUseHazard` mitigation).
pub const DEPCTR_VA_VDST_0: u16 = 0x0F9F;

/// `s_waitcnt_depctr depctr_vm_vsrc(0)` (wait for VMEM/MUBUF/MIMG VGPR source reads).
pub const DEPCTR_VM_VSRC_0: u16 = 0xFF83;

/// `s_sendmsg sendmsg(MSG_GS_ALLOC_REQ)` message ID.
pub const MSG_GS_ALLOC_REQ: u16 = 0x0009;

/// Little-endian 32-bit instruction word buffer with branch-offset patching.
#[derive(Clone, Debug, Default)]
pub struct CodeBuf {
    words: Vec<u32>,
}

impl CodeBuf {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, word: u32) {
        self.words.push(word);
    }

    pub fn len(&self) -> usize {
        self.words.len()
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    pub fn words(&self) -> &[u32] {
        &self.words
    }

    pub fn into_words(self) -> Vec<u32> {
        self.words
    }

    /// Patches the signed 16-bit relative word offset of an emitted SOPP branch word.
    pub fn patch_branch_offset(&mut self, word_idx: usize, rel_words: i16) {
        self.words[word_idx] = (self.words[word_idx] & 0xFFFF_0000) | u32::from(rel_words as u16);
    }
}

/// Packs GFX1100 `s_waitcnt` immediate (`vmcnt[15:10] | lgkmcnt[9:4] | expcnt[2:0]`).
pub fn pack_waitcnt_gfx11(vmcnt: u8, expcnt: u8, lgkmcnt: u8) -> u16 {
    assert!(vmcnt <= 0x3F, "vmcnt out of range (0..=63): {vmcnt}");
    assert!(expcnt <= 0x07, "expcnt out of range (0..=7): {expcnt}");
    assert!(lgkmcnt <= 0x3F, "lgkmcnt out of range (0..=63): {lgkmcnt}");
    (u16::from(vmcnt & 0x3F) << 10) | (u16::from(lgkmcnt & 0x3F) << 4) | u16::from(expcnt & 0x07)
}

/// GFX1100 `SOPP` opcodes.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SoppOp {
    Nop = 0x00,
    WaitcntDepctr = 0x08,
    Waitcnt = 0x09,
    Branch = 0x20,
    CbranchScc0 = 0x21,
    CbranchScc1 = 0x22,
    CbranchVccz = 0x23,
    CbranchVccnz = 0x24,
    CbranchExecz = 0x25,
    CbranchExecnz = 0x26,
    Endpgm = 0x30,
    Sendmsg = 0x36,
}

/// GFX1100 `SOP1` opcodes.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Sop1Op {
    MovB32 = 0x00,
    WqmB32 = 0x1C,
    NotB32 = 0x1E,
    AndSaveExecB32 = 0x20,
}

/// GFX1100 `SOP2` opcodes.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Sop2Op {
    AddU32 = 0x00,
    SubU32 = 0x01,
    LshlB32 = 0x08,
    LshrB32 = 0x0A,
    AndB32 = 0x16,
    OrB32 = 0x18,
    XorB32 = 0x1A,
    AndNot1B32 = 0x22,
    MulI32 = 0x2C,
}

/// GFX1100 `SOPC` opcodes.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SopcOp {
    CmpEqI32 = 0x00,
    CmpLgI32 = 0x01,
    CmpGtI32 = 0x02,
    CmpGeI32 = 0x03,
    CmpLtI32 = 0x04,
    CmpLeI32 = 0x05,
    CmpEqU32 = 0x06,
    CmpLgU32 = 0x07,
    CmpGtU32 = 0x08,
    CmpGeU32 = 0x09,
    CmpLtU32 = 0x0A,
    CmpLeU32 = 0x0B,
}

/// GFX1100 `SMEM` load opcodes.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SmemLoadOp {
    B32 = 0,
    B64 = 1,
    B128 = 2,
    B256 = 3,
}

fn assert_valid_scalar_dst(sdst: u8) {
    assert!(
        sdst <= 105 || matches!(sdst, SREG_VCC_LO | SREG_M0 | SREG_EXEC_LO),
        "invalid scalar destination register: {sdst}"
    );
}

fn emit_dual_ssrc_literal(buf: &mut CodeBuf, ssrc0: SSrc, ssrc1: SSrc) {
    match (ssrc0.literal(), ssrc1.literal()) {
        (Some(a), Some(b)) => {
            assert_eq!(a, b, "SOP2/SOPC can encode at most one distinct 32-bit literal");
            buf.push(a);
        }
        (Some(a), None) | (None, Some(a)) => buf.push(a),
        (None, None) => {}
    }
}

/// Emits a 32-bit `SOPP` instruction and returns its word index in `buf`.
pub fn encode_sopp(buf: &mut CodeBuf, op: SoppOp, simm16: u16) -> usize {
    let idx = buf.len();
    buf.push(0xBF80_0000 | (u32::from(op as u8) << 16) | u32::from(simm16));
    idx
}

pub fn s_nop(buf: &mut CodeBuf, simm16: u16) {
    encode_sopp(buf, SoppOp::Nop, simm16);
}

pub fn s_waitcnt_depctr(buf: &mut CodeBuf, depctr: u16) {
    encode_sopp(buf, SoppOp::WaitcntDepctr, depctr);
}

pub fn s_waitcnt(buf: &mut CodeBuf, packed: u16) {
    encode_sopp(buf, SoppOp::Waitcnt, packed);
}

pub fn s_branch(buf: &mut CodeBuf, rel_words: i16) -> usize {
    encode_sopp(buf, SoppOp::Branch, rel_words as u16)
}

pub fn s_cbranch_scc0(buf: &mut CodeBuf, rel_words: i16) -> usize {
    encode_sopp(buf, SoppOp::CbranchScc0, rel_words as u16)
}

pub fn s_cbranch_scc1(buf: &mut CodeBuf, rel_words: i16) -> usize {
    encode_sopp(buf, SoppOp::CbranchScc1, rel_words as u16)
}

pub fn s_cbranch_vccz(buf: &mut CodeBuf, rel_words: i16) -> usize {
    encode_sopp(buf, SoppOp::CbranchVccz, rel_words as u16)
}

pub fn s_cbranch_vccnz(buf: &mut CodeBuf, rel_words: i16) -> usize {
    encode_sopp(buf, SoppOp::CbranchVccnz, rel_words as u16)
}

pub fn s_cbranch_execz(buf: &mut CodeBuf, rel_words: i16) -> usize {
    encode_sopp(buf, SoppOp::CbranchExecz, rel_words as u16)
}

pub fn s_cbranch_execnz(buf: &mut CodeBuf, rel_words: i16) -> usize {
    encode_sopp(buf, SoppOp::CbranchExecnz, rel_words as u16)
}

pub fn s_endpgm(buf: &mut CodeBuf) {
    encode_sopp(buf, SoppOp::Endpgm, 0);
}

pub fn s_sendmsg(buf: &mut CodeBuf, msg: u16) {
    encode_sopp(buf, SoppOp::Sendmsg, msg);
}

/// Emits `SOPK` `s_waitcnt_vscnt null, cnt`.
pub fn s_waitcnt_vscnt(buf: &mut CodeBuf, cnt: u16) {
    buf.push(0xBC7C_0000 | u32::from(cnt));
}

/// Emits a `SOP1` instruction and optional trailing 32-bit literal.
pub fn encode_sop1(buf: &mut CodeBuf, op: Sop1Op, sdst: u8, ssrc0: SSrc) {
    assert_valid_scalar_dst(sdst);
    let src0 = ssrc0.encode_u8();
    buf.push(0xBE80_0000 | (u32::from(sdst) << 16) | (u32::from(op as u8) << 8) | u32::from(src0));
    if let Some(lit) = ssrc0.literal() {
        buf.push(lit);
    }
}

pub fn s_mov_b32(buf: &mut CodeBuf, sdst: u8, ssrc0: SSrc) {
    encode_sop1(buf, Sop1Op::MovB32, sdst, ssrc0);
}

pub fn s_wqm_b32(buf: &mut CodeBuf, sdst: u8, ssrc0: SSrc) {
    encode_sop1(buf, Sop1Op::WqmB32, sdst, ssrc0);
}

pub fn s_not_b32(buf: &mut CodeBuf, sdst: u8, ssrc0: SSrc) {
    encode_sop1(buf, Sop1Op::NotB32, sdst, ssrc0);
}

pub fn s_and_saveexec_b32(buf: &mut CodeBuf, sdst: u8, ssrc0: SSrc) {
    encode_sop1(buf, Sop1Op::AndSaveExecB32, sdst, ssrc0);
}

/// Emits a `SOP2` instruction and optional single trailing 32-bit literal.
pub fn encode_sop2(buf: &mut CodeBuf, op: Sop2Op, sdst: u8, ssrc0: SSrc, ssrc1: SSrc) {
    assert_valid_scalar_dst(sdst);
    let src0 = ssrc0.encode_u8();
    let src1 = ssrc1.encode_u8();
    buf.push(
        0x8000_0000
            | (u32::from(op as u8) << 23)
            | (u32::from(sdst) << 16)
            | (u32::from(src1) << 8)
            | u32::from(src0),
    );
    emit_dual_ssrc_literal(buf, ssrc0, ssrc1);
}

pub fn s_add_u32(buf: &mut CodeBuf, sdst: u8, ssrc0: SSrc, ssrc1: SSrc) {
    encode_sop2(buf, Sop2Op::AddU32, sdst, ssrc0, ssrc1);
}

pub fn s_sub_u32(buf: &mut CodeBuf, sdst: u8, ssrc0: SSrc, ssrc1: SSrc) {
    encode_sop2(buf, Sop2Op::SubU32, sdst, ssrc0, ssrc1);
}

pub fn s_lshl_b32(buf: &mut CodeBuf, sdst: u8, ssrc0: SSrc, ssrc1: SSrc) {
    encode_sop2(buf, Sop2Op::LshlB32, sdst, ssrc0, ssrc1);
}

pub fn s_lshr_b32(buf: &mut CodeBuf, sdst: u8, ssrc0: SSrc, ssrc1: SSrc) {
    encode_sop2(buf, Sop2Op::LshrB32, sdst, ssrc0, ssrc1);
}

pub fn s_and_b32(buf: &mut CodeBuf, sdst: u8, ssrc0: SSrc, ssrc1: SSrc) {
    encode_sop2(buf, Sop2Op::AndB32, sdst, ssrc0, ssrc1);
}

pub fn s_or_b32(buf: &mut CodeBuf, sdst: u8, ssrc0: SSrc, ssrc1: SSrc) {
    encode_sop2(buf, Sop2Op::OrB32, sdst, ssrc0, ssrc1);
}

pub fn s_xor_b32(buf: &mut CodeBuf, sdst: u8, ssrc0: SSrc, ssrc1: SSrc) {
    encode_sop2(buf, Sop2Op::XorB32, sdst, ssrc0, ssrc1);
}

pub fn s_and_not1_b32(buf: &mut CodeBuf, sdst: u8, ssrc0: SSrc, ssrc1: SSrc) {
    encode_sop2(buf, Sop2Op::AndNot1B32, sdst, ssrc0, ssrc1);
}

pub fn s_mul_i32(buf: &mut CodeBuf, sdst: u8, ssrc0: SSrc, ssrc1: SSrc) {
    encode_sop2(buf, Sop2Op::MulI32, sdst, ssrc0, ssrc1);
}

/// Emits a `SOPC` comparison instruction and optional single trailing 32-bit literal.
pub fn encode_sopc(buf: &mut CodeBuf, op: SopcOp, ssrc0: SSrc, ssrc1: SSrc) {
    let src0 = ssrc0.encode_u8();
    let src1 = ssrc1.encode_u8();
    buf.push(0xBF00_0000 | (u32::from(op as u8) << 16) | (u32::from(src1) << 8) | u32::from(src0));
    emit_dual_ssrc_literal(buf, ssrc0, ssrc1);
}

/// Emits a 64-bit `SMEM` `s_load_b{32,64,128,256}` instruction with 21-bit signed offset.
pub fn encode_smem_load(
    buf: &mut CodeBuf,
    op: SmemLoadOp,
    sdst: u8,
    sbase_sgpr: u8,
    byte_offset: i32,
) {
    assert!(
        sbase_sgpr % 2 == 0 && sbase_sgpr <= 104,
        "SMEM sbase must be even SGPR <= 104: {sbase_sgpr}"
    );
    assert!(
        (-0x10_0000..=0x0F_FFFF).contains(&byte_offset),
        "SMEM offset out of 21-bit signed range: {byte_offset}"
    );
    let (width, align): (u16, u8) = match op {
        SmemLoadOp::B32 => (1, 1),
        SmemLoadOp::B64 => (2, 2),
        SmemLoadOp::B128 => (4, 4),
        SmemLoadOp::B256 => (8, 4),
    };
    assert!(
        sdst % align == 0 && u16::from(sdst) + width <= 106,
        "SMEM sdst s{sdst} violates alignment ({align}) or SGPR bound (width {width})"
    );
    let dw0 = (0x3Du32 << 26)
        | (u32::from(op as u8) << 18)
        | (u32::from(sdst) << 6)
        | u32::from(sbase_sgpr >> 1);
    let dw1 = (u32::from(SREG_NULL) << 25) | ((byte_offset as u32) & 0x001F_FFFF);
    buf.push(dw0);
    buf.push(dw1);
}

pub fn s_load_b32(buf: &mut CodeBuf, sdst: u8, sbase_sgpr: u8, byte_offset: i32) {
    encode_smem_load(buf, SmemLoadOp::B32, sdst, sbase_sgpr, byte_offset);
}

pub fn s_load_b64(buf: &mut CodeBuf, sdst: u8, sbase_sgpr: u8, byte_offset: i32) {
    encode_smem_load(buf, SmemLoadOp::B64, sdst, sbase_sgpr, byte_offset);
}

pub fn s_load_b128(buf: &mut CodeBuf, sdst: u8, sbase_sgpr: u8, byte_offset: i32) {
    encode_smem_load(buf, SmemLoadOp::B128, sdst, sbase_sgpr, byte_offset);
}

pub fn s_load_b256(buf: &mut CodeBuf, sdst: u8, sbase_sgpr: u8, byte_offset: i32) {
    encode_smem_load(buf, SmemLoadOp::B256, sdst, sbase_sgpr, byte_offset);
}
