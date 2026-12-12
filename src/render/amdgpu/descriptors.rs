//! GFX1100 (Navi 31 / GC 11.0.0) linear CB, texture, sampler, and buffer descriptor builders.

#![allow(dead_code)]

use drm::buffer::DrmFourcc;

use crate::render::amdgpu::regs::SPI_SHADER_COL_FORMAT_FP16_ABGR;

pub const GFX11_LINEAR_ALIGN_BYTES: u64 = 256;
pub const GFX11_MAX_DIM: u32 = 16384;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SamplerFilter {
    Nearest,
    Linear,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinearColorFormat {
    Argb8888,
    Xrgb8888,
    Abgr8888,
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

pub fn validate_linear_surface(desc: LinearSurfaceDesc, bpp: u32) -> Result<u32, String> {
    if bpp == 0 {
        return Err("linear surface bpp must be non-zero".to_string());
    }
    if desc.width == 0
        || desc.height == 0
        || desc.width > GFX11_MAX_DIM
        || desc.height > GFX11_MAX_DIM
    {
        return Err(format!(
            "linear surface dimensions {}x{} out of range 1..={GFX11_MAX_DIM}",
            desc.width, desc.height
        ));
    }
    if desc.va == 0 || desc.va % GFX11_LINEAR_ALIGN_BYTES != 0 || desc.va >= (1u64 << 48) {
        return Err(format!(
            "linear surface VA 0x{:x} must be non-zero, 256-byte aligned, and < 48-bit",
            desc.va
        ));
    }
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
    if !desc
        .va
        .checked_add(surface_bytes)
        .is_some_and(|end| end <= (1u64 << 48))
    {
        return Err(format!(
            "linear surface VA range 0x{:x} + {surface_bytes} exceeds 48-bit GPU VA space",
            desc.va
        ));
    }
    Ok(pitch_pixels)
}

pub fn build_cb_color0_linear(
    surface: LinearSurfaceDesc,
    format: LinearColorFormat,
) -> Result<CbColorTargetRegs, String> {
    let pitch_pixels = validate_linear_surface(surface, format.bytes_per_pixel())?;
    let (info, attrib) = match format {
        LinearColorFormat::Argb8888 => (0x0002_880A, 0),
        LinearColorFormat::Xrgb8888 => (0x0002_880A, 1 << 2),
        LinearColorFormat::Abgr8888 => (0x0002_800A, 0),
        LinearColorFormat::Argb2101010 => (0x0002_8809, 0),
        LinearColorFormat::Xrgb2101010 => (0x0002_8809, 1 << 2),
        LinearColorFormat::Abgr2101010 => (0x0002_8009, 0),
        LinearColorFormat::Xbgr2101010 => (0x0002_8009, 1 << 2),
        LinearColorFormat::Abgr16161616F => (0x0006_070C, 0),
        LinearColorFormat::Xbgr16161616F => (0x0006_070C, 1 << 2),
    };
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
    let (gfx11_format, dst_sel_12bit): (u32, u32) = match format {
        LinearTexFormat::Color(LinearColorFormat::Argb8888) => (42, 0xF2E),
        LinearTexFormat::Color(LinearColorFormat::Xrgb8888) => (42, 0x32E),
        LinearTexFormat::Color(LinearColorFormat::Abgr8888) => (42, 0xFAC),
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
    };

    let w_m1 = surface.width - 1;
    let h_m1 = surface.height - 1;
    let p_m1 = pitch_pixels - 1;

    let w0 = (surface.va >> 8) as u32;
    let w1 =
        ((surface.va >> 40) as u32 & 0xFF) | ((gfx11_format & 0xFF) << 20) | ((w_m1 & 0x3) << 30);
    let w2 = ((w_m1 >> 2) & 0xFFF) | ((h_m1 & 0x3FFF) << 14);
    let w3 = (dst_sel_12bit & 0xFFF) | (9 << 28);
    let w4 = p_m1 & 0x3FFF;
    let w5 = 4 << 20;
    let w6 = 0;
    let w7 = 0;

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
}
