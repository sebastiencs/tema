//! GFX1100 (RDNA 3) vector ALU encoders: VOP1, VOP2, VOPC, VOPC_E64, and VOP3.

use crate::render::amdgpu_isa::{
    encode_scalar::CodeBuf,
    operand::{SSrc, VSrc, SREG_VCC_LO},
};

/// GFX1100 `VOP1` opcodes.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Vop1Op {
    MovB32 = 0x01,
    CvtF32I32 = 0x05,
    CvtF32U32 = 0x06,
    CvtU32F32 = 0x07,
    CvtI32F32 = 0x08,
    FractF32 = 0x20,
    TruncF32 = 0x21,
    CeilF32 = 0x22,
    FloorF32 = 0x24,
    ExpF32 = 0x25,
    LogF32 = 0x27,
    RcpF32 = 0x2A,
    RsqF32 = 0x2E,
    SqrtF32 = 0x33,
    SinF32 = 0x35,
    CosF32 = 0x36,
}

/// GFX1100 `VOP2` opcodes.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Vop2Op {
    CndmaskB32 = 0x01,
    AddF32 = 0x03,
    SubF32 = 0x04,
    SubrevF32 = 0x05,
    MulF32 = 0x08,
    MinF32 = 0x0F,
    MaxF32 = 0x10,
    LshlrevB32 = 0x18,
    LshrrevB32 = 0x19,
    AndB32 = 0x1B,
    OrB32 = 0x1C,
    XorB32 = 0x1D,
    AddNcU32 = 0x25,
    SubNcU32 = 0x26,
    CvtPkRtzF16F32 = 0x2F,
}

/// GFX1100 `VOPC` (`_e32` and `_e64`) comparison opcodes.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VopcOp {
    LtF32 = 0x11,
    EqF32 = 0x12,
    LeF32 = 0x13,
    GtF32 = 0x14,
    GeF32 = 0x16,
    NeqF32 = 0x1D,
    LtI32 = 0x41,
    EqI32 = 0x42,
    LeI32 = 0x43,
    GtI32 = 0x44,
    NeI32 = 0x45,
    GeI32 = 0x46,
    LtU32 = 0x49,
    EqU32 = 0x4A,
    LeU32 = 0x4B,
    GtU32 = 0x4C,
    NeU32 = 0x4D,
    GeU32 = 0x4E,
}

/// Source modifiers (`abs` / `neg`) for `VOP3` ALU operands.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SrcMod {
    pub abs: bool,
    pub neg: bool,
}

impl SrcMod {
    pub const NONE: Self = Self { abs: false, neg: false };
}

/// GFX1100 `VOP3` ALU opcodes.
#[repr(u16)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Vop3Op {
    CndmaskB32E64 = 0x101,
    AddF32E64 = 0x103,
    MulF32E64 = 0x108,
    BfeU32 = 0x210,
    FmaF32 = 0x213,
    MulLoU32 = 0x32C,
}

impl Vop3Op {
    /// Returns `true` if this opcode takes 3 source operands (`src2` must be `Some`).
    pub const fn takes_src2(self) -> bool {
        matches!(self, Self::CndmaskB32E64 | Self::BfeU32 | Self::FmaF32)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ConstBusSlot {
    Sgpr(u8),
    VccLo,
    M0,
    ExecLo,
    Literal(u32),
}

fn const_bus_slot(src: VSrc) -> Option<ConstBusSlot> {
    match src {
        VSrc::Scalar(SSrc::Sgpr(n)) => Some(ConstBusSlot::Sgpr(n)),
        VSrc::Scalar(SSrc::VccLo) => Some(ConstBusSlot::VccLo),
        VSrc::Scalar(SSrc::M0) => Some(ConstBusSlot::M0),
        VSrc::Scalar(SSrc::ExecLo) => Some(ConstBusSlot::ExecLo),
        VSrc::Scalar(SSrc::Literal(v)) => Some(ConstBusSlot::Literal(v)),
        VSrc::Scalar(SSrc::Null | SSrc::InlineInt(_) | SSrc::InlineFloat(_)) | VSrc::Vgpr(_) => {
            None
        }
    }
}

/// Validates GFX1100 constant-bus (`<= 2` distinct slots) and single-literal constraints,
/// returning the optional trailing 32-bit literal word.
fn validate_vop3_srcs(srcs: &[VSrc]) -> Option<u32> {
    let mut literal: Option<u32> = None;
    let mut bus_slots: [Option<ConstBusSlot>; 2] = [None; 2];
    let mut num_slots = 0usize;

    for &src in srcs {
        if let Some(lit) = src.literal() {
            if let Some(prev) = literal {
                assert_eq!(prev, lit, "VOP3 can encode at most one distinct 32-bit literal");
            } else {
                literal = Some(lit);
            }
        }
        if let Some(slot) = const_bus_slot(src) {
            if !bus_slots[..num_slots].contains(&Some(slot)) {
                assert!(
                    num_slots < 2,
                    "GFX1100 VOP3 allows at most 2 distinct constant-bus operands"
                );
                bus_slots[num_slots] = Some(slot);
                num_slots += 1;
            }
        }
    }
    literal
}

/// Emits a `VOP1` instruction and optional trailing 32-bit literal.
pub fn encode_vop1(buf: &mut CodeBuf, op: Vop1Op, vdst: u8, src0: VSrc) {
    let src0_9bit = src0.encode_9bit();
    buf.push(0x7E00_0000 | (u32::from(vdst) << 17) | (u32::from(op as u8) << 9) | src0_9bit);
    if let Some(lit) = src0.literal() {
        buf.push(lit);
    }
}

pub fn v_mov_b32(buf: &mut CodeBuf, vdst: u8, src0: VSrc) {
    encode_vop1(buf, Vop1Op::MovB32, vdst, src0);
}

pub fn v_cvt_f32_i32(buf: &mut CodeBuf, vdst: u8, src0: VSrc) {
    encode_vop1(buf, Vop1Op::CvtF32I32, vdst, src0);
}

pub fn v_cvt_f32_u32(buf: &mut CodeBuf, vdst: u8, src0: VSrc) {
    encode_vop1(buf, Vop1Op::CvtF32U32, vdst, src0);
}

pub fn v_cvt_u32_f32(buf: &mut CodeBuf, vdst: u8, src0: VSrc) {
    encode_vop1(buf, Vop1Op::CvtU32F32, vdst, src0);
}

pub fn v_cvt_i32_f32(buf: &mut CodeBuf, vdst: u8, src0: VSrc) {
    encode_vop1(buf, Vop1Op::CvtI32F32, vdst, src0);
}

pub fn v_fract_f32(buf: &mut CodeBuf, vdst: u8, src0: VSrc) {
    encode_vop1(buf, Vop1Op::FractF32, vdst, src0);
}

pub fn v_trunc_f32(buf: &mut CodeBuf, vdst: u8, src0: VSrc) {
    encode_vop1(buf, Vop1Op::TruncF32, vdst, src0);
}

pub fn v_ceil_f32(buf: &mut CodeBuf, vdst: u8, src0: VSrc) {
    encode_vop1(buf, Vop1Op::CeilF32, vdst, src0);
}

pub fn v_floor_f32(buf: &mut CodeBuf, vdst: u8, src0: VSrc) {
    encode_vop1(buf, Vop1Op::FloorF32, vdst, src0);
}

pub fn v_exp_f32(buf: &mut CodeBuf, vdst: u8, src0: VSrc) {
    encode_vop1(buf, Vop1Op::ExpF32, vdst, src0);
}

pub fn v_log_f32(buf: &mut CodeBuf, vdst: u8, src0: VSrc) {
    encode_vop1(buf, Vop1Op::LogF32, vdst, src0);
}

pub fn v_rcp_f32(buf: &mut CodeBuf, vdst: u8, src0: VSrc) {
    encode_vop1(buf, Vop1Op::RcpF32, vdst, src0);
}

pub fn v_rsq_f32(buf: &mut CodeBuf, vdst: u8, src0: VSrc) {
    encode_vop1(buf, Vop1Op::RsqF32, vdst, src0);
}

pub fn v_sqrt_f32(buf: &mut CodeBuf, vdst: u8, src0: VSrc) {
    encode_vop1(buf, Vop1Op::SqrtF32, vdst, src0);
}

pub fn v_sin_f32(buf: &mut CodeBuf, vdst: u8, src0: VSrc) {
    encode_vop1(buf, Vop1Op::SinF32, vdst, src0);
}

pub fn v_cos_f32(buf: &mut CodeBuf, vdst: u8, src0: VSrc) {
    encode_vop1(buf, Vop1Op::CosF32, vdst, src0);
}

/// Emits a `VOP2` instruction and optional trailing 32-bit literal.
pub fn encode_vop2(buf: &mut CodeBuf, op: Vop2Op, vdst: u8, src0: VSrc, vsrc1: u8) {
    let src0_9bit = src0.encode_9bit();
    buf.push(
        (u32::from(op as u8) << 25) | (u32::from(vdst) << 17) | (u32::from(vsrc1) << 9) | src0_9bit,
    );
    if let Some(lit) = src0.literal() {
        buf.push(lit);
    }
}

pub fn v_cndmask_b32(buf: &mut CodeBuf, vdst: u8, src0: VSrc, vsrc1: u8) {
    encode_vop2(buf, Vop2Op::CndmaskB32, vdst, src0, vsrc1);
}

pub fn v_add_f32(buf: &mut CodeBuf, vdst: u8, src0: VSrc, vsrc1: u8) {
    encode_vop2(buf, Vop2Op::AddF32, vdst, src0, vsrc1);
}

pub fn v_sub_f32(buf: &mut CodeBuf, vdst: u8, src0: VSrc, vsrc1: u8) {
    encode_vop2(buf, Vop2Op::SubF32, vdst, src0, vsrc1);
}

pub fn v_subrev_f32(buf: &mut CodeBuf, vdst: u8, src0: VSrc, vsrc1: u8) {
    encode_vop2(buf, Vop2Op::SubrevF32, vdst, src0, vsrc1);
}

pub fn v_mul_f32(buf: &mut CodeBuf, vdst: u8, src0: VSrc, vsrc1: u8) {
    encode_vop2(buf, Vop2Op::MulF32, vdst, src0, vsrc1);
}

pub fn v_min_f32(buf: &mut CodeBuf, vdst: u8, src0: VSrc, vsrc1: u8) {
    encode_vop2(buf, Vop2Op::MinF32, vdst, src0, vsrc1);
}

pub fn v_max_f32(buf: &mut CodeBuf, vdst: u8, src0: VSrc, vsrc1: u8) {
    encode_vop2(buf, Vop2Op::MaxF32, vdst, src0, vsrc1);
}

pub fn v_lshlrev_b32(buf: &mut CodeBuf, vdst: u8, src0: VSrc, vsrc1: u8) {
    encode_vop2(buf, Vop2Op::LshlrevB32, vdst, src0, vsrc1);
}

pub fn v_lshrrev_b32(buf: &mut CodeBuf, vdst: u8, src0: VSrc, vsrc1: u8) {
    encode_vop2(buf, Vop2Op::LshrrevB32, vdst, src0, vsrc1);
}

pub fn v_and_b32(buf: &mut CodeBuf, vdst: u8, src0: VSrc, vsrc1: u8) {
    encode_vop2(buf, Vop2Op::AndB32, vdst, src0, vsrc1);
}

pub fn v_or_b32(buf: &mut CodeBuf, vdst: u8, src0: VSrc, vsrc1: u8) {
    encode_vop2(buf, Vop2Op::OrB32, vdst, src0, vsrc1);
}

pub fn v_xor_b32(buf: &mut CodeBuf, vdst: u8, src0: VSrc, vsrc1: u8) {
    encode_vop2(buf, Vop2Op::XorB32, vdst, src0, vsrc1);
}

pub fn v_add_nc_u32(buf: &mut CodeBuf, vdst: u8, src0: VSrc, vsrc1: u8) {
    encode_vop2(buf, Vop2Op::AddNcU32, vdst, src0, vsrc1);
}

pub fn v_sub_nc_u32(buf: &mut CodeBuf, vdst: u8, src0: VSrc, vsrc1: u8) {
    encode_vop2(buf, Vop2Op::SubNcU32, vdst, src0, vsrc1);
}

pub fn v_cvt_pk_rtz_f16_f32(buf: &mut CodeBuf, vdst: u8, src0: VSrc, vsrc1: u8) {
    encode_vop2(buf, Vop2Op::CvtPkRtzF16F32, vdst, src0, vsrc1);
}

/// Emits a `VOPC` (`_e32`, writing `vcc_lo`) comparison and optional trailing 32-bit literal.
pub fn encode_vopc(buf: &mut CodeBuf, op: VopcOp, src0: VSrc, vsrc1: u8) {
    let src0_9bit = src0.encode_9bit();
    buf.push(0x7C00_0000 | (u32::from(op as u8) << 17) | (u32::from(vsrc1) << 9) | src0_9bit);
    if let Some(lit) = src0.literal() {
        buf.push(lit);
    }
}

/// Emits a 64-bit `VOP3` `v_cmp_*_e64` comparison writing scalar mask `sdst` (`0..=105` or `VCC_LO`).
pub fn encode_vopc_e64(buf: &mut CodeBuf, op: VopcOp, sdst: u8, src0: VSrc, src1: VSrc) {
    assert!(
        sdst <= 105 || sdst == SREG_VCC_LO,
        "VOPC_E64 sdst must be SGPR 0..=105 or vcc_lo (106): {sdst}"
    );
    let src0_9bit = src0.encode_9bit();
    let src1_9bit = src1.encode_9bit();
    let literal = validate_vop3_srcs(&[src0, src1]);

    let dw0 = (0x35u32 << 26) | (u32::from(op as u8) << 16) | u32::from(sdst);
    let dw1 = (src1_9bit << 9) | src0_9bit;
    buf.push(dw0);
    buf.push(dw1);
    if let Some(lit) = literal {
        buf.push(lit);
    }
}

/// Emits a 64-bit `VOP3` ALU instruction with optional `abs`/`neg`/`clamp` and trailing literal.
#[allow(clippy::too_many_arguments)]
pub fn encode_vop3(
    buf: &mut CodeBuf,
    op: Vop3Op,
    vdst: u8,
    src0: VSrc,
    mod0: SrcMod,
    src1: VSrc,
    mod1: SrcMod,
    src2: Option<VSrc>,
    mod2: SrcMod,
    clamp: bool,
) {
    let src0_9bit = src0.encode_9bit();
    let src1_9bit = src1.encode_9bit();
    if matches!(op, Vop3Op::CndmaskB32E64 | Vop3Op::BfeU32 | Vop3Op::MulLoU32) {
        assert!(
            !clamp && mod0 == SrcMod::NONE && mod1 == SrcMod::NONE && mod2 == SrcMod::NONE,
            "integer/mask VOP3 op does not support clamp or float modifiers"
        );
    }
    let (src2_9bit, literal) = if op.takes_src2() {
        let s2 = src2.expect("3-operand VOP3 op requires src2 = Some(...)");
        let s2_9bit = s2.encode_9bit();
        let lit = validate_vop3_srcs(&[src0, src1, s2]);
        (s2_9bit, lit)
    } else {
        assert!(src2.is_none(), "2-operand VOP3 op requires src2 = None");
        assert!(!mod2.abs && !mod2.neg, "2-operand VOP3 op cannot have src2 modifiers");
        let lit = validate_vop3_srcs(&[src0, src1]);
        (0u32, lit)
    };

    let abs_bits = u32::from(mod0.abs) | (u32::from(mod1.abs) << 1) | (u32::from(mod2.abs) << 2);
    let neg_bits = u32::from(mod0.neg) | (u32::from(mod1.neg) << 1) | (u32::from(mod2.neg) << 2);

    let dw0 = (0x35u32 << 26)
        | (u32::from(op as u16) << 16)
        | (u32::from(clamp) << 15)
        | (abs_bits << 8)
        | u32::from(vdst);
    let dw1 = (neg_bits << 29) | (src2_9bit << 18) | (src1_9bit << 9) | src0_9bit;
    buf.push(dw0);
    buf.push(dw1);
    if let Some(lit) = literal {
        buf.push(lit);
    }
}

pub fn v_cndmask_b32_e64(buf: &mut CodeBuf, vdst: u8, src0: VSrc, src1: VSrc, src2: SSrc) {
    assert!(
        !matches!(src2, SSrc::Literal(_) | SSrc::InlineFloat(_)),
        "v_cndmask_b32_e64 src2 mask cannot be a literal or inline float"
    );
    encode_vop3(
        buf,
        Vop3Op::CndmaskB32E64,
        vdst,
        src0,
        SrcMod::NONE,
        src1,
        SrcMod::NONE,
        Some(VSrc::Scalar(src2)),
        SrcMod::NONE,
        false,
    );
}

pub fn v_add_f32_e64(
    buf: &mut CodeBuf,
    vdst: u8,
    src0: VSrc,
    mod0: SrcMod,
    src1: VSrc,
    mod1: SrcMod,
    clamp: bool,
) {
    encode_vop3(buf, Vop3Op::AddF32E64, vdst, src0, mod0, src1, mod1, None, SrcMod::NONE, clamp);
}

pub fn v_mul_f32_e64(
    buf: &mut CodeBuf,
    vdst: u8,
    src0: VSrc,
    mod0: SrcMod,
    src1: VSrc,
    mod1: SrcMod,
    clamp: bool,
) {
    encode_vop3(buf, Vop3Op::MulF32E64, vdst, src0, mod0, src1, mod1, None, SrcMod::NONE, clamp);
}

pub fn v_bfe_u32(buf: &mut CodeBuf, vdst: u8, src0: VSrc, src1: VSrc, src2: VSrc) {
    encode_vop3(
        buf,
        Vop3Op::BfeU32,
        vdst,
        src0,
        SrcMod::NONE,
        src1,
        SrcMod::NONE,
        Some(src2),
        SrcMod::NONE,
        false,
    );
}

#[allow(clippy::too_many_arguments)]
pub fn v_fma_f32(
    buf: &mut CodeBuf,
    vdst: u8,
    src0: VSrc,
    mod0: SrcMod,
    src1: VSrc,
    mod1: SrcMod,
    src2: VSrc,
    mod2: SrcMod,
    clamp: bool,
) {
    encode_vop3(buf, Vop3Op::FmaF32, vdst, src0, mod0, src1, mod1, Some(src2), mod2, clamp);
}

pub fn v_mul_lo_u32(buf: &mut CodeBuf, vdst: u8, src0: VSrc, src1: VSrc) {
    encode_vop3(
        buf,
        Vop3Op::MulLoU32,
        vdst,
        src0,
        SrcMod::NONE,
        src1,
        SrcMod::NONE,
        None,
        SrcMod::NONE,
        false,
    );
}
