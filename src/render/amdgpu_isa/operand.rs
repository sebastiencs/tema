//! GFX1100 (RDNA 3) register and source operand encodings.

/// Scalar general-purpose register (`s0..=s105`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Sgpr(pub u8);

/// Vector general-purpose register (`v0..=v255`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Vgpr(pub u8);

pub const SREG_VCC_LO: u8 = 106; // 0x6A
pub const SREG_VCC_HI: u8 = 107; // 0x6B
pub const SREG_NULL: u8 = 124; // 0x7C
pub const SREG_M0: u8 = 125; // 0x7D (GFX11 M0 = 125)
pub const SREG_EXEC_LO: u8 = 126; // 0x7E
pub const SREG_EXEC_HI: u8 = 127; // 0x7F
pub const SREG_LITERAL: u8 = 255; // 0xFF

/// Scalar source operand (8-bit encoding + optional 32-bit trailing literal).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SSrc {
    Sgpr(u8),
    VccLo,
    Null,
    M0,
    ExecLo,
    /// Inline integer constant: `0..=64 => 128 + n`, `-16..=-1 => 192 - n`.
    InlineInt(i8),
    InlineFloat(InlineF32),
    Literal(u32),
}

/// Inline IEEE-754 `f32` constants supported by GFX1100 scalar/vector operands.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InlineF32 {
    PosHalf,  // 240 (0.5)
    NegHalf,  // 241 (-0.5)
    PosOne,   // 242 (1.0)
    NegOne,   // 243 (-1.0)
    PosTwo,   // 244 (2.0)
    NegTwo,   // 245 (-2.0)
    PosFour,  // 246 (4.0)
    NegFour,  // 247 (-4.0)
    InvTwoPi, // 248 (1 / (2 * pi) = 0x3E22_F983)
}

/// 9-bit vector source operand (`0..=255` scalar/inline/literal, `256..=511` VGPR).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VSrc {
    Scalar(SSrc),
    Vgpr(u8),
}

impl InlineF32 {
    /// Returns the GFX1100 8-bit operand encoding (`240..=248`).
    pub const fn encode_u8(self) -> u8 {
        match self {
            Self::PosHalf => 240,
            Self::NegHalf => 241,
            Self::PosOne => 242,
            Self::NegOne => 243,
            Self::PosTwo => 244,
            Self::NegTwo => 245,
            Self::PosFour => 246,
            Self::NegFour => 247,
            Self::InvTwoPi => 248,
        }
    }
}

impl SSrc {
    /// Returns the GFX1100 8-bit operand encoding (`255` for `Literal`).
    pub fn encode_u8(self) -> u8 {
        match self {
            Self::Sgpr(n) => {
                assert!(n <= 105, "SGPR index out of range (0..=105): {n}");
                n
            }
            Self::VccLo => SREG_VCC_LO,
            Self::Null => SREG_NULL,
            Self::M0 => SREG_M0,
            Self::ExecLo => SREG_EXEC_LO,
            Self::InlineInt(n) => match n {
                0..=64 => 128u8 + n as u8,
                -16..=-1 => (192i16 - i16::from(n)) as u8,
                _ => panic!("InlineInt out of range (-16..=64): {n}"),
            },
            Self::InlineFloat(f) => f.encode_u8(),
            Self::Literal(_) => SREG_LITERAL,
        }
    }

    /// Returns the trailing 32-bit literal word if this operand is `Literal`.
    pub const fn literal(self) -> Option<u32> {
        match self {
            Self::Literal(v) => Some(v),
            _ => None,
        }
    }

    /// Encodes an `f32` using an inline constant on exact bit match, else `Literal`.
    pub fn from_f32(v: f32) -> Self {
        match v.to_bits() {
            0x0000_0000 => Self::InlineInt(0),
            0x3F00_0000 => Self::InlineFloat(InlineF32::PosHalf),
            0xBF00_0000 => Self::InlineFloat(InlineF32::NegHalf),
            0x3F80_0000 => Self::InlineFloat(InlineF32::PosOne),
            0xBF80_0000 => Self::InlineFloat(InlineF32::NegOne),
            0x4000_0000 => Self::InlineFloat(InlineF32::PosTwo),
            0xC000_0000 => Self::InlineFloat(InlineF32::NegTwo),
            0x4080_0000 => Self::InlineFloat(InlineF32::PosFour),
            0xC080_0000 => Self::InlineFloat(InlineF32::NegFour),
            0x3E22_F983 => Self::InlineFloat(InlineF32::InvTwoPi),
            bits => Self::Literal(bits),
        }
    }

    /// Encodes an `i32` as `InlineInt` when in `-16..=64`, else `Literal`.
    pub const fn from_i32(v: i32) -> Self {
        if v >= -16 && v <= 64 {
            Self::InlineInt(v as i8)
        } else {
            Self::Literal(v as u32)
        }
    }
}

impl VSrc {
    /// Returns the GFX1100 9-bit source encoding.
    pub fn encode_9bit(self) -> u32 {
        match self {
            Self::Scalar(s) => u32::from(s.encode_u8()),
            Self::Vgpr(v) => 256 + u32::from(v),
        }
    }

    /// Returns the trailing 32-bit literal word if this operand is a scalar literal.
    pub const fn literal(self) -> Option<u32> {
        match self {
            Self::Scalar(s) => s.literal(),
            Self::Vgpr(_) => None,
        }
    }
}

impl From<Sgpr> for SSrc {
    fn from(s: Sgpr) -> Self {
        Self::Sgpr(s.0)
    }
}

impl From<SSrc> for VSrc {
    fn from(s: SSrc) -> Self {
        Self::Scalar(s)
    }
}

impl From<Vgpr> for VSrc {
    fn from(v: Vgpr) -> Self {
        Self::Vgpr(v.0)
    }
}
