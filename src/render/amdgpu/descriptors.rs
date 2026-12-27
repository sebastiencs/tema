//! GFX1100 (Navi 31 / GC 11.0.0) linear & tiled CB, texture, sampler, and buffer descriptor builders.

#![allow(dead_code)]

use crate::{kms::DrmFourcc, render::amdgpu::regs::SPI_SHADER_COL_FORMAT_FP16_ABGR};

pub const GFX11_LINEAR_ALIGN_BYTES: u64 = 256;
pub const GFX11_MAX_DIM: u32 = 16384;

pub const DRM_FORMAT_MOD_VENDOR_AMD: u64 = 0x02;
pub const AMD_FMT_MOD: u64 = DRM_FORMAT_MOD_VENDOR_AMD << 56;
pub const AMD_FMT_MOD_TILE_VER_GFX11: u8 = 4;
pub const AMD_FMT_MOD_TILE_GFX9_64K_D: u8 = 10;
pub const AMD_FMT_MOD_TILE_GFX9_64K_R_X: u8 = 27;
pub const AMD_FMT_MOD_TILE_GFX11_256K_R_X: u8 = 31;

pub const AMD_FMT_MOD_DCC_BLOCK_64B: u8 = 0;
pub const AMD_FMT_MOD_DCC_BLOCK_128B: u8 = 1;
pub const AMD_FMT_MOD_DCC_BLOCK_256B: u8 = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SamplerFilter {
    Nearest,
    Linear,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum LinearColorFormat {
    Argb8888,
    Xrgb8888,
    Abgr8888,
    Xbgr8888,
    Argb2101010,
    Xrgb2101010,
    Abgr2101010,
    Xbgr2101010,
    Abgr16161616F,
    Xbgr16161616F,
}

impl LinearColorFormat {
    pub const fn from_fourcc(fourcc: DrmFourcc) -> Option<Self> {
        match fourcc {
            DrmFourcc::Argb8888 => Some(Self::Argb8888),
            DrmFourcc::Xrgb8888 => Some(Self::Xrgb8888),
            DrmFourcc::Abgr8888 => Some(Self::Abgr8888),
            DrmFourcc::Xbgr8888 => Some(Self::Xbgr8888),
            DrmFourcc::Argb2101010 => Some(Self::Argb2101010),
            DrmFourcc::Xrgb2101010 => Some(Self::Xrgb2101010),
            DrmFourcc::Abgr2101010 => Some(Self::Abgr2101010),
            DrmFourcc::Xbgr2101010 => Some(Self::Xbgr2101010),
            DrmFourcc::Abgr16161616f => Some(Self::Abgr16161616F),
            DrmFourcc::Xbgr16161616f => Some(Self::Xbgr16161616F),
            _ => None,
        }
    }

    pub const fn bytes_per_pixel(self) -> u32 {
        match self {
            Self::Argb8888
            | Self::Xrgb8888
            | Self::Abgr8888
            | Self::Xbgr8888
            | Self::Argb2101010
            | Self::Xrgb2101010
            | Self::Abgr2101010
            | Self::Xbgr2101010 => 4,
            Self::Abgr16161616F | Self::Xbgr16161616F => 8,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinearTexFormat {
    Color(LinearColorFormat),
    R8Unorm,
    Rg88Unorm,
    R16Unorm,
    Rg1616Unorm,
}

impl LinearTexFormat {
    pub const fn bytes_per_pixel(self) -> u32 {
        match self {
            Self::Color(c) => c.bytes_per_pixel(),
            Self::R8Unorm => 1,
            Self::Rg88Unorm | Self::R16Unorm => 2,
            Self::Rg1616Unorm => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LinearSurfaceDesc {
    pub va: u64,
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CbColorTargetRegs {
    pub base: u32,
    pub base_ext: u32,
    pub view: u32,
    pub info: u32,
    pub attrib: u32,
    pub attrib2: u32,
    pub attrib3: u32,
    pub fdcc_control: u32,
    pub dcc_base: u32,
    pub dcc_base_ext: u32,
    pub spi_col_format: u32,
    pub sx_downconvert: u32,
    pub fp16_packed_export: bool,
}

fn validate_surface_dims_and_va(
    desc: LinearSurfaceDesc,
    align_bytes: u64,
    kind: &str,
) -> Result<(), String> {
    if desc.width == 0
        || desc.height == 0
        || desc.width > GFX11_MAX_DIM
        || desc.height > GFX11_MAX_DIM
    {
        return Err(format!(
            "{kind} surface dimensions {}x{} out of range 1..={GFX11_MAX_DIM}",
            desc.width, desc.height
        ));
    }
    if desc.va == 0 || desc.va % align_bytes != 0 || desc.va >= (1u64 << 48) {
        return Err(format!(
            "{kind} surface VA 0x{:x} must be non-zero, {align_bytes}-byte aligned, and < 48-bit",
            desc.va
        ));
    }
    Ok(())
}

fn validate_surface_va_range(va: u64, surface_bytes: u64, kind: &str) -> Result<(), String> {
    if !va
        .checked_add(surface_bytes)
        .is_some_and(|end| end <= (1u64 << 48))
    {
        return Err(format!(
            "{kind} surface VA range 0x{va:x} + {surface_bytes} exceeds 48-bit GPU VA space"
        ));
    }
    Ok(())
}

pub fn validate_linear_surface(desc: LinearSurfaceDesc, bpp: u32) -> Result<u32, String> {
    if bpp == 0 {
        return Err("linear surface bpp must be non-zero".to_string());
    }
    validate_surface_dims_and_va(desc, GFX11_LINEAR_ALIGN_BYTES, "linear")?;
    if desc.stride_bytes == 0
        || (desc.stride_bytes as u64) % GFX11_LINEAR_ALIGN_BYTES != 0
        || desc.stride_bytes % bpp != 0
    {
        return Err(format!(
            "linear surface stride {} must be non-zero, 256-byte aligned, and divisible by bpp {bpp}",
            desc.stride_bytes
        ));
    }
    let pitch_pixels = desc.stride_bytes / bpp;
    if pitch_pixels < desc.width || pitch_pixels > GFX11_MAX_DIM {
        return Err(format!(
            "linear surface pitch_pixels {pitch_pixels} out of range {}..={GFX11_MAX_DIM}",
            desc.width
        ));
    }
    let surface_bytes = u64::from(desc.stride_bytes) * u64::from(desc.height);
    validate_surface_va_range(desc.va, surface_bytes, "linear")?;
    Ok(pitch_pixels)
}

fn cb_color_format_regs(format: LinearColorFormat) -> (u32, u32) {
    match format {
        LinearColorFormat::Argb8888 => (0x0002_880A, 0),
        LinearColorFormat::Xrgb8888 => (0x0002_880A, 1 << 2),
        LinearColorFormat::Abgr8888 => (0x0002_800A, 0),
        LinearColorFormat::Xbgr8888 => (0x0002_800A, 1 << 2),
        LinearColorFormat::Argb2101010 => (0x0002_8809, 0),
        LinearColorFormat::Xrgb2101010 => (0x0002_8809, 1 << 2),
        LinearColorFormat::Abgr2101010 => (0x0002_8009, 0),
        LinearColorFormat::Xbgr2101010 => (0x0002_8009, 1 << 2),
        LinearColorFormat::Abgr16161616F => (0x0006_070C, 0),
        LinearColorFormat::Xbgr16161616F => (0x0006_070C, 1 << 2),
    }
}

fn sq_img_format_regs(format: LinearTexFormat) -> (u32, u32) {
    match format {
        LinearTexFormat::Color(LinearColorFormat::Argb8888) => (42, 0xF2E),
        LinearTexFormat::Color(LinearColorFormat::Xrgb8888) => (42, 0x32E),
        LinearTexFormat::Color(LinearColorFormat::Abgr8888) => (42, 0xFAC),
        LinearTexFormat::Color(LinearColorFormat::Xbgr8888) => (42, 0x3AC),
        LinearTexFormat::Color(LinearColorFormat::Argb2101010) => (36, 0xF2E),
        LinearTexFormat::Color(LinearColorFormat::Xrgb2101010) => (36, 0x32E),
        LinearTexFormat::Color(LinearColorFormat::Abgr2101010) => (36, 0xFAC),
        LinearTexFormat::Color(LinearColorFormat::Xbgr2101010) => (36, 0x3AC),
        LinearTexFormat::Color(LinearColorFormat::Abgr16161616F) => (57, 0xFAC),
        LinearTexFormat::Color(LinearColorFormat::Xbgr16161616F) => (57, 0x3AC),
        LinearTexFormat::R8Unorm => (1, 0x204),
        LinearTexFormat::Rg88Unorm => (14, 0x22C),
        LinearTexFormat::R16Unorm => (7, 0x204),
        LinearTexFormat::Rg1616Unorm => (23, 0x22C),
    }
}

fn sq_img_rsrc_header(surface: LinearSurfaceDesc, gfx11_format: u32) -> (u32, u32, u32) {
    let w_m1 = surface.width - 1;
    let h_m1 = surface.height - 1;
    let w0 = (surface.va >> 8) as u32;
    let w1 =
        ((surface.va >> 40) as u32 & 0xFF) | ((gfx11_format & 0xFF) << 20) | ((w_m1 & 0x3) << 30);
    let w2 = ((w_m1 >> 2) & 0xFFF) | ((h_m1 & 0x3FFF) << 14);
    (w0, w1, w2)
}

pub fn build_cb_color0_linear(
    surface: LinearSurfaceDesc,
    format: LinearColorFormat,
) -> Result<CbColorTargetRegs, String> {
    let pitch_pixels = validate_linear_surface(surface, format.bytes_per_pixel())?;
    let (info, attrib) = cb_color_format_regs(format);
    // GFX1100 CB separate-alpha blending requires FP16_ABGR (4) across <=16-bit formats (matching RADV).
    let spi_col_format = SPI_SHADER_COL_FORMAT_FP16_ABGR;
    let sx_downconvert = 0;
    let fp16_packed_export = true;

    Ok(CbColorTargetRegs {
        base: (surface.va >> 8) as u32,
        base_ext: ((surface.va >> 40) & 0xFF) as u32,
        view: 0,
        info,
        attrib,
        attrib2: ((surface.height - 1) & 0x3FFF) | (((pitch_pixels - 1) & 0x3FFF) << 14),
        attrib3: 0x0100_0000,
        fdcc_control: 0,
        dcc_base: 0,
        dcc_base_ext: 0,
        spi_col_format,
        sx_downconvert,
        fp16_packed_export,
    })
}

pub fn build_sq_img_rsrc_linear(
    surface: LinearSurfaceDesc,
    format: LinearTexFormat,
) -> Result<[u32; 8], String> {
    let pitch_pixels = validate_linear_surface(surface, format.bytes_per_pixel())?;
    let (gfx11_format, dst_sel_12bit) = sq_img_format_regs(format);
    let (w0, w1, w2) = sq_img_rsrc_header(surface, gfx11_format);
    let w3 = (dst_sel_12bit & 0xFFF) | (9 << 28);
    let w4 = (pitch_pixels - 1) & 0x3FFF;
    let w5 = 4 << 20;
    let w6 = 0;
    let w7 = 0;

    Ok([w0, w1, w2, w3, w4, w5, w6, w7])
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AmdGfx11TileMode {
    Sw64KbD,
    Sw64KbRX,
    Sw256KbRX,
}

impl AmdGfx11TileMode {
    pub const fn sw_mode(self) -> u8 {
        match self {
            Self::Sw64KbD => AMD_FMT_MOD_TILE_GFX9_64K_D,
            Self::Sw64KbRX => AMD_FMT_MOD_TILE_GFX9_64K_R_X,
            Self::Sw256KbRX => AMD_FMT_MOD_TILE_GFX11_256K_R_X,
        }
    }

    pub const fn block_log2(self) -> u32 {
        match self {
            Self::Sw64KbD | Self::Sw64KbRX => 16,
            Self::Sw256KbRX => 18,
        }
    }

    pub const fn block_bytes(self) -> u64 {
        1u64 << self.block_log2()
    }

    pub const fn uses_xor(self) -> bool {
        !matches!(self, Self::Sw64KbD)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DecodedDccModifier {
    pub retile: bool,
    pub pipe_aligned: bool,
    pub independent_64b: bool,
    pub independent_128b: bool,
    pub max_compressed_block: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecodedAmdModifier {
    Linear,
    Tiled { tile: AmdGfx11TileMode, dcc: Option<DecodedDccModifier> },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DccSurfaceDesc {
    pub dcc_va: u64,
    pub pipe_aligned: bool,
    pub max_compressed_block: u8,
}

pub fn decode_amd_gfx11_modifier(
    modifier: u64,
    expected_pipe_xor_bits: u8,
    expected_packers: u8,
) -> Option<DecodedAmdModifier> {
    if modifier == 0 {
        return Some(DecodedAmdModifier::Linear);
    }
    if (modifier >> 56) != DRM_FORMAT_MOD_VENDOR_AMD {
        return None;
    }
    if ((modifier >> 36) & 0xF_FFFF) != 0 {
        return None;
    }
    if (modifier & 0xFF) as u8 != AMD_FMT_MOD_TILE_VER_GFX11 {
        return None;
    }
    // GFX9-only fields and DCC_CONSTANT_ENCODE[20] must be zero on GFX11.
    let dcc_const_encode = (modifier >> 20) & 0x1;
    let bank_xor_bits = (modifier >> 24) & 0x7;
    let rb = (modifier >> 30) & 0x7;
    let pipe = (modifier >> 33) & 0x7;
    if dcc_const_encode != 0 || bank_xor_bits != 0 || rb != 0 || pipe != 0 {
        return None;
    }

    let tile = match ((modifier >> 8) & 0x1F) as u8 {
        AMD_FMT_MOD_TILE_GFX9_64K_D => AmdGfx11TileMode::Sw64KbD,
        AMD_FMT_MOD_TILE_GFX9_64K_R_X => AmdGfx11TileMode::Sw64KbRX,
        AMD_FMT_MOD_TILE_GFX11_256K_R_X => AmdGfx11TileMode::Sw256KbRX,
        _ => return None,
    };

    let pipe_xor_bits = ((modifier >> 21) & 0x7) as u8;
    let packers = ((modifier >> 27) & 0x7) as u8;
    let has_dcc = ((modifier >> 13) & 0x1) != 0;

    if tile.uses_xor() {
        if pipe_xor_bits != expected_pipe_xor_bits || packers != expected_packers {
            return None;
        }
    } else if pipe_xor_bits != 0 || packers != 0 || has_dcc {
        return None;
    }

    let dcc = if !has_dcc {
        if ((modifier >> 14) & 0x3F) != 0 {
            return None;
        }
        None
    } else {
        let retile = ((modifier >> 14) & 0x1) != 0;
        let pipe_align_flag = ((modifier >> 15) & 0x1) != 0;
        if retile && pipe_align_flag {
            return None;
        }
        let independent_64b = ((modifier >> 16) & 0x1) != 0;
        let independent_128b = ((modifier >> 17) & 0x1) != 0;
        let max_compressed_block = ((modifier >> 18) & 0x3) as u8;
        if max_compressed_block > AMD_FMT_MOD_DCC_BLOCK_256B {
            return None;
        }
        Some(DecodedDccModifier {
            retile,
            pipe_aligned: retile || pipe_align_flag,
            independent_64b,
            independent_128b,
            max_compressed_block,
        })
    };

    Some(DecodedAmdModifier::Tiled { tile, dcc })
}

pub const fn encode_amd_gfx11_modifier(
    tile: AmdGfx11TileMode,
    dcc: Option<DecodedDccModifier>,
    pipe_xor_bits: u8,
    packers: u8,
) -> u64 {
    let base = AMD_FMT_MOD | (AMD_FMT_MOD_TILE_VER_GFX11 as u64) | ((tile.sw_mode() as u64) << 8);
    if !tile.uses_xor() {
        return base;
    }
    let xor_bits = (((pipe_xor_bits & 0x7) as u64) << 21) | (((packers & 0x7) as u64) << 27);
    let dcc_bits = match dcc {
        None => 0,
        Some(d) => {
            (1u64 << 13)
                | (if d.retile { 1u64 << 14 } else { 0 })
                | (if d.pipe_aligned && !d.retile { 1u64 << 15 } else { 0 })
                | (if d.independent_64b { 1u64 << 16 } else { 0 })
                | (if d.independent_128b { 1u64 << 17 } else { 0 })
                | (((d.max_compressed_block & 0x3) as u64) << 18)
        }
    };
    base | xor_bits | dcc_bits
}

const DCC_RETILE_128B: DecodedDccModifier = DecodedDccModifier {
    retile: true,
    pipe_aligned: true,
    independent_64b: false,
    independent_128b: true,
    max_compressed_block: AMD_FMT_MOD_DCC_BLOCK_128B,
};

const DCC_RETILE_64B: DecodedDccModifier = DecodedDccModifier {
    retile: true,
    pipe_aligned: true,
    independent_64b: true,
    independent_128b: true,
    max_compressed_block: AMD_FMT_MOD_DCC_BLOCK_64B,
};

const DCC_PIPE_ALIGN_128B: DecodedDccModifier = DecodedDccModifier {
    retile: false,
    pipe_aligned: true,
    independent_64b: false,
    independent_128b: true,
    max_compressed_block: AMD_FMT_MOD_DCC_BLOCK_128B,
};

const fn gfx11_xor_tile_order(pipe_xor_bits: u8) -> [AmdGfx11TileMode; 2] {
    if pipe_xor_bits > 4 {
        [AmdGfx11TileMode::Sw256KbRX, AmdGfx11TileMode::Sw64KbRX]
    } else {
        [AmdGfx11TileMode::Sw64KbRX, AmdGfx11TileMode::Sw256KbRX]
    }
}

pub fn gfx11_sample_modifiers(fourcc: DrmFourcc, pipe_xor_bits: u8, packers: u8) -> Vec<u64> {
    let tile_order = gfx11_xor_tile_order(pipe_xor_bits);
    let mut mods = Vec::new();
    match fourcc {
        DrmFourcc::Argb8888
        | DrmFourcc::Xrgb8888
        | DrmFourcc::Abgr8888
        | DrmFourcc::Xbgr8888
        | DrmFourcc::Argb2101010
        | DrmFourcc::Xrgb2101010
        | DrmFourcc::Abgr2101010
        | DrmFourcc::Xbgr2101010 => {
            for tile in tile_order {
                for dcc in
                    [Some(DCC_RETILE_128B), Some(DCC_RETILE_64B), Some(DCC_PIPE_ALIGN_128B), None]
                {
                    mods.push(encode_amd_gfx11_modifier(tile, dcc, pipe_xor_bits, packers));
                }
            }
        }
        DrmFourcc::Abgr16161616f | DrmFourcc::Xbgr16161616f => {
            for tile in tile_order {
                mods.push(encode_amd_gfx11_modifier(tile, None, pipe_xor_bits, packers));
            }
            mods.push(encode_amd_gfx11_modifier(
                AmdGfx11TileMode::Sw64KbD,
                None,
                pipe_xor_bits,
                packers,
            ));
        }
        DrmFourcc::Nv12 | DrmFourcc::P010 => {
            for tile in tile_order {
                mods.push(encode_amd_gfx11_modifier(tile, None, pipe_xor_bits, packers));
            }
        }
        _ => {}
    }
    mods.push(0);
    mods
}

pub fn gfx11_render_modifiers(fourcc: DrmFourcc, pipe_xor_bits: u8, packers: u8) -> Vec<u64> {
    let mut mods = Vec::new();
    match fourcc {
        DrmFourcc::Argb8888
        | DrmFourcc::Xrgb8888
        | DrmFourcc::Xrgb2101010
        | DrmFourcc::Xbgr2101010 => {
            for tile in gfx11_xor_tile_order(pipe_xor_bits) {
                mods.push(encode_amd_gfx11_modifier(tile, None, pipe_xor_bits, packers));
            }
        }
        _ => {}
    }
    mods.push(0);
    mods
}

/// Returns `(block_w_pixels, block_h_pixels, block_bytes)` for a GFX11 tiled color/YUV plane.
pub fn tiled_block_dimensions(tile: AmdGfx11TileMode, bpp: u32) -> Result<(u32, u32, u64), String> {
    if bpp == 0 || !bpp.is_power_of_two() || bpp > 16 {
        return Err(format!("tiled surface bpp ({bpp}) must be a power of two <= 16"));
    }
    let pixel_log2 = tile.block_log2() - bpp.trailing_zeros();
    let w_log2 = (pixel_log2 + 1) / 2;
    let h_log2 = pixel_log2 - w_log2;
    Ok((1u32 << w_log2, 1u32 << h_log2, tile.block_bytes()))
}

/// Returns `(block_w_pixels, block_h_pixels, block_bytes)` for a 4-bpp GFX11 DCC metadata plane.
pub fn dcc_block_layout(pipe_xor_bits: u8, packers: u8, pipe_aligned: bool) -> (u32, u32, u64) {
    let mut pipes = u32::from(pipe_xor_bits & 0x7);
    if pipes > 1 && u32::from(packers & 0x7) == pipes {
        pipes += 1;
    }
    let dcc_block_log2 = if pipe_aligned { (8 + pipes).max(12) } else { 12 };
    let pixel_log2 = dcc_block_log2 + 6;
    let w_log2 = (pixel_log2 + 1) / 2;
    let h_log2 = pixel_log2 - w_log2;
    (1u32 << w_log2, 1u32 << h_log2, 1u64 << dcc_block_log2)
}

/// Validates tiled surface alignment, exact tile-rounded stride, and 48-bit VA bounds.
/// Returns `surface_bytes` (total tiled plane byte size).
pub fn validate_tiled_surface(
    desc: LinearSurfaceDesc,
    tile: AmdGfx11TileMode,
    bpp: u32,
) -> Result<u64, String> {
    let (block_w, block_h, block_bytes) = tiled_block_dimensions(tile, bpp)?;
    if tile == AmdGfx11TileMode::Sw64KbD && bpp < 8 {
        return Err(format!("64K_D tile mode requires bpp >= 8, got {bpp}"));
    }
    validate_surface_dims_and_va(desc, block_bytes, "tiled")?;

    let expected_stride = desc
        .width
        .checked_next_multiple_of(block_w)
        .and_then(|w| w.checked_mul(bpp))
        .ok_or_else(|| format!("tiled surface stride overflows for width {}", desc.width))?;
    if desc.stride_bytes != expected_stride {
        return Err(format!(
            "tiled surface stride {} does not match expected tile-aligned stride {expected_stride}",
            desc.stride_bytes
        ));
    }

    let tiles_x = u64::from(expected_stride) / (u64::from(block_w) * u64::from(bpp));
    let tiles_y = u64::from(desc.height.div_ceil(block_h));
    let surface_bytes = tiles_x
        .checked_mul(tiles_y)
        .and_then(|t| t.checked_mul(block_bytes))
        .ok_or_else(|| "tiled surface byte size overflows u64".to_string())?;
    validate_surface_va_range(desc.va, surface_bytes, "tiled")?;
    Ok(surface_bytes)
}

pub fn build_cb_color0_tiled(
    surface: LinearSurfaceDesc,
    tile: AmdGfx11TileMode,
    format: LinearColorFormat,
) -> Result<CbColorTargetRegs, String> {
    validate_tiled_surface(surface, tile, format.bytes_per_pixel())?;
    let (info, attrib) = cb_color_format_regs(format);
    let spi_col_format = SPI_SHADER_COL_FORMAT_FP16_ABGR;
    let sx_downconvert = 0;
    let fp16_packed_export = true;

    Ok(CbColorTargetRegs {
        base: (surface.va >> 8) as u32,
        base_ext: ((surface.va >> 40) & 0xFF) as u32,
        view: 0,
        info,
        attrib,
        attrib2: ((surface.height - 1) & 0x3FFF) | (((surface.width - 1) & 0x3FFF) << 14),
        attrib3: 0x0100_0000 | ((u32::from(tile.sw_mode()) & 0x1F) << 14),
        fdcc_control: 0,
        dcc_base: 0,
        dcc_base_ext: 0,
        spi_col_format,
        sx_downconvert,
        fp16_packed_export,
    })
}

pub fn build_sq_img_rsrc_tiled(
    surface: LinearSurfaceDesc,
    tile: AmdGfx11TileMode,
    dcc: Option<DccSurfaceDesc>,
    format: LinearTexFormat,
) -> Result<[u32; 8], String> {
    validate_tiled_surface(surface, tile, format.bytes_per_pixel())?;
    let (gfx11_format, dst_sel_12bit) = sq_img_format_regs(format);
    let (w0, w1, w2) = sq_img_rsrc_header(surface, gfx11_format);
    let w3 = (dst_sel_12bit & 0xFFF) | ((u32::from(tile.sw_mode()) & 0x1F) << 20) | (9 << 28);
    let w4 = 0;
    let w5 = 4 << 20;

    let (w6, w7) = match dcc {
        Some(dcc) => {
            if !matches!(format, LinearTexFormat::Color(c) if c.bytes_per_pixel() == 4) {
                return Err(format!(
                    "DCC metadata is only supported on 4-bpp color formats, got {format:?}"
                ));
            }
            if dcc.dcc_va == 0 || dcc.dcc_va % 4096 != 0 || dcc.dcc_va >= (1u64 << 48) {
                return Err(format!(
                    "DCC VA 0x{:x} must be non-zero, 4096-byte aligned, and < 48-bit",
                    dcc.dcc_va
                ));
            }
            if dcc.max_compressed_block > AMD_FMT_MOD_DCC_BLOCK_256B {
                return Err(format!(
                    "DCC max_compressed_block {} exceeds 2",
                    dcc.max_compressed_block
                ));
            }
            let w6 = ((((dcc.dcc_va >> 8) & 0xFF) as u32) << 24)
                | (2 << 20)
                | (u32::from(dcc.pipe_aligned) << 19)
                | ((u32::from(dcc.max_compressed_block) & 0x3) << 17)
                | (1 << 16);
            let w7 = (dcc.dcc_va >> 16) as u32;
            (w6, w7)
        }
        None => (0, 0),
    };

    Ok([w0, w1, w2, w3, w4, w5, w6, w7])
}

pub fn build_sq_img_samp_2d(filter: SamplerFilter) -> [u32; 4] {
    let w0 = 0x1000_0092;
    let w1 = 0;
    let w2 = match filter {
        SamplerFilter::Nearest => 0x2000_0000,
        SamplerFilter::Linear => 0x2050_0000,
    };
    let w3 = 0;
    [w0, w1, w2, w3]
}

pub fn build_attr_ring_buf_rsrc(attr_ring_va: u64, total_bytes: u32) -> Result<[u32; 4], String> {
    if attr_ring_va == 0
        || attr_ring_va % 65536 != 0
        || attr_ring_va >= (1u64 << 48)
        || total_bytes == 0
    {
        return Err(format!("invalid attribute ring VA 0x{attr_ring_va:x} or size {total_bytes}"));
    }

    let w0 = attr_ring_va as u32;
    let w1 = ((attr_ring_va >> 32) as u32) & 0xFFFF;
    let w2 = total_bytes;
    let w3 = 0x3003_FFAC;

    Ok([w0, w1, w2, w3])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cb_color0_and_sq_img_rsrc_encode_all_formats_and_pitch_msb() {
        let fourcc_cases = [
            (DrmFourcc::Argb8888, LinearColorFormat::Argb8888, 4),
            (DrmFourcc::Xrgb8888, LinearColorFormat::Xrgb8888, 4),
            (DrmFourcc::Abgr8888, LinearColorFormat::Abgr8888, 4),
            (DrmFourcc::Xbgr8888, LinearColorFormat::Xbgr8888, 4),
            (DrmFourcc::Argb2101010, LinearColorFormat::Argb2101010, 4),
            (DrmFourcc::Xrgb2101010, LinearColorFormat::Xrgb2101010, 4),
            (DrmFourcc::Abgr2101010, LinearColorFormat::Abgr2101010, 4),
            (DrmFourcc::Xbgr2101010, LinearColorFormat::Xbgr2101010, 4),
            (DrmFourcc::Abgr16161616f, LinearColorFormat::Abgr16161616F, 8),
            (DrmFourcc::Xbgr16161616f, LinearColorFormat::Xbgr16161616F, 8),
        ];
        for (fourcc, expected_fmt, expected_bpp) in fourcc_cases {
            assert_eq!(LinearColorFormat::from_fourcc(fourcc), Some(expected_fmt));
            assert_eq!(expected_fmt.bytes_per_pixel(), expected_bpp);
            assert_eq!(LinearTexFormat::Color(expected_fmt).bytes_per_pixel(), expected_bpp);
        }
        assert_eq!(LinearColorFormat::from_fourcc(DrmFourcc::Nv12), None);
        assert_eq!(LinearTexFormat::R8Unorm.bytes_per_pixel(), 1);
        assert_eq!(LinearTexFormat::Rg88Unorm.bytes_per_pixel(), 2);
        assert_eq!(LinearTexFormat::R16Unorm.bytes_per_pixel(), 2);
        assert_eq!(LinearTexFormat::Rg1616Unorm.bytes_per_pixel(), 4);

        let va = 0x0000_AB12_3456_7800u64;
        let base = (va >> 8) as u32;
        let base_ext = ((va >> 40) & 0xFF) as u32;
        assert_eq!(base, 0x1234_5678);
        assert_eq!(base_ext, 0xAB);

        let color_cases = [
            (LinearColorFormat::Argb8888, 0x0002_880Au32, 0u32, 4u32, true, 42u32, 0xF2Eu32),
            (LinearColorFormat::Xrgb8888, 0x0002_880A, 1 << 2, 4, true, 42, 0x32E),
            (LinearColorFormat::Abgr8888, 0x0002_800A, 0, 4, true, 42, 0xFAC),
            (LinearColorFormat::Xbgr8888, 0x0002_800A, 1 << 2, 4, true, 42, 0x3AC),
            (LinearColorFormat::Argb2101010, 0x0002_8809, 0, 4, true, 36, 0xF2E),
            (LinearColorFormat::Xrgb2101010, 0x0002_8809, 1 << 2, 4, true, 36, 0x32E),
            (LinearColorFormat::Abgr2101010, 0x0002_8009, 0, 4, true, 36, 0xFAC),
            (LinearColorFormat::Xbgr2101010, 0x0002_8009, 1 << 2, 4, true, 36, 0x3AC),
            (LinearColorFormat::Abgr16161616F, 0x0006_070C, 0, 4, true, 57, 0xFAC),
            (LinearColorFormat::Xbgr16161616F, 0x0006_070C, 1 << 2, 4, true, 57, 0x3AC),
        ];

        for (fmt, exp_info, exp_attrib, exp_spi_col, exp_fp16, exp_gfx11_fmt, exp_dst_sel) in
            color_cases
        {
            let bpp = fmt.bytes_per_pixel();
            let surf = LinearSurfaceDesc { va, width: 640, height: 360, stride_bytes: 768 * bpp };
            let cb = build_cb_color0_linear(surf, fmt).unwrap();
            assert_eq!(
                cb,
                CbColorTargetRegs {
                    base,
                    base_ext,
                    view: 0,
                    info: exp_info,
                    attrib: exp_attrib,
                    attrib2: 359 | (767 << 14),
                    attrib3: 0x0100_0000,
                    fdcc_control: 0,
                    dcc_base: 0,
                    dcc_base_ext: 0,
                    spi_col_format: exp_spi_col,
                    sx_downconvert: 0,
                    fp16_packed_export: exp_fp16,
                }
            );

            let rsrc = build_sq_img_rsrc_linear(surf, LinearTexFormat::Color(fmt)).unwrap();
            assert_eq!(
                rsrc,
                [
                    base,
                    base_ext | (exp_gfx11_fmt << 20) | ((639 & 0x3) << 30),
                    (639 >> 2) | (359 << 14),
                    exp_dst_sel | (9 << 28),
                    767,
                    4 << 20,
                    0,
                    0,
                ]
            );
        }

        let yuv_cases = [
            (LinearTexFormat::R8Unorm, 1u32, 0x204u32),
            (LinearTexFormat::Rg88Unorm, 14, 0x22C),
            (LinearTexFormat::R16Unorm, 7, 0x204),
            (LinearTexFormat::Rg1616Unorm, 23, 0x22C),
        ];
        for (fmt, exp_gfx11_fmt, exp_dst_sel) in yuv_cases {
            let bpp = fmt.bytes_per_pixel();
            let surf = LinearSurfaceDesc { va, width: 512, height: 256, stride_bytes: 512 * bpp };
            let rsrc = build_sq_img_rsrc_linear(surf, fmt).unwrap();
            assert_eq!(
                rsrc,
                [
                    base,
                    base_ext | (exp_gfx11_fmt << 20) | ((511 & 0x3) << 30),
                    (511 >> 2) | (255 << 14),
                    exp_dst_sel | (9 << 28),
                    511,
                    4 << 20,
                    0,
                    0,
                ]
            );
        }

        // Verify pitch_pixels = 8192 (PITCH_MSB bit 13 = 0) and 8256 (PITCH_MSB bit 13 = 1).
        for pitch_pixels in [8192u32, 8256u32] {
            let surf =
                LinearSurfaceDesc { va, width: 8192, height: 64, stride_bytes: pitch_pixels * 4 };
            let cb = build_cb_color0_linear(surf, LinearColorFormat::Argb8888).unwrap();
            assert_eq!(cb.attrib2, 63 | ((pitch_pixels - 1) << 14));

            let rsrc =
                build_sq_img_rsrc_linear(surf, LinearTexFormat::Color(LinearColorFormat::Argb8888))
                    .unwrap();
            assert_eq!(rsrc[4], pitch_pixels - 1);
            let expected_pitch_msb = u32::from(pitch_pixels > 8192);
            assert_eq!((rsrc[4] >> 13) & 1, expected_pitch_msb);
        }

        assert_eq!(build_sq_img_samp_2d(SamplerFilter::Nearest), [0x1000_0092, 0, 0x2000_0000, 0]);
        assert_eq!(build_sq_img_samp_2d(SamplerFilter::Linear), [0x1000_0092, 0, 0x2050_0000, 0]);

        let attr_rsrc = build_attr_ring_buf_rsrc(0x0000_0012_3456_0000, 3 * 512 * 1024).unwrap();
        assert_eq!(attr_rsrc, [0x3456_0000, 0x0012, 3 * 512 * 1024, 0x3003_FFAC]);
        assert!(build_attr_ring_buf_rsrc(0, 4096).is_err());
        assert!(build_attr_ring_buf_rsrc(0x1_0100, 4096).is_err());
        assert!(build_attr_ring_buf_rsrc(1u64 << 48, 4096).is_err());
        assert!(build_attr_ring_buf_rsrc(0x10_0000, 0).is_err());
    }

    #[test]
    fn linear_surface_validation_rejects_unaligned_and_oob() {
        let valid = LinearSurfaceDesc { va: 0x1000_0000, width: 64, height: 64, stride_bytes: 256 };
        assert_eq!(validate_linear_surface(valid, 4), Ok(64));

        // bpp == 0
        assert!(validate_linear_surface(valid, 0).is_err());

        // Unaligned VA
        assert!(
            validate_linear_surface(LinearSurfaceDesc { va: 0x1000_0080, ..valid }, 4,).is_err()
        );

        // Zero, >= 48-bit VA, and 48-bit VA end wraparound
        assert!(validate_linear_surface(LinearSurfaceDesc { va: 0, ..valid }, 4).is_err());
        assert!(validate_linear_surface(LinearSurfaceDesc { va: 1u64 << 48, ..valid }, 4,).is_err());
        assert!(validate_linear_surface(
            LinearSurfaceDesc {
                va: (1u64 << 48) - 256,
                width: 64,
                height: 2,
                stride_bytes: 256
            },
            4,
        )
        .is_err());

        // Unaligned / zero / non-bpp-divisible stride
        assert!(
            validate_linear_surface(LinearSurfaceDesc { stride_bytes: 0, ..valid }, 4,).is_err()
        );
        assert!(
            validate_linear_surface(LinearSurfaceDesc { stride_bytes: 384, ..valid }, 4,).is_err()
        );
        assert!(validate_linear_surface(valid, 3).is_err());

        // stride < width * bpp
        assert!(validate_linear_surface(
            LinearSurfaceDesc { width: 65, stride_bytes: 256, ..valid },
            4,
        )
        .is_err());

        // width / height == 0 or > 16384
        assert!(validate_linear_surface(LinearSurfaceDesc { width: 0, ..valid }, 4).is_err());
        assert!(validate_linear_surface(LinearSurfaceDesc { height: 0, ..valid }, 4).is_err());
        assert!(validate_linear_surface(
            LinearSurfaceDesc { width: 16385, stride_bytes: 16640 * 4, ..valid },
            4,
        )
        .is_err());
        assert!(validate_linear_surface(LinearSurfaceDesc { height: 16385, ..valid }, 4,).is_err());

        // pitch_pixels > 16384
        assert!(validate_linear_surface(
            LinearSurfaceDesc { width: 16384, stride_bytes: 16640 * 4, ..valid },
            4,
        )
        .is_err());

        // Propagation through builders
        let bad_va = LinearSurfaceDesc { va: 0x1000_0040, ..valid };
        assert!(build_cb_color0_linear(bad_va, LinearColorFormat::Argb8888).is_err());
        assert!(build_sq_img_rsrc_linear(
            bad_va,
            LinearTexFormat::Color(LinearColorFormat::Argb8888)
        )
        .is_err());
    }

    #[test]
    fn gfx11_modifier_codec_block_layout_and_tiled_dcc_descriptors() {
        // Exact Navi 31 (pipe_xor_bits=5, packers=5) hex modifier values.
        assert_eq!(decode_amd_gfx11_modifier(0, 5, 5), Some(DecodedAmdModifier::Linear));
        assert_eq!(
            encode_amd_gfx11_modifier(AmdGfx11TileMode::Sw256KbRX, None, 5, 5),
            0x0200_0000_28a0_1f04
        );
        assert_eq!(
            encode_amd_gfx11_modifier(AmdGfx11TileMode::Sw64KbRX, None, 5, 5),
            0x0200_0000_28a0_1b04
        );
        assert_eq!(
            encode_amd_gfx11_modifier(AmdGfx11TileMode::Sw256KbRX, Some(DCC_RETILE_128B), 5, 5),
            0x0200_0000_28a6_7f04
        );
        assert_eq!(
            encode_amd_gfx11_modifier(AmdGfx11TileMode::Sw256KbRX, Some(DCC_RETILE_64B), 5, 5),
            0x0200_0000_28a3_7f04
        );
        assert_eq!(
            encode_amd_gfx11_modifier(AmdGfx11TileMode::Sw256KbRX, Some(DCC_PIPE_ALIGN_128B), 5, 5),
            0x0200_0000_28a6_bf04
        );
        assert_eq!(
            encode_amd_gfx11_modifier(AmdGfx11TileMode::Sw64KbRX, Some(DCC_RETILE_128B), 5, 5),
            0x0200_0000_28a6_7b04
        );
        assert_eq!(
            encode_amd_gfx11_modifier(AmdGfx11TileMode::Sw64KbRX, Some(DCC_RETILE_64B), 5, 5),
            0x0200_0000_28a3_7b04
        );
        assert_eq!(
            encode_amd_gfx11_modifier(AmdGfx11TileMode::Sw64KbRX, Some(DCC_PIPE_ALIGN_128B), 5, 5),
            0x0200_0000_28a6_bb04
        );
        assert_eq!(
            encode_amd_gfx11_modifier(AmdGfx11TileMode::Sw64KbD, None, 5, 5),
            0x0200_0000_0000_0a04
        );

        for hex in [
            0x0200_0000_28a0_1f04u64,
            0x0200_0000_28a0_1b04,
            0x0200_0000_28a6_7f04,
            0x0200_0000_28a3_7f04,
            0x0200_0000_28a6_bf04,
            0x0200_0000_28a6_7b04,
            0x0200_0000_28a3_7b04,
            0x0200_0000_28a6_bb04,
            0x0200_0000_0000_0a04,
        ] {
            let decoded = decode_amd_gfx11_modifier(hex, 5, 5).expect("valid Navi 31 modifier");
            match decoded {
                DecodedAmdModifier::Tiled { tile, dcc } => {
                    assert_eq!(encode_amd_gfx11_modifier(tile, dcc, 5, 5), hex);
                }
                DecodedAmdModifier::Linear => panic!("unexpected Linear for {hex:#x}"),
            }
        }

        // Rejection checks.
        assert_eq!(decode_amd_gfx11_modifier(0x0200_0000_28a0_1f04, 4, 5), None); // wrong pipe_xor_bits
        assert_eq!(decode_amd_gfx11_modifier(0x0200_0000_28a0_1f04, 5, 4), None); // wrong packers
        assert_eq!(decode_amd_gfx11_modifier(0x0100_0000_28a0_1f04, 5, 5), None); // wrong vendor
        assert_eq!(decode_amd_gfx11_modifier(0x0200_0000_28a0_1f02, 5, 5), None); // wrong tile ver
        assert_eq!(decode_amd_gfx11_modifier(0x0200_0010_28a0_1f04, 5, 5), None); // reserved [55:36]
        assert_eq!(decode_amd_gfx11_modifier(0x0200_0000_28b0_1f04, 5, 5), None); // DCC_CONSTANT_ENCODE
        assert_eq!(decode_amd_gfx11_modifier(0x0200_0000_29a0_1f04, 5, 5), None); // GFX9 BANK_XOR_BITS
        assert_eq!(decode_amd_gfx11_modifier(0x0200_0000_68a0_1f04, 5, 5), None); // GFX9 RB
        assert_eq!(decode_amd_gfx11_modifier(0x0200_0002_28a0_1f04, 5, 5), None); // GFX9 PIPE
        assert_eq!(decode_amd_gfx11_modifier(0x0200_0000_28a6_ff04, 5, 5), None); // DCC_RETILE | DCC_PIPE_ALIGN
        assert_eq!(decode_amd_gfx11_modifier(0x0200_0000_28ac_7f04, 5, 5), None); // max_compressed_block = 3
        assert_eq!(decode_amd_gfx11_modifier(0x0200_0000_28a0_5f04, 5, 5), None); // DCC=0 with DCC_RETILE=1
        assert_eq!(decode_amd_gfx11_modifier(0x0200_0000_28a0_0a04, 5, 5), None); // 64K_D with XOR bits
        assert_eq!(decode_amd_gfx11_modifier(0x0200_0000_0000_2a04, 5, 5), None); // 64K_D with DCC=1

        // Capability modifier list ordering & invariants.
        let sample_argb = gfx11_sample_modifiers(DrmFourcc::Argb8888, 5, 5);
        assert_eq!(sample_argb.last().copied(), Some(0));
        assert_eq!(sample_argb[0], 0x0200_0000_28a6_7f04);
        assert_eq!(sample_argb[4], 0x0200_0000_28a6_7b04);
        assert_eq!(gfx11_sample_modifiers(DrmFourcc::Abgr8888, 5, 5), sample_argb);
        assert_eq!(gfx11_sample_modifiers(DrmFourcc::Xbgr8888, 5, 5), sample_argb);

        let sample_4pipes = gfx11_sample_modifiers(DrmFourcc::Argb8888, 4, 4);
        assert_eq!(
            decode_amd_gfx11_modifier(sample_4pipes[0], 4, 4),
            Some(DecodedAmdModifier::Tiled {
                tile: AmdGfx11TileMode::Sw64KbRX,
                dcc: Some(DCC_RETILE_128B),
            })
        );

        let sample_fp16 = gfx11_sample_modifiers(DrmFourcc::Abgr16161616f, 5, 5);
        assert_eq!(
            sample_fp16,
            vec![0x0200_0000_28a0_1f04, 0x0200_0000_28a0_1b04, 0x0200_0000_0000_0a04, 0]
        );
        let sample_nv12 = gfx11_sample_modifiers(DrmFourcc::Nv12, 5, 5);
        assert_eq!(sample_nv12, vec![0x0200_0000_28a0_1f04, 0x0200_0000_28a0_1b04, 0]);
        assert_eq!(gfx11_sample_modifiers(DrmFourcc::Rgba8888, 5, 5), vec![0]);

        let render_xrgb = gfx11_render_modifiers(DrmFourcc::Xrgb8888, 5, 5);
        assert_eq!(render_xrgb, vec![0x0200_0000_28a0_1f04, 0x0200_0000_28a0_1b04, 0]);
        assert_eq!(gfx11_render_modifiers(DrmFourcc::Abgr16161616f, 5, 5), vec![0]);

        // Block dimensions across 1/2/4/8 bpp.
        assert_eq!(tiled_block_dimensions(AmdGfx11TileMode::Sw64KbRX, 1), Ok((256, 256, 65536)));
        assert_eq!(tiled_block_dimensions(AmdGfx11TileMode::Sw64KbRX, 2), Ok((256, 128, 65536)));
        assert_eq!(tiled_block_dimensions(AmdGfx11TileMode::Sw64KbRX, 4), Ok((128, 128, 65536)));
        assert_eq!(tiled_block_dimensions(AmdGfx11TileMode::Sw64KbRX, 8), Ok((128, 64, 65536)));
        assert_eq!(tiled_block_dimensions(AmdGfx11TileMode::Sw64KbD, 8), Ok((128, 64, 65536)));
        assert_eq!(tiled_block_dimensions(AmdGfx11TileMode::Sw256KbRX, 1), Ok((512, 512, 262144)));
        assert_eq!(tiled_block_dimensions(AmdGfx11TileMode::Sw256KbRX, 2), Ok((512, 256, 262144)));
        assert_eq!(tiled_block_dimensions(AmdGfx11TileMode::Sw256KbRX, 4), Ok((256, 256, 262144)));
        assert_eq!(tiled_block_dimensions(AmdGfx11TileMode::Sw256KbRX, 8), Ok((256, 128, 262144)));
        assert!(tiled_block_dimensions(AmdGfx11TileMode::Sw64KbRX, 0).is_err());
        assert!(tiled_block_dimensions(AmdGfx11TileMode::Sw64KbRX, 3).is_err());
        assert!(tiled_block_dimensions(AmdGfx11TileMode::Sw64KbRX, 32).is_err());

        assert_eq!(dcc_block_layout(5, 5, true), (1024, 1024, 16384));
        assert_eq!(dcc_block_layout(5, 5, false), (512, 512, 4096));
        assert_eq!(dcc_block_layout(4, 3, true), (512, 512, 4096));
        assert_eq!(dcc_block_layout(4, 4, true), (1024, 512, 8192));

        // Tiled surface validation & descriptors.
        let va_256k = 0x0000_AB12_3458_0000u64;
        assert_eq!(va_256k % 262144, 0);
        let surf_300x200 =
            LinearSurfaceDesc { va: va_256k, width: 300, height: 200, stride_bytes: 512 * 4 };
        assert_eq!(
            validate_tiled_surface(surf_300x200, AmdGfx11TileMode::Sw256KbRX, 4),
            Ok(2 * 262144)
        );

        // Over-padded stride, unaligned VA, 64K_D on 4bpp, and 48-bit wrap rejected.
        assert!(validate_tiled_surface(
            LinearSurfaceDesc { stride_bytes: 768 * 4, ..surf_300x200 },
            AmdGfx11TileMode::Sw256KbRX,
            4
        )
        .is_err());
        assert!(validate_tiled_surface(
            LinearSurfaceDesc { va: va_256k + 65536, ..surf_300x200 },
            AmdGfx11TileMode::Sw256KbRX,
            4
        )
        .is_err());
        assert!(validate_tiled_surface(surf_300x200, AmdGfx11TileMode::Sw64KbD, 4).is_err());
        assert!(validate_tiled_surface(
            LinearSurfaceDesc { va: (1u64 << 48) - 262144, ..surf_300x200 },
            AmdGfx11TileMode::Sw256KbRX,
            4
        )
        .is_err());

        let cb_tiled = build_cb_color0_tiled(
            surf_300x200,
            AmdGfx11TileMode::Sw256KbRX,
            LinearColorFormat::Xrgb8888,
        )
        .unwrap();
        assert_eq!(cb_tiled.base, (va_256k >> 8) as u32);
        assert_eq!(cb_tiled.base_ext, 0xAB);
        assert_eq!(cb_tiled.attrib2, 199 | (299 << 14));
        assert_eq!(cb_tiled.attrib3, 0x0100_0000 | (31 << 14));
        assert_eq!(cb_tiled.fdcc_control, 0);
        assert_eq!(cb_tiled.dcc_base, 0);
        assert_eq!(cb_tiled.dcc_base_ext, 0);

        let rsrc_no_dcc = build_sq_img_rsrc_tiled(
            surf_300x200,
            AmdGfx11TileMode::Sw256KbRX,
            None,
            LinearTexFormat::Color(LinearColorFormat::Argb8888),
        )
        .unwrap();
        assert_eq!(rsrc_no_dcc[0], (va_256k >> 8) as u32);
        assert_eq!(rsrc_no_dcc[3], 0xF2E | (31 << 20) | (9 << 28));
        assert_eq!(rsrc_no_dcc[4], 0);
        assert_eq!(rsrc_no_dcc[5], 4 << 20);
        assert_eq!(rsrc_no_dcc[6], 0);
        assert_eq!(rsrc_no_dcc[7], 0);

        let dcc_va = 0x0000_CD12_3456_C000u64; // 16 KiB aligned
        let rsrc_dcc_128 = build_sq_img_rsrc_tiled(
            surf_300x200,
            AmdGfx11TileMode::Sw256KbRX,
            Some(DccSurfaceDesc {
                dcc_va,
                pipe_aligned: true,
                max_compressed_block: AMD_FMT_MOD_DCC_BLOCK_128B,
            }),
            LinearTexFormat::Color(LinearColorFormat::Argb8888),
        )
        .unwrap();
        assert_eq!(rsrc_dcc_128[4], 0);
        assert_eq!(rsrc_dcc_128[6] & 0x00FF_FFFF, 0x002B_0000);
        assert_eq!(rsrc_dcc_128[6] >> 24, 0xC0);
        assert_eq!(rsrc_dcc_128[7], 0xCD12_3456);

        let rsrc_dcc_64 = build_sq_img_rsrc_tiled(
            surf_300x200,
            AmdGfx11TileMode::Sw256KbRX,
            Some(DccSurfaceDesc {
                dcc_va,
                pipe_aligned: true,
                max_compressed_block: AMD_FMT_MOD_DCC_BLOCK_64B,
            }),
            LinearTexFormat::Color(LinearColorFormat::Xrgb8888),
        )
        .unwrap();
        assert_eq!(rsrc_dcc_64[6] & 0x00FF_FFFF, 0x0029_0000);

        // DCC rejected on non-4bpp color and on 4bpp YUV chroma (Rg1616Unorm).
        let dcc_ok = DccSurfaceDesc {
            dcc_va,
            pipe_aligned: true,
            max_compressed_block: AMD_FMT_MOD_DCC_BLOCK_128B,
        };
        assert!(build_sq_img_rsrc_tiled(
            surf_300x200,
            AmdGfx11TileMode::Sw256KbRX,
            Some(dcc_ok),
            LinearTexFormat::Rg1616Unorm,
        )
        .is_err());
        let surf_fp16 =
            LinearSurfaceDesc { va: va_256k, width: 128, height: 128, stride_bytes: 256 * 8 };
        assert!(build_sq_img_rsrc_tiled(
            surf_fp16,
            AmdGfx11TileMode::Sw256KbRX,
            Some(dcc_ok),
            LinearTexFormat::Color(LinearColorFormat::Abgr16161616F),
        )
        .is_err());
        assert!(build_sq_img_rsrc_tiled(
            surf_300x200,
            AmdGfx11TileMode::Sw256KbRX,
            Some(DccSurfaceDesc { dcc_va: dcc_va + 256, ..dcc_ok }),
            LinearTexFormat::Color(LinearColorFormat::Argb8888),
        )
        .is_err());
        assert!(build_sq_img_rsrc_tiled(
            surf_300x200,
            AmdGfx11TileMode::Sw256KbRX,
            Some(DccSurfaceDesc { max_compressed_block: 3, ..dcc_ok }),
            LinearTexFormat::Color(LinearColorFormat::Argb8888),
        )
        .is_err());
    }
}
