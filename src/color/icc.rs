//! Fits an ICC matrix/TRC profile onto a parametric image description.
//!
//! tema renders only parametric descriptions, so an ICC profile is accepted
//! when its colorants, white point, and tone curves are equivalent to one.
//! Every other profile is rejected with a message for
//! `wp_image_description_v1.failed`.

use moxcms::{ColorProfile, DataColorSpace, ParsingOptions, ProfileClass, ToneReprCurve, Xyzd};

use super::{
    description::ImageDescriptionParams,
    luminance::Luminances,
    primaries::{bradford, invert3, mul3, NamedPrimaries, Primaries},
    tf::TransferFunction,
};

/// Largest ICC profile `set_icc_file` accepts, in bytes (the protocol limit).
pub const MAX_ICC_SIZE: u32 = 32 * 1024 * 1024;

/// Largest ICC profile `fit_icc` parses. Parsing runs on the event loop, and a
/// matrix/TRC profile, even with three 40000-entry curves, is far below this.
pub const MAX_FITTED_ICC_SIZE: u32 = 4 * 1024 * 1024;

/// The ICC profile connection space illuminant (D50), `XYZ` with `Y = 1`.
const PCS_D50: [f64; 3] = [0.9642, 1.0, 0.8249];

/// CIE 1931 xy of D65, the white of sRGB and most displays.
const D65_XY: (f64, f64) = (0.3127, 0.3290);

/// Fitted primaries within this distance of a named set, on every coordinate,
/// become that named set. Named sets differ by at least 0.01 somewhere.
const NAMED_PRIMARIES_TOLERANCE: f64 = 0.002;

/// Largest difference, in linear light on `[0, 1]`, between a profile tone
/// curve and the transfer function it is matched to. sRGB and gamma 2.2
/// differ by 0.0085.
const CURVE_TOLERANCE: f64 = 0.002;

/// The tone curve is sampled at `CURVE_INTERVALS + 1` evenly spaced inputs.
const CURVE_INTERVALS: usize = 1024;

/// Largest BT.1886 black level, relative to white, that is accepted.
const MAX_BT1886_BLACK: f64 = 0.1;

/// BT.1886 reference white, in cd/m², used as the luminance scale when a
/// curve has a raised black.
const BT1886_WHITE: f64 = 100.0;

const NAMED: [NamedPrimaries; 10] = [
    NamedPrimaries::Srgb,
    NamedPrimaries::PalM,
    NamedPrimaries::Pal,
    NamedPrimaries::Ntsc,
    NamedPrimaries::GenericFilm,
    NamedPrimaries::Bt2020,
    NamedPrimaries::Cie1931Xyz,
    NamedPrimaries::DciP3,
    NamedPrimaries::DisplayP3,
    NamedPrimaries::AdobeRgb,
];

const IDENTITY: [[f64; 3]; 3] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

/// Parameters for the image description equivalent to `bytes`, or why there is none.
pub fn fit_icc(bytes: &[u8]) -> Result<ImageDescriptionParams, String> {
    if bytes.len() > MAX_FITTED_ICC_SIZE as usize {
        return Err("ICC profile is larger than 4 MiB".to_string());
    }
    let options = ParsingOptions {
        max_profile_size: MAX_FITTED_ICC_SIZE as usize + 1,
        ..ParsingOptions::default()
    };
    let profile = ColorProfile::new_from_slice_with_options(bytes, options)
        .map_err(|error| format!("invalid ICC profile: {error}"))?;
    // moxcms reads version 3 as 2.4, so check the major version byte itself.
    // A parsed profile is at least 132 bytes long.
    let major = bytes[8];
    if major != 2 && major != 4 {
        return Err(format!("ICC profile version {major} is not 2 or 4"));
    }
    if profile.color_space != DataColorSpace::Rgb {
        return Err("ICC profile is not an RGB profile".to_string());
    }
    if !matches!(profile.profile_class, ProfileClass::DisplayDevice | ProfileClass::ColorSpace) {
        return Err("ICC profile class is not display or color space".to_string());
    }
    if profile.pcs != DataColorSpace::Xyz {
        return Err("ICC profile connection space is not XYZ".to_string());
    }
    if has_lut(&profile) {
        return Err("ICC profiles with A2B or B2A lookup tables are not supported".to_string());
    }
    let (Some(red), Some(green), Some(blue)) =
        (&profile.red_trc, &profile.green_trc, &profile.blue_trc)
    else {
        return Err("ICC profile has no rTRC, gTRC, and bTRC tone curves".to_string());
    };
    let unsupported_curve = || "ICC tone curve is not a supported transfer function".to_string();
    let curve = fit_curve(red).ok_or_else(unsupported_curve)?;
    if !curve_matches(green, curve) || !curve_matches(blue, curve) {
        return Err("ICC tone curves differ between channels".to_string());
    }
    let (primaries, named_primaries) = fit_primaries(&profile, major)?;
    let (tf, luminances) = match curve {
        FittedCurve::Function(tf) => (tf, Luminances::for_transfer_function(tf)),
        FittedCurve::Bt1886 { black } => {
            let luminances = Luminances {
                min: black * BT1886_WHITE,
                max: BT1886_WHITE,
                white: BT1886_WHITE,
            };
            // Same ratio as wp_image_description_creator_params_v1.create.
            let lb_over_lw = (luminances.min / luminances.max) as f32;
            (TransferFunction::Bt1886 { lb_over_lw }, luminances)
        }
    };
    Ok(ImageDescriptionParams {
        tf,
        primaries,
        named_primaries,
        luminances,
        target_primaries: primaries,
        target_luminances: (luminances.min, luminances.max),
        max_cll: None,
        max_fall: None,
    })
}

fn has_lut(profile: &ColorProfile) -> bool {
    profile.lut_a_to_b_perceptual.is_some()
        || profile.lut_a_to_b_colorimetric.is_some()
        || profile.lut_a_to_b_saturation.is_some()
        || profile.lut_b_to_a_perceptual.is_some()
        || profile.lut_b_to_a_colorimetric.is_some()
        || profile.lut_b_to_a_saturation.is_some()
}

fn fit_primaries(
    profile: &ColorProfile,
    major: u8,
) -> Result<(Primaries, Option<NamedPrimaries>), String> {
    let to_native = native_adaptation(profile, major)?;
    let fitted = fitted_primaries(profile, to_native)?;
    if profile.chromatic_adaptation.is_none() && major == 2 {
        // Version 2 display profiles without chad often name D50 as their white
        // while their D50-adapted colorants were meant for D65. Try that too, and
        // use it only when it snaps to a named set.
        let d65 = xyz_to_xy(PCS_D50)
            .and_then(|pcs| bradford(pcs, D65_XY))
            .map(|m| {
                [
                    [m[0][0], m[0][1], m[0][2]],
                    [m[1][0], m[1][1], m[1][2]],
                    [m[2][0], m[2][1], m[2][2]],
                ]
            })
            .and_then(|matrix| fitted_primaries(profile, matrix).ok());
        if let Some(named) = d65.and_then(named_for) {
            return Ok((named.chromaticities(), Some(named)));
        }
    }
    if let Some(named) = named_for(fitted) {
        return Ok((named.chromaticities(), Some(named)));
    }
    let rounded = Primaries {
        r: round_xy(fitted.r),
        g: round_xy(fitted.g),
        b: round_xy(fitted.b),
        w: round_xy(fitted.w),
    };
    Primaries::from_chromaticities(rounded.r, rounded.g, rounded.b, rounded.w)
        .map(|primaries| (primaries, None))
        .ok_or_else(|| "ICC primaries are unusable".to_string())
}

/// The primaries and white of the colorants, adapted by `to_native`.
fn fitted_primaries(profile: &ColorProfile, to_native: [[f64; 3]; 3]) -> Result<Primaries, String> {
    let red = mul3(to_native, xyz(profile.red_colorant));
    let green = mul3(to_native, xyz(profile.green_colorant));
    let blue = mul3(to_native, xyz(profile.blue_colorant));
    let white =
        [red[0] + green[0] + blue[0], red[1] + green[1] + blue[1], red[2] + green[2] + blue[2]];
    let unusable = || "ICC colorants are missing or unusable".to_string();
    Ok(Primaries {
        r: xyz_to_xy(red).ok_or_else(unusable)?,
        g: xyz_to_xy(green).ok_or_else(unusable)?,
        b: xyz_to_xy(blue).ok_or_else(unusable)?,
        w: xyz_to_xy(white).ok_or_else(unusable)?,
    })
}

/// The named primaries set that `fitted` snaps to, if any.
fn named_for(fitted: Primaries) -> Option<NamedPrimaries> {
    NAMED
        .into_iter()
        .find(|named| close(named.chromaticities(), fitted))
}

/// Matrix from the profile's D50-adapted colorants back to the device's own white.
///
/// `chad` is the adaptation the profile maker used, so its inverse undoes it.
/// A version 2 profile without `chad` keeps the real white in `wtpt` and its
/// colorants were Bradford-adapted from it (the LittleCMS reading of display
/// profiles, applied to every version 2 class here). Otherwise the colorants
/// are used as they are. moxcms returns no `chad` for a malformed one.
fn native_adaptation(profile: &ColorProfile, major: u8) -> Result<[[f64; 3]; 3], String> {
    if let Some(chad) = profile.chromatic_adaptation {
        return invert3(chad.v)
            .ok_or_else(|| "ICC chromatic adaptation matrix is singular".to_string());
    }
    if major == 2 {
        if let Some(media) = profile.media_white_point {
            let unusable = || "ICC media white point is unusable".to_string();
            let pcs = xyz_to_xy(PCS_D50).ok_or_else(unusable)?;
            let media = xyz_to_xy(xyz(media)).ok_or_else(unusable)?;
            let matrix = bradford(pcs, media).ok_or_else(unusable)?;
            return Ok([
                [matrix[0][0], matrix[0][1], matrix[0][2]],
                [matrix[1][0], matrix[1][1], matrix[1][2]],
                [matrix[2][0], matrix[2][1], matrix[2][2]],
            ]);
        }
    }
    Ok(IDENTITY)
}

fn xyz(value: Xyzd) -> [f64; 3] {
    [value.x, value.y, value.z]
}

/// CIE 1931 xy of an XYZ value. `None` when `X + Y + Z` is not positive.
fn xyz_to_xy(xyz: [f64; 3]) -> Option<(f64, f64)> {
    let sum = xyz[0] + xyz[1] + xyz[2];
    if !sum.is_finite() || sum <= 1e-9 {
        return None;
    }
    Some((xyz[0] / sum, xyz[1] / sum))
}

/// Rounds to the protocol's 1e-6 chromaticity unit.
fn round_xy((x, y): (f64, f64)) -> (f64, f64) {
    ((x * 1_000_000.0).round() / 1_000_000.0, (y * 1_000_000.0).round() / 1_000_000.0)
}

fn close(named: Primaries, fitted: Primaries) -> bool {
    [(named.r, fitted.r), (named.g, fitted.g), (named.b, fitted.b), (named.w, fitted.w)]
        .into_iter()
        .all(|(left, right)| {
            (left.0 - right.0).abs() <= NAMED_PRIMARIES_TOLERANCE
                && (left.1 - right.1).abs() <= NAMED_PRIMARIES_TOLERANCE
        })
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum FittedCurve {
    Function(TransferFunction),
    /// BT.1886 whose curve starts at `black` (`Lb / Lw`) instead of 0.
    Bt1886 {
        black: f64,
    },
}

/// The first match wins: linear, gamma 2.2, gamma 2.8, sRGB, PQ, a pure
/// power curve (exponent rounded to 1e-4, as `set_tf_power` would give it),
/// then BT.1886 with a raised black. PQ is at least 0.39 away from the
/// others and 0.10 from its best pure power fit, so the order only matters
/// against the power fit, which PQ precedes.
fn fit_curve(curve: &ToneReprCurve) -> Option<FittedCurve> {
    let samples = sample_curve(curve)?;
    let fits_curve =
        |fitted: FittedCurve| max_error(&samples, |x| expected(fitted, x)) <= CURVE_TOLERANCE;
    let fits = |tf: TransferFunction| fits_curve(FittedCurve::Function(tf));
    for tf in [
        TransferFunction::ExtLinear,
        TransferFunction::Gamma22,
        TransferFunction::Gamma28,
        TransferFunction::CompoundPower24,
        TransferFunction::St2084Pq,
    ] {
        if fits(tf) {
            return Some(FittedCurve::Function(tf));
        }
    }
    let middle = samples[CURVE_INTERVALS / 2];
    if middle > 0.0 && middle < 1.0 {
        let eexp = (middle.ln() / 0.5_f64.ln() * 10_000.0).round();
        if (10_000.0..=100_000.0).contains(&eexp) {
            // Same value as transfer_function_from_power(eexp).
            let tf = TransferFunction::Power(eexp as u32 as f32 / 10_000.0);
            if fits(tf) {
                return Some(FittedCurve::Function(tf));
            }
        }
    }
    let black = samples[0];
    if black > 0.0 && black <= MAX_BT1886_BLACK && fits_curve(FittedCurve::Bt1886 { black }) {
        return Some(FittedCurve::Bt1886 { black });
    }
    None
}

/// Whether `curve` is within `CURVE_TOLERANCE` of an already fitted curve.
/// Calibrated profiles have slightly different curves per channel.
fn curve_matches(curve: &ToneReprCurve, fitted: FittedCurve) -> bool {
    sample_curve(curve)
        .is_some_and(|samples| max_error(&samples, |x| expected(fitted, x)) <= CURVE_TOLERANCE)
}

/// The linear value a fitted curve gives for `x`.
fn expected(fitted: FittedCurve, x: f64) -> f64 {
    match fitted {
        FittedCurve::Function(tf) => tf.decode(x),
        FittedCurve::Bt1886 { black } => {
            let tf = TransferFunction::Bt1886 { lb_over_lw: black as f32 };
            black + (1.0 - black) * tf.decode(x)
        }
    }
}

fn sample_curve(curve: &ToneReprCurve) -> Option<Vec<f64>> {
    (0..=CURVE_INTERVALS)
        .map(|index| {
            let x = index as f64 / CURVE_INTERVALS as f64;
            evaluate(curve, x).filter(|y| y.is_finite())
        })
        .collect()
}

fn max_error(samples: &[f64], expected: impl Fn(f64) -> f64) -> f64 {
    samples
        .iter()
        .enumerate()
        .map(|(index, y)| (y - expected(index as f64 / CURVE_INTERVALS as f64)).abs())
        .fold(0.0, f64::max)
}

/// One tone curve value. `curveType` and `parametricCurveType` of ICC.1:2022.
/// moxcms keeps a parametric curve's parameters `g, a, b, c, d, e, f` in that
/// order; the count (1, 3, 4, 5, or 7) gives the function type.
fn evaluate(curve: &ToneReprCurve, x: f64) -> Option<f64> {
    match curve {
        ToneReprCurve::Lut(table) => match table.len() {
            0 => Some(x),
            1 => Some(x.powf(f64::from(table[0]) / 256.0)),
            len => {
                let position = x * (len - 1) as f64;
                let index = (position.floor() as usize).min(len - 2);
                let fraction = position - index as f64;
                let low = f64::from(table[index]);
                let high = f64::from(table[index + 1]);
                Some((low + (high - low) * fraction) / 65535.0)
            }
        },
        ToneReprCurve::Parametric(params) => {
            let p: Vec<f64> = params.iter().map(|&value| f64::from(value)).collect();
            let power = |g: f64, a: f64, b: f64| (a * x + b).max(0.0).powf(g);
            match p.len() {
                1 => Some(x.powf(p[0])),
                3 => {
                    let (g, a, b) = (p[0], p[1], p[2]);
                    if a == 0.0 {
                        return None;
                    }
                    Some(if x >= -b / a { power(g, a, b) } else { 0.0 })
                }
                4 => {
                    let (g, a, b, c) = (p[0], p[1], p[2], p[3]);
                    if a == 0.0 {
                        return None;
                    }
                    Some(if x >= -b / a { power(g, a, b) + c } else { c })
                }
                5 => {
                    let (g, a, b, c, d) = (p[0], p[1], p[2], p[3], p[4]);
                    Some(if x >= d { power(g, a, b) } else { c * x })
                }
                7 => {
                    let (g, a, b, c, d, e, f) = (p[0], p[1], p[2], p[3], p[4], p[5], p[6]);
                    Some(if x >= d { power(g, a, b) + e } else { c * x + f })
                }
                _ => None,
            }
        }
    }
}

/// Small ICC profiles built in memory, for tests.
#[cfg(test)]
pub(crate) mod test_profiles {
    /// One tone curve tag.
    #[derive(Clone)]
    pub(crate) enum Curve {
        /// `curv` with no entries.
        Identity,
        /// `curv` with one u8Fixed8 gamma entry.
        Gamma(f64),
        /// `curv` with a table of u16 entries.
        Table(Vec<u16>),
        /// `para` with a function type and its parameters.
        Parametric(u16, Vec<f64>),
    }

    pub(crate) struct IccBuilder {
        /// Header version field, for example `0x0430_0000`.
        pub(crate) version: u32,
        pub(crate) class: [u8; 4],
        pub(crate) color_space: [u8; 4],
        pub(crate) red: [f64; 3],
        pub(crate) green: [f64; 3],
        pub(crate) blue: [f64; 3],
        pub(crate) white: Option<[f64; 3]>,
        pub(crate) chad: Option<[[f64; 3]; 3]>,
        pub(crate) curve: Curve,
        /// Replaces `curve` for the blue channel only.
        pub(crate) blue_curve: Option<Curve>,
        /// One more raw tag: signature and body.
        pub(crate) extra_tag: Option<([u8; 4], Vec<u8>)>,
    }

    fn s15(value: f64) -> [u8; 4] {
        ((value * 65536.0).round() as i32).to_be_bytes()
    }

    fn xyz_tag(value: [f64; 3]) -> Vec<u8> {
        let mut tag = b"XYZ \0\0\0\0".to_vec();
        for component in value {
            tag.extend_from_slice(&s15(component));
        }
        tag
    }

    fn curve_tag(curve: &Curve) -> Vec<u8> {
        let mut tag = Vec::new();
        match curve {
            Curve::Identity => {
                tag.extend_from_slice(b"curv\0\0\0\0");
                tag.extend_from_slice(&0u32.to_be_bytes());
            }
            Curve::Gamma(gamma) => {
                tag.extend_from_slice(b"curv\0\0\0\0");
                tag.extend_from_slice(&1u32.to_be_bytes());
                tag.extend_from_slice(&((gamma * 256.0).round() as u16).to_be_bytes());
            }
            Curve::Table(values) => {
                tag.extend_from_slice(b"curv\0\0\0\0");
                tag.extend_from_slice(&(values.len() as u32).to_be_bytes());
                for value in values {
                    tag.extend_from_slice(&value.to_be_bytes());
                }
            }
            Curve::Parametric(kind, params) => {
                tag.extend_from_slice(b"para\0\0\0\0");
                tag.extend_from_slice(&kind.to_be_bytes());
                tag.extend_from_slice(&[0, 0]);
                for param in params {
                    tag.extend_from_slice(&s15(*param));
                }
            }
        }
        while tag.len() % 4 != 0 {
            tag.push(0);
        }
        tag
    }

    impl IccBuilder {
        /// ICC v4.3 sRGB display profile: D50-adapted colorants, `chad`, the
        /// IEC 61966-2-1 curve as `para` type 3. Colorants and `chad` are
        /// the sRGB primaries Bradford-adapted from D65 to D50.
        pub(crate) fn srgb_v4() -> Self {
            Self {
                version: 0x0430_0000,
                class: *b"mntr",
                color_space: *b"RGB ",
                red: [0.436041, 0.222485, 0.013920],
                green: [0.385113, 0.716905, 0.097067],
                blue: [0.143046, 0.060610, 0.713913],
                white: Some([0.9642, 1.0, 0.8249]),
                chad: Some([
                    [1.047886, 0.022919, -0.050216],
                    [0.029582, 0.990484, -0.017079],
                    [-0.009252, 0.015073, 0.751678],
                ]),
                curve: Curve::Parametric(
                    3,
                    vec![2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.04045],
                ),
                blue_curve: None,
                extra_tag: None,
            }
        }

        /// ICC v2.1 sRGB display profile: same colorants, no `chad`, the real
        /// (D65) white in `wtpt`, the curve as a 1024-entry table.
        pub(crate) fn srgb_v2() -> Self {
            let table = (0..1024)
                .map(|index| {
                    let x = index as f64 / 1023.0;
                    let y = if x <= 0.04045 { x / 12.92 } else { ((x + 0.055) / 1.055).powf(2.4) };
                    (y * 65535.0).round() as u16
                })
                .collect();
            Self {
                version: 0x0210_0000,
                white: Some([0.9505, 1.0, 1.089]),
                chad: None,
                curve: Curve::Table(table),
                ..Self::srgb_v4()
            }
        }

        pub(crate) fn build(&self) -> Vec<u8> {
            let blue_curve = self.blue_curve.as_ref().unwrap_or(&self.curve);
            let mut tags: Vec<([u8; 4], Vec<u8>)> = vec![
                (*b"rXYZ", xyz_tag(self.red)),
                (*b"gXYZ", xyz_tag(self.green)),
                (*b"bXYZ", xyz_tag(self.blue)),
                (*b"rTRC", curve_tag(&self.curve)),
                (*b"gTRC", curve_tag(&self.curve)),
                (*b"bTRC", curve_tag(blue_curve)),
            ];
            if let Some(white) = self.white {
                tags.push((*b"wtpt", xyz_tag(white)));
            }
            if let Some(chad) = self.chad {
                let mut tag = b"sf32\0\0\0\0".to_vec();
                for value in chad.into_iter().flatten() {
                    tag.extend_from_slice(&s15(value));
                }
                tags.push((*b"chad", tag));
            }
            if let Some(extra) = &self.extra_tag {
                tags.push(extra.clone());
            }
            let mut out = vec![0u8; 128];
            out[8..12].copy_from_slice(&self.version.to_be_bytes());
            out[12..16].copy_from_slice(&self.class);
            out[16..20].copy_from_slice(&self.color_space);
            out[20..24].copy_from_slice(b"XYZ ");
            out[36..40].copy_from_slice(b"acsp");
            out[68..72].copy_from_slice(&s15(0.9642));
            out[72..76].copy_from_slice(&s15(1.0));
            out[76..80].copy_from_slice(&s15(0.8249));
            out.extend_from_slice(&(tags.len() as u32).to_be_bytes());
            let mut offset = 128 + 4 + 12 * tags.len();
            let mut data: Vec<u8> = Vec::new();
            for (signature, body) in &tags {
                out.extend_from_slice(signature);
                out.extend_from_slice(&(offset as u32).to_be_bytes());
                out.extend_from_slice(&(body.len() as u32).to_be_bytes());
                offset += body.len();
                data.extend_from_slice(body);
            }
            out.extend_from_slice(&data);
            let size = out.len() as u32;
            out[0..4].copy_from_slice(&size.to_be_bytes());
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::{
            fit_icc,
            test_profiles::{Curve, IccBuilder},
        },
        crate::color::{Luminances, NamedPrimaries, Primaries, TransferFunction},
    };

    fn with_curve(curve: Curve) -> IccBuilder {
        IccBuilder { curve, ..IccBuilder::srgb_v4() }
    }

    fn tf_of(builder: IccBuilder) -> TransferFunction {
        fit_icc(&builder.build()).unwrap().tf
    }

    #[test]
    fn srgb_v4_profile_is_named_srgb_with_the_srgb_curve() {
        let params = fit_icc(&IccBuilder::srgb_v4().build()).unwrap();
        assert_eq!(params.named_primaries, Some(NamedPrimaries::Srgb));
        assert_eq!(params.primaries, Primaries::SRGB);
        assert_eq!(params.target_primaries, Primaries::SRGB);
        assert_eq!(params.tf, TransferFunction::CompoundPower24);
        assert_eq!(params.luminances, Luminances::SRGB);
        assert_eq!(params.target_luminances, (Luminances::SRGB.min, Luminances::SRGB.max));
        assert_eq!(params.max_cll, None);
        assert_eq!(params.max_fall, None);
    }

    #[test]
    fn srgb_v2_profile_adapts_back_from_its_media_white() {
        let params = fit_icc(&IccBuilder::srgb_v2().build()).unwrap();
        assert_eq!(params.named_primaries, Some(NamedPrimaries::Srgb));
        assert_eq!(params.tf, TransferFunction::CompoundPower24);
    }

    #[test]
    fn a_profile_without_adaptation_keeps_its_d50_white() {
        let builder = IccBuilder { chad: None, ..IccBuilder::srgb_v4() };
        let params = fit_icc(&builder.build()).unwrap();
        assert_eq!(params.named_primaries, None);
        assert!((params.primaries.w.0 - 0.3457).abs() < 0.0005, "{:?}", params.primaries.w);
        assert!((params.primaries.w.1 - 0.3585).abs() < 0.0005, "{:?}", params.primaries.w);
        // Chromaticities are rounded to the protocol unit.
        let micro = params.primaries.r.0 * 1_000_000.0;
        assert!((micro - micro.round()).abs() < 1e-6);
    }

    #[test]
    fn display_p3_colorants_snap_to_display_p3() {
        // Display P3 colorants adapted to D50 with Bradford.
        let builder = IccBuilder {
            red: [0.515119, 0.241189, -0.001050],
            green: [0.291978, 0.692244, 0.041879],
            blue: [0.157103, 0.066567, 0.784071],
            ..IccBuilder::srgb_v4()
        };
        let params = fit_icc(&builder.build()).unwrap();
        assert_eq!(params.named_primaries, Some(NamedPrimaries::DisplayP3));
        assert_eq!(params.primaries, Primaries::DISPLAY_P3);
    }

    #[test]
    fn power_curves_map_to_named_or_power_functions() {
        assert_eq!(tf_of(with_curve(Curve::Identity)), TransferFunction::ExtLinear);
        assert_eq!(tf_of(with_curve(Curve::Gamma(1.0))), TransferFunction::ExtLinear);
        // u8Fixed8 2.2 is 563/256 = 2.19921875, the Adobe RGB exponent.
        assert_eq!(tf_of(with_curve(Curve::Gamma(2.2))), TransferFunction::Gamma22);
        assert_eq!(tf_of(with_curve(Curve::Parametric(0, vec![2.8]))), TransferFunction::Gamma28);
        assert_eq!(
            tf_of(with_curve(Curve::Parametric(0, vec![2.4]))),
            TransferFunction::Power(2.4)
        );
        assert_eq!(
            tf_of(with_curve(Curve::Parametric(0, vec![1.8]))),
            TransferFunction::Power(1.8)
        );
        // u8Fixed8 1.8 is 461/256 = 1.80078125, rounded to the 1e-4 protocol unit.
        assert_eq!(tf_of(with_curve(Curve::Gamma(1.8))), TransferFunction::Power(1.8008));
        let table = (0..256).map(|i| ((i as f64 / 255.0).powf(2.8) * 65535.0).round() as u16);
        assert_eq!(tf_of(with_curve(Curve::Table(table.collect()))), TransferFunction::Gamma28);
    }

    #[test]
    fn a_pq_table_is_st2084_with_pq_luminances() {
        let table = (0..1024)
            .map(|i| {
                let y = TransferFunction::St2084Pq.decode(i as f64 / 1023.0);
                (y * 65535.0).round() as u16
            })
            .collect();
        let params = fit_icc(&with_curve(Curve::Table(table)).build()).unwrap();
        assert_eq!(params.tf, TransferFunction::St2084Pq);
        assert_eq!(params.luminances, Luminances::ST2084_PQ);
        assert_eq!(params.target_luminances, (0.0, 10_000.0));
    }

    #[test]
    fn the_moxcms_bt2020_pq_profile_is_bt2020_pq() {
        let bytes = moxcms::ColorProfile::new_bt2020_pq().encode().unwrap();
        let params = fit_icc(&bytes).unwrap();
        assert_eq!(params.named_primaries, Some(NamedPrimaries::Bt2020));
        assert_eq!(params.tf, TransferFunction::St2084Pq);
    }

    #[test]
    fn a_type_one_curve_with_raised_black_is_bt1886() {
        let black: f64 = 0.001;
        let b = black.powf(1.0 / 2.4);
        let params =
            fit_icc(&with_curve(Curve::Parametric(1, vec![2.4, 1.0 - b, b])).build()).unwrap();
        let TransferFunction::Bt1886 { lb_over_lw } = params.tf else {
            panic!("expected BT.1886, got {:?}", params.tf);
        };
        assert!((f64::from(lb_over_lw) - black).abs() < 1e-4);
        assert!((params.luminances.min - black * 100.0).abs() < 0.01);
        assert_eq!(params.luminances.max, 100.0);
        assert_eq!(params.luminances.white, 100.0);
    }

    #[test]
    fn unsupported_curves_fail() {
        // BT.709 camera curve (para type 3).
        let bt709 =
            Curve::Parametric(3, vec![1.0 / 0.45, 1.0 / 1.099, 0.099 / 1.099, 1.0 / 4.5, 0.081]);
        assert!(fit_icc(&with_curve(bt709).build()).is_err());
        // HLG has no tema transfer function (BT.2100 inverse OETF, scene light).
        let hlg = (0..1024)
            .map(|i| {
                let e = i as f64 / 1023.0;
                let (a, b, c) = (0.17883277, 1.0 - 4.0 * 0.17883277, 0.5599107295);
                let y = if e <= 0.5 { e * e / 3.0 } else { (((e - c) / a).exp() + b) / 12.0 };
                (y * 65535.0).round() as u16
            })
            .collect();
        assert!(fit_icc(&with_curve(Curve::Table(hlg)).build()).is_err());
        // A curve that is not monotonic.
        let table = vec![0, 65535, 0, 65535];
        assert!(fit_icc(&with_curve(Curve::Table(table)).build()).is_err());
    }

    #[test]
    fn a_version_2_profile_with_a_d50_white_snaps_to_d65_named_primaries() {
        // HP and Microsoft sRGB style: D50-adapted colorants, wtpt D50, no chad.
        let builder = IccBuilder { white: Some([0.9642, 1.0, 0.8249]), ..IccBuilder::srgb_v2() };
        let params = fit_icc(&builder.build()).unwrap();
        assert_eq!(params.named_primaries, Some(NamedPrimaries::Srgb));
        assert_eq!(params.primaries, Primaries::SRGB);
        assert_eq!(params.tf, TransferFunction::CompoundPower24);
    }

    #[test]
    fn a_version_2_color_space_profile_adapts_back_from_its_media_white() {
        let builder = IccBuilder { class: *b"spac", ..IccBuilder::srgb_v2() };
        let params = fit_icc(&builder.build()).unwrap();
        assert_eq!(params.named_primaries, Some(NamedPrimaries::Srgb));
    }

    #[test]
    fn slightly_different_channel_curves_share_the_red_fit() {
        // Blue is gamma 2.21: within the tolerance of red's gamma 2.2.
        let builder = IccBuilder {
            curve: Curve::Parametric(0, vec![2.2]),
            blue_curve: Some(Curve::Parametric(0, vec![2.21])),
            ..IccBuilder::srgb_v4()
        };
        assert_eq!(fit_icc(&builder.build()).unwrap().tf, TransferFunction::Gamma22);
    }

    #[test]
    fn colord_srgb_profile_fits_when_installed() {
        let Ok(bytes) = std::fs::read("/usr/share/color/icc/colord/sRGB.icc") else {
            return;
        };
        let params = fit_icc(&bytes).unwrap();
        assert_eq!(params.named_primaries, Some(NamedPrimaries::Srgb));
        assert_eq!(params.tf, TransferFunction::CompoundPower24);
    }

    #[test]
    fn profiles_above_4_mib_are_not_parsed() {
        let mut bytes = IccBuilder::srgb_v4().build();
        bytes.resize(4 * 1024 * 1024 + 1, 0);
        assert!(fit_icc(&bytes).unwrap_err().contains("4 MiB"));
    }

    #[test]
    fn different_channel_curves_fail() {
        let builder = IccBuilder { blue_curve: Some(Curve::Identity), ..IccBuilder::srgb_v4() };
        assert!(fit_icc(&builder.build()).unwrap_err().contains("differ"));
    }

    #[test]
    fn header_checks_fail_with_unsupported() {
        for version in [0x0300_0000, 0x0500_0000] {
            let builder = IccBuilder { version, ..IccBuilder::srgb_v4() };
            assert!(fit_icc(&builder.build()).is_err(), "version {version:#x}");
        }
        let printer = IccBuilder { class: *b"prtr", ..IccBuilder::srgb_v4() };
        assert!(fit_icc(&printer.build()).unwrap_err().contains("class"));
        let color_space = IccBuilder { class: *b"spac", ..IccBuilder::srgb_v4() };
        assert!(fit_icc(&color_space.build()).is_ok());
        let cmy = IccBuilder { color_space: *b"CMY ", ..IccBuilder::srgb_v4() };
        assert!(fit_icc(&cmy.build()).is_err());
        assert!(fit_icc(b"not an icc profile").is_err());
        assert!(fit_icc(&[0u8; 200]).is_err());
    }

    #[test]
    fn missing_colorants_or_curves_fail() {
        let no_red = IccBuilder { red: [0.0; 3], ..IccBuilder::srgb_v4() };
        assert!(fit_icc(&no_red.build()).is_err());
        let mut bytes = IccBuilder::srgb_v4().build();
        // Rename the rTRC tag so the profile has no red curve.
        let position = bytes
            .windows(4)
            .position(|window| window == b"rTRC")
            .unwrap();
        bytes[position..position + 4].copy_from_slice(b"zzzz");
        assert!(fit_icc(&bytes).unwrap_err().contains("tone curves"));
    }

    #[test]
    fn a_lookup_table_profile_fails() {
        let lut = [&b"mft2\0\0\0\0"[..], &[3, 3, 2, 0], &[0u8; 36], &[0, 2, 0, 2]].concat();
        let mut table = Vec::new();
        // 3 input curves of 2 entries, a 2x2x2 grid of 3 outputs, 3 output curves.
        for _ in 0..3 {
            table.extend_from_slice(&[0u8, 0, 255, 255]);
        }
        table.extend_from_slice(&[0u8; 2 * 3 * 8]);
        for _ in 0..3 {
            table.extend_from_slice(&[0u8, 0, 255, 255]);
        }
        let builder = IccBuilder {
            extra_tag: Some((*b"A2B0", [lut, table].concat())),
            ..IccBuilder::srgb_v4()
        };
        assert!(fit_icc(&builder.build()).unwrap_err().contains("lookup"));
    }
}
