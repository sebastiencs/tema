use crate::state::ColorTransformMatrix;

pub const MIN_TEMPERATURE_KELVIN: u32 = 1_000;
pub const MAX_TEMPERATURE_KELVIN: u32 = 10_000;
pub const NEUTRAL_TEMPERATURE_KELVIN: u32 = 6_500;
pub const DEFAULT_NIGHT_TEMPERATURE_KELVIN: u32 = 3_500;
pub const MIN_BRIGHTNESS_PER_MILLE: u16 = 100;
pub const MAX_BRIGHTNESS_PER_MILLE: u16 = 1_000;
/// Default brightness used by `{ action = "dim" }` when `brightness` is omitted.
pub const DEFAULT_DIM_BRIGHTNESS: NightBrightness = NightBrightness(300); // 0.3

/// Night brightness scale in `0.1..=1.0`, stored as per-mille `100..=1000`
/// so `RuntimeConfig` preserves `Eq`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NightBrightness(u16);

impl Default for NightBrightness {
    fn default() -> Self {
        Self(MAX_BRIGHTNESS_PER_MILLE)
    }
}

impl NightBrightness {
    pub fn from_f32(value: f32) -> Result<Self, String> {
        if !value.is_finite() || !(0.1..=1.0).contains(&value) {
            return Err(format!("night_brightness must be between 0.1 and 1.0, got {value}"));
        }
        let per_mille = (f64::from(value) * 1000.0).round() as u16;
        Ok(Self(per_mille.clamp(MIN_BRIGHTNESS_PER_MILLE, MAX_BRIGHTNESS_PER_MILLE)))
    }

    pub const fn as_per_mille(self) -> u16 {
        self.0
    }

    pub fn as_f32(self) -> f32 {
        f32::from(self.0) / 1000.0
    }

    pub fn as_f64(self) -> f64 {
        f64::from(self.0) / 1000.0
    }
}

pub fn validate_temperature(temperature: u32) -> Result<u32, String> {
    if !(MIN_TEMPERATURE_KELVIN..=MAX_TEMPERATURE_KELVIN).contains(&temperature) {
        return Err(format!(
            "temperature must be between {MIN_TEMPERATURE_KELVIN} and {MAX_TEMPERATURE_KELVIN}, got {temperature}"
        ));
    }
    Ok(temperature)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NightLightConfig {
    pub enabled: bool,
    pub temperature: u32,
    pub night_brightness: NightBrightness,
}

impl Default for NightLightConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            temperature: DEFAULT_NIGHT_TEMPERATURE_KELVIN,
            night_brightness: NightBrightness::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NightLightState {
    pub enabled: bool,
    pub temperature: u32,
    pub brightness: NightBrightness,
}

impl Default for NightLightState {
    fn default() -> Self {
        Self::from_config(NightLightConfig::default())
    }
}

impl NightLightState {
    pub const fn from_config(config: NightLightConfig) -> Self {
        Self {
            enabled: config.enabled,
            temperature: config.temperature,
            brightness: config.night_brightness,
        }
    }

    fn is_noop(self) -> bool {
        !self.enabled
            || (self.temperature == NEUTRAL_TEMPERATURE_KELVIN
                && self.brightness.as_per_mille() == MAX_BRIGHTNESS_PER_MILLE)
    }

    /// Diagonal 3×3 linear-light matrix for the shader fallback (`ColorTransform`),
    /// which decodes sRGB → linear before multiplying and re-encodes linear → sRGB.
    pub fn linear_matrix(self) -> Option<[[f64; 3]; 3]> {
        self.effective_linear_matrix(None)
    }

    /// Effective linear-space 3x3 matrix for shader fallback combining Night Light (if enabled)
    /// with an optional display dim multiplier (`dim_brightness`). Returns `None` when identity.
    pub fn effective_linear_matrix(
        self,
        dim_brightness: Option<NightBrightness>,
    ) -> Option<[[f64; 3]; 3]> {
        if self.is_noop()
            && dim_brightness.is_none_or(|d| d.as_per_mille() == MAX_BRIGHTNESS_PER_MILLE)
        {
            return None;
        }
        let [mut r, mut g, mut b] = if self.enabled {
            let rgb = kelvin_to_linear_rgb(self.temperature);
            let scale = srgb_to_linear(self.brightness.as_f64());
            [rgb[0] * scale, rgb[1] * scale, rgb[2] * scale]
        } else {
            [1.0, 1.0, 1.0]
        };
        if let Some(dim) = dim_brightness {
            let dim_scale = srgb_to_linear(dim.as_f64());
            r *= dim_scale;
            g *= dim_scale;
            b *= dim_scale;
        }
        Some([[r, 0.0, 0.0], [0.0, g, 0.0], [0.0, 0.0, b]])
    }

    /// Diagonal 3×3 matrix for DRM hardware `CTM`.
    ///
    /// `tema` leaves `DEGAMMA_LUT = 0` and `GAMMA_LUT = 0` (bypass), so the scanout pixels
    /// entering the CRTC `CTM` block are sRGB-encoded. Using sRGB multipliers avoids
    /// double-applying gamma and matches `redshift` / `hyprsunset` as well as the linear
    /// shader fallback.
    pub fn ctm(self) -> Option<ColorTransformMatrix> {
        self.effective_ctm(None)
    }

    /// Effective sRGB-space CTM combining Night Light (if enabled) with an optional
    /// display dim multiplier (`dim_brightness`). Returns `None` when both are identity.
    pub fn effective_ctm(
        self,
        dim_brightness: Option<NightBrightness>,
    ) -> Option<ColorTransformMatrix> {
        if self.is_noop()
            && dim_brightness.is_none_or(|d| d.as_per_mille() == MAX_BRIGHTNESS_PER_MILLE)
        {
            return None;
        }
        let [mut r, mut g, mut b] = if self.enabled {
            let rgb = kelvin_to_srgb(self.temperature);
            let scale = self.brightness.as_f64();
            [rgb[0] * scale, rgb[1] * scale, rgb[2] * scale]
        } else {
            [1.0, 1.0, 1.0]
        };
        if let Some(dim) = dim_brightness {
            let dim_scale = dim.as_f64();
            r *= dim_scale;
            g *= dim_scale;
            b *= dim_scale;
        }
        Some(ColorTransformMatrix {
            values: [r as f32, 0.0, 0.0, 0.0, g as f32, 0.0, 0.0, 0.0, b as f32],
        })
    }
}

fn srgb_to_linear(c: f64) -> f64 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

pub fn kelvin_to_srgb(kelvin: u32) -> [f64; 3] {
    let kelvin = kelvin.clamp(MIN_TEMPERATURE_KELVIN, MAX_TEMPERATURE_KELVIN);
    if kelvin == NEUTRAL_TEMPERATURE_KELVIN {
        return [1.0, 1.0, 1.0];
    }

    let temp = f64::from(kelvin) / 100.0;
    let r = if temp <= 66.0 {
        1.0
    } else {
        ((329.698727446 * (temp - 60.0).powf(-0.1332047592)) / 255.0).clamp(0.0, 1.0)
    };
    let g = if temp <= 66.0 {
        ((99.4708025861 * temp.ln() - 161.1195681661) / 255.0).clamp(0.0, 1.0)
    } else {
        ((288.1221695283 * (temp - 60.0).powf(-0.0755148492)) / 255.0).clamp(0.0, 1.0)
    };
    let b = if temp >= 66.0 {
        1.0
    } else if temp <= 19.0 {
        0.0
    } else {
        ((138.5177312231 * (temp - 10.0).ln() - 305.0447927307) / 255.0).clamp(0.0, 1.0)
    };

    let peak = r.max(g).max(b);
    if peak > 0.0 {
        [r / peak, g / peak, b / peak]
    } else {
        [r, g, b]
    }
}

pub fn kelvin_to_linear_rgb(kelvin: u32) -> [f64; 3] {
    let [r, g, b] = kelvin_to_srgb(kelvin);
    let r_lin = srgb_to_linear(r);
    let g_lin = srgb_to_linear(g);
    let b_lin = srgb_to_linear(b);
    let peak = r_lin.max(g_lin).max(b_lin);
    if peak > 0.0 {
        [r_lin / peak, g_lin / peak, b_lin / peak]
    } else {
        [r_lin, g_lin, b_lin]
    }
}

pub fn compose_ctm(
    external: Option<ColorTransformMatrix>,
    night_light: Option<ColorTransformMatrix>,
) -> Option<ColorTransformMatrix> {
    match (external, night_light) {
        (None, None) => None,
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (Some(ext), Some(nl)) => {
            let mut values = [0.0f32; 9];
            for row in 0..3 {
                for col in 0..3 {
                    values[row * 3 + col] = nl.values[row * 3] * ext.values[col]
                        + nl.values[row * 3 + 1] * ext.values[3 + col]
                        + nl.values[row * 3 + 2] * ext.values[6 + col];
                }
            }
            Some(ColorTransformMatrix { values })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kelvin_6500_is_identity_and_warmer_reduces_blue_more_than_green() {
        assert_eq!(kelvin_to_linear_rgb(6500), [1.0, 1.0, 1.0]);

        let warm = kelvin_to_linear_rgb(3500);
        assert!((warm[0] - 1.0).abs() < 1e-12);
        assert!(warm[0] > warm[1]);
        assert!(warm[1] > warm[2]);
        assert!(warm[2] > 0.0);

        let candle = kelvin_to_linear_rgb(1900);
        assert_eq!(candle[2], 0.0);
    }

    #[test]
    fn night_light_state_matrix_respects_enabled_and_brightness() {
        let disabled = NightLightState {
            enabled: false,
            temperature: 3500,
            brightness: NightBrightness::from_f32(0.8).unwrap(),
        };
        assert_eq!(disabled.linear_matrix(), None);
        assert_eq!(disabled.ctm(), None);

        let neutral_full = NightLightState {
            enabled: true,
            temperature: 6500,
            brightness: NightBrightness::default(),
        };
        assert_eq!(neutral_full.linear_matrix(), None);
        assert_eq!(neutral_full.ctm(), None);

        let neutral_dim = NightLightState {
            enabled: true,
            temperature: 6500,
            brightness: NightBrightness::from_f32(0.5).unwrap(),
        };
        let half_lin = srgb_to_linear(0.5);
        assert_eq!(
            neutral_dim.linear_matrix(),
            Some([[half_lin, 0.0, 0.0], [0.0, half_lin, 0.0], [0.0, 0.0, half_lin]])
        );
        assert_eq!(
            neutral_dim.ctm(),
            Some(ColorTransformMatrix { values: [0.5, 0.0, 0.0, 0.0, 0.5, 0.0, 0.0, 0.0, 0.5] })
        );

        let warm_dim = NightLightState {
            enabled: true,
            temperature: 3500,
            brightness: NightBrightness::from_f32(0.8).unwrap(),
        };
        let rgb_lin = kelvin_to_linear_rgb(3500);
        let scale_lin = srgb_to_linear(0.8);
        let matrix = warm_dim.linear_matrix().unwrap();
        assert!((matrix[0][0] - rgb_lin[0] * scale_lin).abs() < 1e-12);
        assert!((matrix[1][1] - rgb_lin[1] * scale_lin).abs() < 1e-12);
        assert!((matrix[2][2] - rgb_lin[2] * scale_lin).abs() < 1e-12);
        assert_eq!(matrix[0][1], 0.0);
        assert_eq!(matrix[0][2], 0.0);
        assert_eq!(matrix[1][0], 0.0);
        assert_eq!(matrix[1][2], 0.0);
        assert_eq!(matrix[2][0], 0.0);
        assert_eq!(matrix[2][1], 0.0);

        let rgb_srgb = kelvin_to_srgb(3500);
        let ctm = warm_dim.ctm().unwrap();
        assert!((ctm.values[0] - (rgb_srgb[0] * 0.8) as f32).abs() < 1e-6);
        assert!((ctm.values[4] - (rgb_srgb[1] * 0.8) as f32).abs() < 1e-6);
        assert!((ctm.values[8] - (rgb_srgb[2] * 0.8) as f32).abs() < 1e-6);
        // CTM uses sRGB multipliers directly (no double-gamma with DEGAMMA_LUT=0).
        assert!(ctm.values[4] as f64 > matrix[1][1]);
        assert!(ctm.values[8] as f64 > matrix[2][2]);
    }

    #[test]
    fn compose_ctm_multiplies_night_light_over_external() {
        let ext = ColorTransformMatrix { values: [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0] };
        let nl = ColorTransformMatrix { values: [0.5, 0.0, 0.0, 0.0, 0.25, 0.0, 0.0, 0.0, 0.125] };

        assert_eq!(compose_ctm(None, None), None);
        assert_eq!(compose_ctm(Some(ext), None), Some(ext));
        assert_eq!(compose_ctm(None, Some(nl)), Some(nl));
        assert_eq!(compose_ctm(Some(ext), Some(ColorTransformMatrix::identity())), Some(ext));
        assert_eq!(compose_ctm(Some(ColorTransformMatrix::identity()), Some(nl)), Some(nl));

        let mixed_nl =
            ColorTransformMatrix { values: [1.0, 0.5, 0.0, 0.0, 2.0, 1.0, 0.25, 0.0, 1.0] };
        let composed = compose_ctm(Some(ext), Some(mixed_nl)).unwrap();
        assert_eq!(composed.values, [3.0, 4.5, 6.0, 15.0, 18.0, 21.0, 7.25, 8.5, 9.75,]);
    }

    #[test]
    fn validation_rejects_out_of_range_temperature_and_brightness() {
        assert!(validate_temperature(999).is_err());
        assert!(validate_temperature(10001).is_err());
        assert_eq!(validate_temperature(1000), Ok(1000));
        assert_eq!(validate_temperature(10000), Ok(10000));

        assert!(NightBrightness::from_f32(0.05).is_err());
        assert!(NightBrightness::from_f32(1.1).is_err());
        assert!(NightBrightness::from_f32(f32::NAN).is_err());
        assert_eq!(NightBrightness::from_f32(0.1).unwrap().as_per_mille(), 100);
        assert_eq!(NightBrightness::from_f32(1.0).unwrap().as_per_mille(), 1000);
    }

    #[test]
    fn effective_ctm_and_linear_matrix_apply_dim_with_and_without_night_light() {
        let disabled = NightLightState::default();
        let full = NightBrightness::from_f32(1.0).unwrap();
        assert_eq!(disabled.effective_ctm(Some(full)), None);
        assert_eq!(disabled.effective_linear_matrix(Some(full)), None);

        let dim_03 = DEFAULT_DIM_BRIGHTNESS;
        assert_eq!(
            disabled.effective_ctm(Some(dim_03)),
            Some(ColorTransformMatrix { values: [0.3, 0.0, 0.0, 0.0, 0.3, 0.0, 0.0, 0.0, 0.3] })
        );
        let lin_03 = srgb_to_linear(0.3);
        assert_eq!(
            disabled.effective_linear_matrix(Some(dim_03)),
            Some([[lin_03, 0.0, 0.0], [0.0, lin_03, 0.0], [0.0, 0.0, lin_03]])
        );

        let warm = NightLightState {
            enabled: true,
            temperature: 4000,
            brightness: NightBrightness::from_f32(0.8).unwrap(),
        };
        let dim_05 = NightBrightness::from_f32(0.5).unwrap();
        let rgb_srgb = kelvin_to_srgb(4000);
        let ctm = warm.effective_ctm(Some(dim_05)).unwrap();
        assert!((ctm.values[0] - (rgb_srgb[0] * 0.8 * 0.5) as f32).abs() < 1e-6);
        assert!((ctm.values[4] - (rgb_srgb[1] * 0.8 * 0.5) as f32).abs() < 1e-6);
        assert!((ctm.values[8] - (rgb_srgb[2] * 0.8 * 0.5) as f32).abs() < 1e-6);
        assert_eq!(ctm.values[1], 0.0);

        let rgb_lin = kelvin_to_linear_rgb(4000);
        let scale_lin = srgb_to_linear(0.8) * srgb_to_linear(0.5);
        let matrix = warm.effective_linear_matrix(Some(dim_05)).unwrap();
        assert!((matrix[0][0] - rgb_lin[0] * scale_lin).abs() < 1e-12);
        assert!((matrix[1][1] - rgb_lin[1] * scale_lin).abs() < 1e-12);
        assert!((matrix[2][2] - rgb_lin[2] * scale_lin).abs() < 1e-12);
        assert_eq!(matrix[0][1], 0.0);
    }
}
