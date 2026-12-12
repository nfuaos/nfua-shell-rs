//! Pure-Rust color-vision deficiency (CVD) simulation and LMS Daltonization.
//!
//! Uses the Hunt-Pointer-Estevez (HPE) D65-normalized sRGB <-> LMS transforms
//! and Viénot/Brettel dichromacy projections so NFUA OS apps and composited
//! surfaces can both preview and correct red-green (`Protanopia`,
//! `Deuteranopia`), blue-yellow (`Tritanopia`), and monochrome (`Grayscale`)
//! palettes at any strength (`0..=100`).

use std::sync::OnceLock;

/// Color-vision correction / simulation profile persisted in `a11y.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorVisionMode {
    #[default]
    Off,
    Protanopia,
    Deuteranopia,
    Tritanopia,
    Grayscale,
}

impl ColorVisionMode {
    pub const ALL: [Self; 5] = [
        Self::Off,
        Self::Protanopia,
        Self::Deuteranopia,
        Self::Tritanopia,
        Self::Grayscale,
    ];

    pub(crate) const fn to_u8(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Protanopia => 1,
            Self::Deuteranopia => 2,
            Self::Tritanopia => 3,
            Self::Grayscale => 4,
        }
    }

    pub(crate) const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Protanopia,
            2 => Self::Deuteranopia,
            3 => Self::Tritanopia,
            4 => Self::Grayscale,
            _ => Self::Off,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Protanopia => "protanopia",
            Self::Deuteranopia => "deuteranopia",
            Self::Tritanopia => "tritanopia",
            Self::Grayscale => "grayscale",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Protanopia => "Protanopia (Red-Weak)",
            Self::Deuteranopia => "Deuteranopia (Green-Weak)",
            Self::Tritanopia => "Tritanopia (Blue-Yellow)",
            Self::Grayscale => "Grayscale (Monochrome)",
        }
    }

    pub fn from_str_opt(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "disabled" => Some(Self::Off),
            "protanopia" | "protan" | "protanomaly" => Some(Self::Protanopia),
            "deuteranopia" | "deutan" | "deuteranomaly" => Some(Self::Deuteranopia),
            "tritanopia" | "tritan" | "tritanomaly" => Some(Self::Tritanopia),
            "grayscale" | "greyscale" | "achromatopsia" | "mono" => Some(Self::Grayscale),
            _ => None,
        }
    }
}

/// Recommended strength presets (`0..=100`) for color-vision correction sliders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorVisionStrengthPreset {
    Mild = 35,
    Moderate = 65,
    Strong = 100,
}

impl ColorVisionStrengthPreset {
    pub const fn percent(self) -> u8 {
        self as u8
    }
}

pub type Rgb = (u8, u8, u8);

static SRGB_TO_LIN_LUT: OnceLock<[f32; 256]> = OnceLock::new();
static LIN_TO_SRGB_LUT: OnceLock<[u8; 4096]> = OnceLock::new();

fn srgb_decode_exact(c: u8) -> f32 {
    let x = f32::from(c) / 255.0;
    if x <= 0.04045 {
        x / 12.92
    } else {
        ((x + 0.055) / 1.055).powf(2.4)
    }
}

fn srgb_encode_exact(lin: f32) -> u8 {
    let c = lin.clamp(0.0, 1.0);
    let s = if c <= 0.0031308 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0).round().clamp(0.0, 255.0) as u8
}

fn srgb_to_lin_lut() -> &'static [f32; 256] {
    SRGB_TO_LIN_LUT.get_or_init(|| {
        let mut table = [0.0f32; 256];
        for (i, slot) in table.iter_mut().enumerate() {
            *slot = srgb_decode_exact(i as u8);
        }
        table
    })
}

fn lin_to_srgb_lut() -> &'static [u8; 4096] {
    LIN_TO_SRGB_LUT.get_or_init(|| {
        let mut table = [0u8; 4096];
        for (i, slot) in table.iter_mut().enumerate() {
            *slot = srgb_encode_exact(i as f32 / 4095.0);
        }
        table
    })
}

#[inline(always)]
fn fast_encode(lin: f32, lut: &[u8; 4096]) -> u8 {
    let idx = (lin.clamp(0.0, 1.0) * 4095.0).round() as usize;
    lut[idx]
}

// HPE D65-normalized linear sRGB -> LMS (row sums = 1.0 so neutral grays stay exact).
#[inline(always)]
fn rgb_to_lms(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let l = 0.313_990_2 * r + 0.63951294 * g + 0.04649755 * b;
    let m = 0.15537241 * r + 0.75789446 * g + 0.08670142 * b;
    let s = 0.01775239 * r + 0.10944209 * g + 0.872_569_2 * b;
    (l, m, s)
}

// Inverse HPE D65-normalized LMS -> linear sRGB.
#[inline(always)]
fn lms_to_rgb(l: f32, m: f32, s: f32) -> (f32, f32, f32) {
    let r = 5.472_212 * l - 4.641_96 * m + 0.16963708 * s;
    let g = -1.125_241_9 * l + 2.293_171 * m - 0.167_895_2 * s;
    let b = 0.02980165 * l - 0.19318073 * m + 1.163_647_9 * s;
    (r, g, b)
}

#[inline(always)]
fn dichromat_sim_linear(r: f32, g: f32, b: f32, mode: ColorVisionMode) -> (f32, f32, f32) {
    match mode {
        ColorVisionMode::Off => (r, g, b),
        ColorVisionMode::Grayscale => {
            let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            (y, y, y)
        }
        ColorVisionMode::Protanopia => {
            let (_l, m, s) = rgb_to_lms(r, g, b);
            let l_sim = 1.051_183 * m - 0.05116099 * s;
            lms_to_rgb(l_sim, m, s)
        }
        ColorVisionMode::Deuteranopia => {
            let (l, _m, s) = rgb_to_lms(r, g, b);
            let m_sim = 0.951_309_2 * l + 0.048_669_9 * s;
            lms_to_rgb(l, m_sim, s)
        }
        ColorVisionMode::Tritanopia => {
            let (l, m, _s) = rgb_to_lms(r, g, b);
            let s_sim = -0.867_447_4 * l + 1.867_271 * m;
            lms_to_rgb(l, m, s_sim)
        }
    }
}

#[inline(always)]
fn daltonize_linear(
    r: f32,
    g: f32,
    b: f32,
    mode: ColorVisionMode,
    alpha: f32,
) -> (f32, f32, f32) {
    let (sr, sg, sb) = dichromat_sim_linear(r, g, b, mode);
    if mode == ColorVisionMode::Grayscale {
        let inv = 1.0 - alpha;
        return (
            (r * inv + sr * alpha).clamp(0.0, 1.0),
            (g * inv + sg * alpha).clamp(0.0, 1.0),
            (b * inv + sb * alpha).clamp(0.0, 1.0),
        );
    }

    let er = r - sr;
    let eg = g - sg;
    let eb = b - sb;

    // Shift lost chromatic error onto channels visible to the active cone deficiency.
    let (dr, dg, db) = match mode {
        ColorVisionMode::Protanopia => (0.0, 0.7 * er + eg, 0.7 * er + eb),
        ColorVisionMode::Deuteranopia => (er + 0.7 * eg, 0.0, 0.7 * eg + eb),
        ColorVisionMode::Tritanopia => (er + 0.7 * eb, eg + 0.7 * eb, 0.0),
        ColorVisionMode::Off | ColorVisionMode::Grayscale => (0.0, 0.0, 0.0),
    };

    (
        (r + alpha * dr).clamp(0.0, 1.0),
        (g + alpha * dg).clamp(0.0, 1.0),
        (b + alpha * db).clamp(0.0, 1.0),
    )
}

/// Simulate how `rgb` appears under `mode` at `strength_pct` (`0..=100`).
///
/// `Off` or `0%` returns `rgb` untouched.
pub fn simulate_rgb(rgb: Rgb, mode: ColorVisionMode, strength_pct: u8) -> Rgb {
    if mode == ColorVisionMode::Off || strength_pct == 0 {
        return rgb;
    }
    let alpha = f32::from(strength_pct.min(100)) / 100.0;
    let r = srgb_decode_exact(rgb.0);
    let g = srgb_decode_exact(rgb.1);
    let b = srgb_decode_exact(rgb.2);
    let (sr, sg, sb) = dichromat_sim_linear(r, g, b, mode);
    let inv = 1.0 - alpha;
    (
        srgb_encode_exact((r * inv + sr * alpha).clamp(0.0, 1.0)),
        srgb_encode_exact((g * inv + sg * alpha).clamp(0.0, 1.0)),
        srgb_encode_exact((b * inv + sb * alpha).clamp(0.0, 1.0)),
    )
}

/// Daltonize `rgb` by shifting lost LMS cone error onto visible color channels.
///
/// `Off` or `0%` is an exact identity transform. `Grayscale` at `100%` maps to
/// neutral luminance (`r == g == b`).
pub fn daltonize_rgb(rgb: Rgb, mode: ColorVisionMode, strength_pct: u8) -> Rgb {
    if mode == ColorVisionMode::Off || strength_pct == 0 {
        return rgb;
    }
    let alpha = f32::from(strength_pct.min(100)) / 100.0;
    let r = srgb_decode_exact(rgb.0);
    let g = srgb_decode_exact(rgb.1);
    let b = srgb_decode_exact(rgb.2);
    let (nr, ng, nb) = daltonize_linear(r, g, b, mode, alpha);
    (
        srgb_encode_exact(nr),
        srgb_encode_exact(ng),
        srgb_encode_exact(nb),
    )
}

/// Fast zero-allocation in-place Daltonization pass over an X11 `BGRA32` pixel buffer.
///
/// Instant no-op when `mode == ColorVisionMode::Off` or `strength_pct == 0`.
pub fn daltonize_bgra_inplace(bgra: &mut [u8], mode: ColorVisionMode, strength_pct: u8) {
    if mode == ColorVisionMode::Off || strength_pct == 0 || bgra.len() < 4 {
        return;
    }
    let alpha = f32::from(strength_pct.min(100)) / 100.0;
    let dec = srgb_to_lin_lut();
    let enc = lin_to_srgb_lut();

    for px in bgra.as_chunks_mut::<4>().0 {
        let b = dec[px[0] as usize];
        let g = dec[px[1] as usize];
        let r = dec[px[2] as usize];
        let (nr, ng, nb) = daltonize_linear(r, g, b, mode, alpha);
        px[0] = fast_encode(nb, enc);
        px[1] = fast_encode(ng, enc);
        px[2] = fast_encode(nr, enc);
    }
}

/// Return accessible `(ok_rgb, warn_rgb, err_rgb)` semantic status colors tuned
/// for `mode` and dark/light background polarity.
///
/// For red-green deficiency (`Protanopia` / `Deuteranopia`), shifts green/red
/// pills onto unmistakable blue / amber / magenta-rose hues. For `Tritanopia`,
/// separates teal / orange / crimson. For `Grayscale`, uses distinct neutral
/// luminance tiers (`r == g == b`).
pub const fn semantic_status_colors(mode: ColorVisionMode, dark: bool) -> (Rgb, Rgb, Rgb) {
    match (mode, dark) {
        (ColorVisionMode::Off, true) => (
            (0x22, 0xc5, 0x5e), // emerald green
            (0xf5, 0x9e, 0x0b), // amber
            (0xef, 0x44, 0x44), // red
        ),
        (ColorVisionMode::Off, false) => (
            (0x16, 0xa3, 0x4a), // deep green
            (0xd9, 0x77, 0x06), // deep amber
            (0xdc, 0x26, 0x26), // deep red
        ),
        (ColorVisionMode::Protanopia | ColorVisionMode::Deuteranopia, true) => (
            (0x38, 0xbd, 0xf8), // sky blue (high S, unmistakable from amber/rose)
            (0xfb, 0xbf, 0x24), // bright gold amber
            (0xf4, 0x3f, 0x9e), // vivid magenta-rose
        ),
        (ColorVisionMode::Protanopia | ColorVisionMode::Deuteranopia, false) => (
            (0x02, 0x84, 0xc7), // ocean blue
            (0xd9, 0x77, 0x06), // deep amber
            (0xbe, 0x18, 0x5d), // deep magenta-berry
        ),
        (ColorVisionMode::Tritanopia, true) => (
            (0x2d, 0xd4, 0xbf), // crisp cyan-teal
            (0xfb, 0x92, 0x3c), // bright orange
            (0xef, 0x44, 0x44), // crisp red
        ),
        (ColorVisionMode::Tritanopia, false) => (
            (0x0d, 0x94, 0x88), // deep teal
            (0xc2, 0x41, 0x0c), // burnt orange
            (0xdc, 0x26, 0x26), // deep red
        ),
        (ColorVisionMode::Grayscale, true) => (
            (0xa0, 0xa0, 0xa0), // mid-silver
            (0xd2, 0xd2, 0xd2), // bright silver
            (0xff, 0xff, 0xff), // pure white
        ),
        (ColorVisionMode::Grayscale, false) => (
            (0x5f, 0x5f, 0x5f), // slate gray
            (0x37, 0x37, 0x37), // charcoal
            (0x0f, 0x0f, 0x0f), // near-black
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb_distance(a: Rgb, b: Rgb) -> f64 {
        let dr = f64::from(a.0) - f64::from(b.0);
        let dg = f64::from(a.1) - f64::from(b.1);
        let db = f64::from(a.2) - f64::from(b.2);
        (dr * dr + dg * dg + db * db).sqrt()
    }

    #[test]
    fn test_mode_roundtrip_and_presets() {
        for mode in ColorVisionMode::ALL {
            assert_eq!(ColorVisionMode::from_str_opt(mode.as_str()), Some(mode));
            assert!(!mode.display_name().is_empty());
        }
        assert_eq!(ColorVisionMode::from_str_opt("NONE"), Some(ColorVisionMode::Off));
        assert_eq!(ColorVisionMode::from_str_opt("deutan"), Some(ColorVisionMode::Deuteranopia));
        assert_eq!(ColorVisionMode::from_str_opt("unknown"), None);
        assert_eq!(ColorVisionStrengthPreset::Mild.percent(), 35);
        assert_eq!(ColorVisionStrengthPreset::Moderate.percent(), 65);
        assert_eq!(ColorVisionStrengthPreset::Strong.percent(), 100);
    }

    #[test]
    fn test_off_and_zero_strength_are_exact_identity() {
        let samples = [
            (0, 0, 0),
            (255, 255, 255),
            (220, 40, 40),
            (40, 190, 60),
            (56, 189, 248),
            (137, 89, 211),
        ];
        for rgb in samples {
            for mode in ColorVisionMode::ALL {
                assert_eq!(daltonize_rgb(rgb, ColorVisionMode::Off, 100), rgb);
                assert_eq!(daltonize_rgb(rgb, mode, 0), rgb);
                assert_eq!(simulate_rgb(rgb, ColorVisionMode::Off, 100), rgb);
                assert_eq!(simulate_rgb(rgb, mode, 0), rgb);
            }
        }

        let mut buf = vec![40, 190, 60, 255, 220, 40, 40, 128];
        let orig = buf.clone();
        daltonize_bgra_inplace(&mut buf, ColorVisionMode::Off, 100);
        assert_eq!(buf, orig);
        daltonize_bgra_inplace(&mut buf, ColorVisionMode::Protanopia, 0);
        assert_eq!(buf, orig);
    }

    #[test]
    fn test_protanopia_and_deuteranopia_increase_red_green_separation() {
        let pure_red = (220, 40, 40);
        let pure_green = (40, 190, 60);

        for mode in [ColorVisionMode::Protanopia, ColorVisionMode::Deuteranopia] {
            let sim_red_before = simulate_rgb(pure_red, mode, 100);
            let sim_green_before = simulate_rgb(pure_green, mode, 100);
            let dist_before = rgb_distance(sim_red_before, sim_green_before);

            let dalt_red = daltonize_rgb(pure_red, mode, 100);
            let dalt_green = daltonize_rgb(pure_green, mode, 100);
            let sim_red_after = simulate_rgb(dalt_red, mode, 100);
            let sim_green_after = simulate_rgb(dalt_green, mode, 100);
            let dist_after = rgb_distance(sim_red_after, sim_green_after);

            assert!(
                dist_after > dist_before + 25.0,
                "{mode:?}: expected daltonization to increase simulated red/green separation (before={dist_before:.1}, after={dist_after:.1})"
            );
        }

        // Verify Tritanopia increases separation on classic blue-yellow confusion pairs
        // (same L/M luminance, differing in S-cone blue channel).
        let green_trit = (30, 170, 50);
        let cyan_trit = (30, 170, 220);
        let t_dist_before = rgb_distance(
            simulate_rgb(green_trit, ColorVisionMode::Tritanopia, 100),
            simulate_rgb(cyan_trit, ColorVisionMode::Tritanopia, 100),
        );
        let t_dist_after = rgb_distance(
            simulate_rgb(daltonize_rgb(green_trit, ColorVisionMode::Tritanopia, 100), ColorVisionMode::Tritanopia, 100),
            simulate_rgb(daltonize_rgb(cyan_trit, ColorVisionMode::Tritanopia, 100), ColorVisionMode::Tritanopia, 100),
        );
        assert!(
            t_dist_after > t_dist_before + 25.0,
            "Tritanopia: expected daltonization to separate green/cyan confusion pair (before={t_dist_before:.1}, after={t_dist_after:.1})"
        );
    }

    #[test]
    fn test_grayscale_produces_equal_rgb_channels() {
        let colors = [(220, 40, 40), (40, 190, 60), (56, 189, 248), (255, 215, 0)];
        for rgb in colors {
            let sim = simulate_rgb(rgb, ColorVisionMode::Grayscale, 100);
            assert_eq!(sim.0, sim.1);
            assert_eq!(sim.1, sim.2);

            let dalt = daltonize_rgb(rgb, ColorVisionMode::Grayscale, 100);
            assert_eq!(dalt.0, dalt.1);
            assert_eq!(dalt.1, dalt.2);
        }

        let mut bgra = vec![248, 189, 56, 210, 40, 40, 220, 255];
        daltonize_bgra_inplace(&mut bgra, ColorVisionMode::Grayscale, 100);
        for px in bgra.as_chunks::<4>().0 {
            assert_eq!(px[0], px[1]);
            assert_eq!(px[1], px[2]);
        }
        assert_eq!(bgra[3], 210);
        assert_eq!(bgra[7], 255);
    }

    #[test]
    fn test_bgra_inplace_matches_daltonize_rgb_and_preserves_alpha() {
        let mut bgra = vec![60, 190, 40, 177, 40, 40, 220, 99];
        daltonize_bgra_inplace(&mut bgra, ColorVisionMode::Deuteranopia, 65);
        let expected_0 = daltonize_rgb((40, 190, 60), ColorVisionMode::Deuteranopia, 65);
        let expected_1 = daltonize_rgb((220, 40, 40), ColorVisionMode::Deuteranopia, 65);

        assert!((i16::from(bgra[2]) - i16::from(expected_0.0)).abs() <= 1);
        assert!((i16::from(bgra[1]) - i16::from(expected_0.1)).abs() <= 1);
        assert!((i16::from(bgra[0]) - i16::from(expected_0.2)).abs() <= 1);
        assert_eq!(bgra[3], 177);

        assert!((i16::from(bgra[6]) - i16::from(expected_1.0)).abs() <= 1);
        assert!((i16::from(bgra[5]) - i16::from(expected_1.1)).abs() <= 1);
        assert!((i16::from(bgra[4]) - i16::from(expected_1.2)).abs() <= 1);
        assert_eq!(bgra[7], 99);
    }

    #[test]
    fn test_semantic_status_colors_stay_distinct_under_simulation() {
        for dark in [true, false] {
            for mode in [ColorVisionMode::Protanopia, ColorVisionMode::Deuteranopia] {
                let (ok, warn, err) = semantic_status_colors(mode, dark);
                let s_ok = simulate_rgb(ok, mode, 100);
                let s_warn = simulate_rgb(warn, mode, 100);
                let s_err = simulate_rgb(err, mode, 100);
                assert!(rgb_distance(s_ok, s_warn) > 80.0);
                assert!(rgb_distance(s_ok, s_err) > 70.0);
                assert!(rgb_distance(s_warn, s_err) > 80.0);
            }
            let (g_ok, g_warn, g_err) = semantic_status_colors(ColorVisionMode::Grayscale, dark);
            assert_eq!(g_ok.0, g_ok.1);
            assert_eq!(g_warn.0, g_warn.1);
            assert_eq!(g_err.0, g_err.1);
            assert_ne!(g_ok, g_warn);
            assert_ne!(g_warn, g_err);
        }
    }
}
