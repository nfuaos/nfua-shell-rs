//! Real J2000 astronomical star catalog for the `Constellation` live wallpaper.
//!
//! Includes:
//! - **Orion** as the centerpiece hero (Betelgeuse, Rigel, Bellatrix, Saiph, Meissa,
//!   Orion's Belt, Orion's Sword + M42 Nebula, raised shield & club).
//! - All **12 real Zodiac constellations** along the ecliptic (Aries, Taurus + Pleiades M45,
//!   Gemini, Cancer, Leo, Virgo, Libra, Scorpius, Sagittarius, Capricornus, Aquarius, Pisces).
//! - Iconic northern/equatorial sky landmarks (**Ursa Major / Big Dipper**,
//!   **Ursa Minor / Polaris**, **Cassiopeia W**, **Cygnus / Northern Cross**).
//!
//! Internal star layouts use real J2000 Right Ascension (hours) and Declination (degrees)
//! mapped via isotropic local tangent-plane (or North-Polar stereographic) projection so
//! proportions, angles, and stick figures match the real night sky without 16:9 stretching.

/// Harvard spectral color class for realistic star chromaticity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpectralClass {
    /// Hot O/B blue-white stars (e.g. Rigel, Spica, Bellatrix, Orion's Belt, Pleiades, Shaula).
    BlueWhite,
    /// Pure/ice white A/F stars (e.g. Deneb, Castor, Alioth, Polaris, Denebola).
    White,
    /// Warm golden-amber G/K giants & stars (e.g. Aldebaran, Pollux, Dubhe, Hamal, Albireo).
    Gold,
    /// Blazing orange-red M supergiants/giants (e.g. Betelgeuse, Antares, Mu Gem).
    RedGiant,
}

#[derive(Clone, Copy, Debug)]
pub struct SkyStar {
    #[cfg_attr(not(test), allow(dead_code))]
    pub name: &'static str,
    /// J2000 Right Ascension in decimal hours (may be unwrapped across 0h/24h for Pisces).
    pub ra_hours: f32,
    /// J2000 Declination in degrees (`-90.0..=90.0`).
    pub dec_deg: f32,
    /// Visual V magnitude (lower = brighter).
    pub mag: f32,
    pub spectral: SpectralClass,
}

#[derive(Clone, Copy, Debug)]
pub struct SkyConstellation {
    pub name: &'static str,
    #[cfg_attr(not(test), allow(dead_code))]
    pub is_zodiac: bool,
    pub is_hero: bool,
    /// Reference RA (hours) for projection center.
    pub ra0: f32,
    /// Reference Dec (degrees) for projection center.
    pub dec0: f32,
    /// Natural sky orientation rotation (degrees) preserving exact internal geometry.
    pub rot_deg: f32,
    /// Normalized canvas center X (`0.0..1.0`).
    pub screen_cx: f32,
    /// Normalized canvas center Y (`0.0..1.0`).
    pub screen_cy: f32,
    /// Isotropic scale in screen-height fraction (`hf`) units per astronomical degree.
    pub deg_to_hf: f32,
    /// Use polar stereographic projection around North Celestial Pole (`90 - dec`).
    pub polar_north: bool,
    pub stars: &'static [SkyStar],
    /// Astronomical stick-figure edges `(star_a, star_b)`.
    pub edges: &'static [(usize, usize)],
    /// Optional index of secondary/minor-detail edge boundary (`edges[..primary_edges]` are primary).
    pub primary_edges: usize,
}

impl SkyConstellation {
    /// Project `star` to pixel coordinates `(px, py)` on a `(wf, hf)` canvas using isotropic
    /// angular scaling (never stretched horizontally by aspect ratio).
    #[inline]
    pub fn project_star(&self, star: &SkyStar, wf: f32, hf: f32) -> (f32, f32) {
        let (dx_deg, dy_deg) = if self.polar_north {
            let r = (90.0 - star.dec_deg).max(0.0);
            let theta = ((star.ra_hours - self.ra0) * 15.0).to_radians();
            (-r * theta.sin(), -r * theta.cos())
        } else {
            let cos_dec = self.dec0.to_radians().cos().max(0.2);
            (-(star.ra_hours - self.ra0) * 15.0 * cos_dec, -(star.dec_deg - self.dec0))
        };
        let (sin_r, cos_r) = self.rot_deg.to_radians().sin_cos();
        let rx = dx_deg * cos_r - dy_deg * sin_r;
        let ry = dx_deg * sin_r + dy_deg * cos_r;
        let scale = self.deg_to_hf * hf;
        (self.screen_cx * wf + rx * scale, self.screen_cy * hf + ry * scale)
    }

    /// Project all stars to normalized `(x_norm, y_norm)` coordinates in `0.0..=1.0` for a 16:9 canvas.
    #[cfg(test)]
    pub fn project_normalized_16_9(&self) -> Vec<(f32, f32)> {
        let (wf, hf) = (16.0f32, 9.0f32);
        self.stars
            .iter()
            .map(|s| {
                let (px, py) = self.project_star(s, wf, hf);
                (px / wf, py / hf)
            })
            .collect()
    }
}

const fn star(name: &'static str, ra_hours: f32, dec_deg: f32, mag: f32, spectral: SpectralClass) -> SkyStar {
    SkyStar { name, ra_hours, dec_deg, mag, spectral }
}

use SpectralClass::{BlueWhite, Gold, RedGiant, White};

// ---------------------------------------------------------------------------
// 1. HERO CENTERPIECE: ORION
// ---------------------------------------------------------------------------

const ORION_STARS: &[SkyStar] = &[
    star("Betelgeuse", 5.9195, 7.407, 0.42, RedGiant),   // 0: East (left) shoulder
    star("Bellatrix", 5.4189, 6.350, 1.64, BlueWhite),   // 1: West (right) shoulder
    star("Meissa", 5.5856, 9.934, 3.33, BlueWhite),      // 2: Head
    star("Mintaka", 5.5334, -0.299, 2.23, BlueWhite),    // 3: Belt right
    star("Alnilam", 5.6036, -1.202, 1.69, BlueWhite),    // 4: Belt center
    star("Alnitak", 5.6793, -1.943, 1.77, BlueWhite),    // 5: Belt left
    star("Saiph", 5.7959, -9.670, 2.09, BlueWhite),      // 6: East (left) foot
    star("Rigel", 5.2423, -8.202, 0.13, BlueWhite),      // 7: West (right) foot
    star("42 Ori", 5.5897, -4.838, 4.59, BlueWhite),     // 8: Sword top
    star("M42 Theta1 Ori", 5.5881, -5.390, 4.00, BlueWhite), // 9: Sword nebula core
    star("Hatysa", 5.5906, -5.910, 2.77, BlueWhite),     // 10: Sword tip
    star("Pi1 Ori", 4.9140, 10.151, 4.74, White),        // 11: Shield top
    star("Pi2 Ori", 4.8440, 8.898, 4.35, White),         // 12: Shield upper
    star("Tabit (Pi3 Ori)", 4.8310, 6.961, 3.19, White), // 13: Shield mid
    star("Pi4 Ori", 4.8530, 5.605, 3.69, BlueWhite),     // 14: Shield mid-low
    star("Pi5 Ori", 4.9040, 2.440, 3.72, BlueWhite),     // 15: Shield lower
    star("Pi6 Ori", 4.9760, 1.714, 4.47, Gold),          // 16: Shield bottom
    star("Mu Ori", 6.0390, 9.647, 4.12, White),          // 17: Club base
    star("Xi Ori", 6.1990, 14.209, 4.48, BlueWhite),     // 18: Club elbow
    star("Nu Ori", 6.1260, 14.769, 4.42, BlueWhite),     // 19: Club wrist
    star("Chi1 Ori", 5.9060, 20.276, 4.41, Gold),        // 20: Club tip left
    star("Chi2 Ori", 6.0650, 20.138, 4.63, BlueWhite),   // 21: Club tip right
];

const ORION_EDGES: &[(usize, usize)] = &[
    // Primary hourglass + Belt + Sword (open legs: Saiph & Rigel are separate feet):
    (2, 0), (2, 1), (0, 1),   // Head & shoulders
    (0, 5), (1, 3),           // Torso waist
    (3, 4), (4, 5),           // Orion's Belt (Mintaka - Alnilam - Alnitak)
    (5, 6), (3, 7),           // Legs (Alnitak->Saiph, Mintaka->Rigel)
    (4, 8), (8, 9), (9, 10),  // Orion's Sword & M42
    // Secondary Shield & Raised Club:
    (1, 13), (11, 12), (12, 13), (13, 14), (14, 15), (15, 16),
    (0, 17), (17, 18), (18, 19), (19, 21), (21, 20),
];

// ---------------------------------------------------------------------------
// 2-13. ALL 12 REAL ZODIAC CONSTELLATIONS
// ---------------------------------------------------------------------------

const ARIES_STARS: &[SkyStar] = &[
    star("Hamal", 2.1195, 23.462, 2.00, Gold),
    star("Sheratan", 1.9107, 20.808, 2.64, White),
    star("Mesarthim", 1.8920, 19.295, 3.88, BlueWhite),
    star("41 Ari", 2.8331, 27.261, 3.63, BlueWhite),
];
const ARIES_EDGES: &[(usize, usize)] = &[(3, 0), (0, 1), (1, 2)];

const TAURUS_STARS: &[SkyStar] = &[
    star("Aldebaran", 4.5987, 16.509, 0.85, Gold),       // 0: Eye of the Bull
    star("Theta2 Tau", 4.4777, 15.871, 3.40, White),     // 1: Hyades V
    star("Hyadum I", 4.3298, 15.628, 3.65, Gold),        // 2: Hyades nose tip
    star("Hyadum II", 4.3821, 17.542, 3.76, Gold),       // 3: Hyades upper V
    star("Ain", 4.4769, 19.180, 3.53, Gold),             // 4: Hyades upper eye
    star("Elnath", 5.4382, 28.607, 1.65, BlueWhite),     // 5: Northern horn tip
    star("Tianguan", 5.6274, 21.143, 3.00, BlueWhite),   // 6: Southern horn tip
    star("Lambda Tau", 4.0112, 12.490, 3.47, BlueWhite), // 7: Forebody
    star("Omicron Tau", 3.4139, 9.029, 3.61, Gold),      // 8: Foreleg upper
    star("Nu Tau", 4.0532, 5.990, 3.91, White),          // 9: Foreleg lower
    // Pleiades M45 (Seven Sisters):
    star("Alcyone (M45)", 3.7914, 24.105, 2.87, BlueWhite), // 10
    star("Atlas (M45)", 3.8190, 24.053, 3.63, BlueWhite),   // 11
    star("Electra (M45)", 3.7481, 24.113, 3.70, BlueWhite), // 12
    star("Maia (M45)", 3.7640, 24.368, 3.87, BlueWhite),    // 13
    star("Merope (M45)", 3.7720, 23.948, 4.18, BlueWhite),  // 14
    star("Taygeta (M45)", 3.7536, 24.467, 4.30, BlueWhite), // 15
    star("Pleione (M45)", 3.8194, 24.137, 5.09, BlueWhite), // 16
];
const TAURUS_EDGES: &[(usize, usize)] = &[
    // Hyades V & horns:
    (2, 1), (1, 0), (2, 3), (3, 4), (4, 5), (0, 6), (2, 7), (7, 8), (7, 9),
    // Pleiades mini-dipper:
    (11, 10), (10, 14), (14, 12), (12, 13), (13, 15), (11, 16),
];

const GEMINI_STARS: &[SkyStar] = &[
    star("Castor", 7.5767, 31.888, 1.58, White),         // 0
    star("Pollux", 7.7553, 28.026, 1.14, Gold),          // 1
    star("Tau Gem", 7.1856, 30.245, 4.41, Gold),         // 2
    star("Mebsuta", 6.7322, 25.131, 2.98, Gold),         // 3
    star("Tejat", 6.3827, 22.514, 2.88, RedGiant),       // 4
    star("Propus", 6.2481, 22.507, 3.28, RedGiant),      // 5
    star("Kappa Gem", 7.7405, 24.398, 3.57, Gold),       // 6
    star("Wasat", 7.3354, 21.982, 3.53, White),          // 7
    star("Mekbuda", 7.0684, 20.570, 3.79, White),        // 8
    star("Alhena", 6.6285, 16.399, 1.93, White),         // 9
    star("Alzirr", 6.7546, 12.896, 3.36, White),         // 10
    star("Lambda Gem", 7.3016, 16.540, 3.58, White),     // 11
];
const GEMINI_EDGES: &[(usize, usize)] = &[
    (0, 2), (2, 3), (3, 4), (4, 5), // Castor twin
    (0, 1),                         // Twin heads (Castor - Pollux)
    (1, 6), (1, 7), (7, 8), (8, 9), // Pollux twin to Alhena
    (7, 11), (11, 10),              // Pollux lower leg to Alzirr
];

const CANCER_STARS: &[SkyStar] = &[
    star("Altarf", 8.2752, 9.186, 3.52, Gold),
    star("Acubens", 8.9747, 11.858, 4.25, White),
    star("Asellus Australis", 8.7448, 18.154, 3.94, Gold),
    star("Asellus Borealis", 8.7213, 21.469, 4.66, White),
    star("Iota Cnc", 8.7785, 28.760, 4.02, Gold),
];
const CANCER_EDGES: &[(usize, usize)] = &[(4, 3), (3, 2), (2, 0), (2, 1)];

const LEO_STARS: &[SkyStar] = &[
    star("Regulus", 10.1395, 11.967, 1.35, BlueWhite), // 0: Heart of the Lion
    star("Eta Leo", 10.1222, 16.763, 3.52, White),     // 1
    star("Algieba", 10.3329, 19.841, 2.28, Gold),      // 2
    star("Adhafera", 10.2783, 23.417, 3.44, White),    // 3
    star("Rasalas", 9.8789, 26.007, 3.88, Gold),       // 4
    star("Algenubi", 9.7642, 23.774, 2.98, Gold),      // 5
    star("Zosma", 11.2351, 20.524, 2.56, White),       // 6
    star("Chertan", 11.2373, 15.430, 3.34, White),     // 7
    star("Denebola", 11.8177, 14.572, 2.14, White),    // 8: Tail
];
const LEO_EDGES: &[(usize, usize)] = &[
    // The Sickle:
    (0, 1), (1, 2), (2, 3), (3, 4), (4, 5),
    // Hindquarters & Denebola tail:
    (2, 6), (0, 7), (6, 7), (6, 8), (7, 8),
];

const VIRGO_STARS: &[SkyStar] = &[
    star("Spica", 13.4199, -11.161, 0.97, BlueWhite), // 0
    star("Heze", 13.5782, -0.596, 3.37, White),       // 1
    star("Porrima", 12.6943, -1.449, 2.74, White),    // 2
    star("Auva", 12.9267, 3.397, 3.38, RedGiant),     // 3
    star("Vindemiatrix", 13.0363, 10.959, 2.83, Gold),// 4
    star("Zaniah", 12.3321, -0.667, 3.89, White),     // 5
    star("Zavijava", 11.8449, 1.765, 3.61, White),    // 6
    star("Syrma", 14.2672, -6.000, 4.08, White),      // 7
];
const VIRGO_EDGES: &[(usize, usize)] = &[
    (0, 1), (1, 3), (3, 2), (2, 0), (3, 4), (2, 5), (5, 6), (1, 7),
];

const LIBRA_STARS: &[SkyStar] = &[
    star("Zubenelgenubi", 14.8480, -16.042, 2.75, White),
    star("Zubeneschamali", 15.2834, -9.383, 2.61, BlueWhite),
    star("Gamma Lib", 15.5920, -14.790, 3.91, Gold),
    star("Brachium", 15.0679, -25.282, 3.29, RedGiant),
    star("Upsilon Lib", 15.6170, -28.135, 3.60, Gold),
    star("Tau Lib", 15.6442, -29.778, 3.66, BlueWhite),
];
const LIBRA_EDGES: &[(usize, usize)] = &[(0, 1), (1, 2), (2, 0), (0, 3), (2, 4), (4, 5)];

const SCORPIUS_STARS: &[SkyStar] = &[
    star("Antares", 16.4901, -26.432, 0.96, RedGiant),  // 0: Heart of the Scorpion
    star("Alniyat", 16.3531, -25.593, 2.89, BlueWhite), // 1: Sigma Sco
    star("Tau Sco", 16.5982, -28.216, 2.82, BlueWhite), // 2
    star("Acrab", 16.0906, -19.805, 2.62, BlueWhite),   // 3: Upper claw
    star("Dschubba", 16.0055, -22.622, 2.32, BlueWhite),// 4: Mid claw
    star("Pi Sco", 15.9809, -26.114, 2.89, BlueWhite),  // 5: Lower claw
    star("Larawag", 16.8360, -34.293, 2.29, Gold),      // 6: Epsilon Sco
    star("Mu1 Sco", 16.8647, -38.047, 3.04, BlueWhite), // 7
    star("Zeta2 Sco", 16.9102, -42.362, 3.62, Gold),    // 8
    star("Eta Sco", 17.2027, -43.239, 3.33, White),     // 9
    star("Sargas", 17.6220, -42.998, 1.87, White),      // 10
    star("Iota1 Sco", 17.7931, -40.127, 3.03, White),   // 11
    star("Kappa Sco", 17.7082, -39.030, 2.41, BlueWhite),// 12
    star("Shaula", 17.5601, -37.104, 1.63, BlueWhite),  // 13: Stinger tip
    star("Lesath", 17.5129, -37.296, 2.69, BlueWhite),  // 14
];
const SCORPIUS_EDGES: &[(usize, usize)] = &[
    (3, 4), (4, 5), (4, 1), (1, 0), (0, 2), (2, 6), (6, 7),
    (7, 8), (8, 9), (9, 10), (10, 11), (11, 12), (12, 13), (13, 14),
];

const SAGITTARIUS_STARS: &[SkyStar] = &[
    star("Alnasl", 18.0968, -30.424, 2.99, Gold),          // 0: Spout tip
    star("Kaus Media", 18.3499, -29.828, 2.70, Gold),      // 1
    star("Kaus Australis", 18.4029, -34.385, 1.85, BlueWhite), // 2: Teapot base left
    star("Kaus Borealis", 18.4659, -25.422, 2.81, Gold),   // 3: Lid peak
    star("Phi Sgr", 18.7609, -26.991, 3.17, BlueWhite),    // 4
    star("Nunki", 18.9211, -26.297, 2.02, BlueWhite),      // 5: Handle top
    star("Tau Sgr", 19.1155, -27.670, 3.32, Gold),         // 6: Handle outer
    star("Ascella", 19.0434, -29.880, 2.59, White),        // 7: Handle bottom
];
const SAGITTARIUS_EDGES: &[(usize, usize)] = &[
    // Teapot asterism:
    (0, 1), (1, 2), (2, 0),         // Spout
    (1, 3), (3, 4),                 // Lid
    (1, 4), (4, 7), (7, 2),         // Body
    (4, 5), (5, 6), (6, 7),         // Handle
];

const CAPRICORNUS_STARS: &[SkyStar] = &[
    star("Algedi", 20.3014, -12.545, 3.57, Gold),
    star("Dabih", 20.3501, -14.781, 3.08, White),
    star("Psi Cap", 20.7681, -25.271, 4.14, White),
    star("Omega Cap", 20.8634, -26.919, 4.11, RedGiant),
    star("Zeta Cap", 21.4446, -22.411, 3.74, Gold),
    star("Nashira", 21.6678, -16.662, 3.68, White),
    star("Deneb Algedi", 21.7840, -16.127, 2.87, White),
    star("Theta Cap", 21.0989, -17.233, 4.07, White),
];
const CAPRICORNUS_EDGES: &[(usize, usize)] = &[
    (0, 1), (1, 2), (2, 3), (3, 4), (4, 5), (5, 6), (6, 7), (7, 1),
];

const AQUARIUS_STARS: &[SkyStar] = &[
    star("Sadalmelik", 22.0964, -0.320, 2.96, Gold),
    star("Sadalsuud", 21.5259, -5.571, 2.91, Gold),
    star("Sadachbia", 22.3609, -1.387, 3.84, White),
    star("Zeta Aqr", 22.4808, -0.020, 3.65, White),
    star("Eta Aqr", 22.5892, -0.117, 4.02, BlueWhite),
    star("Pi Aqr", 22.4216, 1.377, 4.66, BlueWhite),
    star("Ancha", 22.2809, -7.783, 4.16, Gold),
    star("Hydor", 22.8776, -7.580, 3.74, RedGiant),
    star("Skat", 22.9108, -15.821, 3.27, White),
    star("Tau2 Aqr", 22.8257, -13.593, 4.01, Gold),
];
const AQUARIUS_EDGES: &[(usize, usize)] = &[
    (1, 0), (0, 2),                 // Shoulders
    (2, 3), (3, 5), (3, 4),         // Water Jar Y
    (0, 6), (6, 7), (7, 9), (9, 8), // Flowing stream
];

const PISCES_STARS: &[SkyStar] = &[
    star("Alrescha", 2.0339, 2.764, 3.82, White),       // 0: Knot
    star("Omicron Psc", 1.7556, 9.158, 4.26, Gold),     // 1
    star("Alpherg", 1.5249, 15.346, 3.62, Gold),        // 2
    star("Upsilon Psc", 1.3248, 27.264, 4.76, White),   // 3
    star("Nu Psc", 1.6904, 5.488, 4.44, Gold),          // 4
    star("Omega Psc", -0.0115, 6.863, 4.01, White),     // 5 (23h59m)
    star("Iota Psc", -0.3340, 5.626, 4.13, White),      // 6: Circlet
    star("Theta Psc", -0.5341, 6.379, 4.28, Gold),      // 7: Circlet
    star("Gamma Psc", -0.7144, 3.282, 3.69, Gold),      // 8: Circlet
    star("Kappa Psc", -0.5506, 1.256, 4.94, White),     // 9: Circlet
    star("Lambda Psc", -0.2992, 1.780, 4.50, White),    // 10: Circlet
    star("TX Psc", -0.2267, 3.487, 4.95, RedGiant),     // 11: Circlet
];
const PISCES_EDGES: &[(usize, usize)] = &[
    (0, 1), (1, 2), (2, 3),
    (0, 4), (4, 5), (5, 6),
    (6, 7), (7, 8), (8, 9), (9, 10), (10, 11), (11, 6), // Circlet ring
];

// ---------------------------------------------------------------------------
// 14-17. ICONIC NORTHERN & EQUATORIAL LANDMARKS
// ---------------------------------------------------------------------------

const URSA_MAJOR_STARS: &[SkyStar] = &[
    star("Dubhe", 11.0621, 61.751, 1.79, Gold),       // 0: Pointer upper
    star("Merak", 11.0307, 56.382, 2.37, White),      // 1: Pointer lower
    star("Phecda", 11.8972, 53.695, 2.44, White),     // 2: Bowl bottom
    star("Megrez", 12.2570, 57.033, 3.31, White),     // 3: Bowl join
    star("Alioth", 12.9005, 55.960, 1.77, White),     // 4: Handle 1
    star("Mizar", 13.3988, 54.925, 2.27, White),      // 5: Handle 2
    star("Alkaid", 13.7923, 49.313, 1.86, BlueWhite), // 6: Handle tip
];
const URSA_MAJOR_EDGES: &[(usize, usize)] = &[
    (0, 1), (1, 2), (2, 3), (3, 0), // Bowl
    (3, 4), (4, 5), (5, 6),         // Handle
];

const URSA_MINOR_STARS: &[SkyStar] = &[
    star("Polaris", 2.5303, 89.264, 1.98, White),     // 0: North Star
    star("Yildun", 17.5369, 86.586, 4.36, White),     // 1
    star("Epsilon UMi", 16.7662, 82.037, 4.23, Gold), // 2
    star("Zeta UMi", 15.7343, 77.794, 4.32, White),   // 3
    star("Kochab", 14.8451, 74.156, 2.08, Gold),      // 4
    star("Pherkad", 15.3455, 71.834, 3.05, White),    // 5
    star("Eta UMi", 16.2917, 75.755, 4.95, White),    // 6
];
const URSA_MINOR_EDGES: &[(usize, usize)] = &[
    (0, 1), (1, 2), (2, 3), (3, 4), (4, 5), (5, 6), (6, 3),
];

const CASSIOPEIA_STARS: &[SkyStar] = &[
    star("Caph", 0.1529, 59.150, 2.27, White),
    star("Schedar", 0.6751, 56.537, 2.23, Gold),
    star("Gamma Cas", 0.9451, 60.717, 2.47, BlueWhite),
    star("Ruchbah", 1.4303, 60.235, 2.68, White),
    star("Segin", 1.9066, 63.670, 3.38, BlueWhite),
];
const CASSIOPEIA_EDGES: &[(usize, usize)] = &[(0, 1), (1, 2), (2, 3), (3, 4)];

const CYGNUS_STARS: &[SkyStar] = &[
    star("Deneb", 20.6905, 45.280, 1.25, White),      // 0: Cross top
    star("Sadr", 20.3705, 40.257, 2.23, White),       // 1: Cross center
    star("Albireo", 19.5120, 27.960, 3.05, Gold),     // 2: Cross foot
    star("Gienah", 20.7702, 33.970, 2.48, Gold),      // 3: East wing
    star("Fawaris", 19.7495, 45.131, 2.86, BlueWhite),// 4: West wing
    star("Zeta Cyg", 21.2156, 30.227, 3.21, Gold),    // 5: East wingtip
    star("Iota2 Cyg", 19.4950, 51.730, 3.77, White),  // 6: West wingtip
];
const CYGNUS_EDGES: &[(usize, usize)] = &[
    (0, 1), (1, 2), // Northern Cross spine
    (4, 1), (1, 3), // Crossbar
    (4, 6), (3, 5), // Wingtips
];

// ---------------------------------------------------------------------------
// Complete 17-constellation real-sky panorama (Orion Hero + 12 Zodiac + 4 North)
// ---------------------------------------------------------------------------

pub const SKY_CONSTELLATIONS: &[SkyConstellation] = &[
    // Hero centerpiece: ORION
    SkyConstellation {
        name: "Orion",
        is_zodiac: false,
        is_hero: true,
        ra0: 5.52,
        dec0: 3.5,
        rot_deg: 0.0,
        screen_cx: 0.50,
        screen_cy: 0.495,
        deg_to_hf: 0.0155,
        polar_north: false,
        stars: ORION_STARS,
        edges: ORION_EDGES,
        primary_edges: 12,
    },
    // Northern frame: Ursa Major (Big Dipper), Ursa Minor (Polaris), Cassiopeia (W), Cygnus (Northern Cross)
    SkyConstellation {
        name: "Ursa Major",
        is_zodiac: false,
        is_hero: false,
        ra0: 12.35,
        dec0: 56.0,
        rot_deg: -8.0,
        screen_cx: 0.185,
        screen_cy: 0.155,
        deg_to_hf: 0.0124,
        polar_north: false,
        stars: URSA_MAJOR_STARS,
        edges: URSA_MAJOR_EDGES,
        primary_edges: URSA_MAJOR_EDGES.len(),
    },
    SkyConstellation {
        name: "Ursa Minor",
        is_zodiac: false,
        is_hero: false,
        ra0: 15.5,
        dec0: 81.0,
        rot_deg: 28.0,
        screen_cx: 0.445,
        screen_cy: 0.125,
        deg_to_hf: 0.0056,
        polar_north: true,
        stars: URSA_MINOR_STARS,
        edges: URSA_MINOR_EDGES,
        primary_edges: URSA_MINOR_EDGES.len(),
    },
    SkyConstellation {
        name: "Cassiopeia",
        is_zodiac: false,
        is_hero: false,
        ra0: 0.98,
        dec0: 59.8,
        rot_deg: -35.0,
        screen_cx: 0.675,
        screen_cy: 0.140,
        deg_to_hf: 0.0125,
        polar_north: false,
        stars: CASSIOPEIA_STARS,
        edges: CASSIOPEIA_EDGES,
        primary_edges: CASSIOPEIA_EDGES.len(),
    },
    SkyConstellation {
        name: "Cygnus",
        is_zodiac: false,
        is_hero: false,
        ra0: 20.20,
        dec0: 39.5,
        rot_deg: -14.0,
        screen_cx: 0.870,
        screen_cy: 0.210,
        deg_to_hf: 0.0092,
        polar_north: false,
        stars: CYGNUS_STARS,
        edges: CYGNUS_EDGES,
        primary_edges: 4,
    },
    // All 12 Real Zodiac Constellations along the sweeping celestial ecliptic:
    SkyConstellation {
        name: "Aries",
        is_zodiac: true,
        is_hero: false,
        ra0: 2.25,
        dec0: 22.5,
        rot_deg: 5.0,
        screen_cx: 0.800,
        screen_cy: 0.375,
        deg_to_hf: 0.0112,
        polar_north: false,
        stars: ARIES_STARS,
        edges: ARIES_EDGES,
        primary_edges: ARIES_EDGES.len(),
    },
    SkyConstellation {
        name: "Taurus",
        is_zodiac: true,
        is_hero: false,
        ra0: 4.45,
        dec0: 18.5,
        rot_deg: -5.0,
        screen_cx: 0.675,
        screen_cy: 0.365,
        deg_to_hf: 0.0085,
        polar_north: false,
        stars: TAURUS_STARS,
        edges: TAURUS_EDGES,
        primary_edges: 9,
    },
    SkyConstellation {
        name: "Gemini",
        is_zodiac: true,
        is_hero: false,
        ra0: 7.00,
        dec0: 22.5,
        rot_deg: 6.0,
        screen_cx: 0.355,
        screen_cy: 0.360,
        deg_to_hf: 0.0102,
        polar_north: false,
        stars: GEMINI_STARS,
        edges: GEMINI_EDGES,
        primary_edges: GEMINI_EDGES.len(),
    },
    SkyConstellation {
        name: "Cancer",
        is_zodiac: true,
        is_hero: false,
        ra0: 8.65,
        dec0: 19.0,
        rot_deg: 4.0,
        screen_cx: 0.252,
        screen_cy: 0.435,
        deg_to_hf: 0.0088,
        polar_north: false,
        stars: CANCER_STARS,
        edges: CANCER_EDGES,
        primary_edges: CANCER_EDGES.len(),
    },
    SkyConstellation {
        name: "Leo",
        is_zodiac: true,
        is_hero: false,
        ra0: 10.75,
        dec0: 18.5,
        rot_deg: 4.0,
        screen_cx: 0.142,
        screen_cy: 0.440,
        deg_to_hf: 0.0086,
        polar_north: false,
        stars: LEO_STARS,
        edges: LEO_EDGES,
        primary_edges: LEO_EDGES.len(),
    },
    SkyConstellation {
        name: "Virgo",
        is_zodiac: true,
        is_hero: false,
        ra0: 13.10,
        dec0: 0.0,
        rot_deg: -8.0,
        screen_cx: 0.112,
        screen_cy: 0.675,
        deg_to_hf: 0.0068,
        polar_north: false,
        stars: VIRGO_STARS,
        edges: VIRGO_EDGES,
        primary_edges: VIRGO_EDGES.len(),
    },
    SkyConstellation {
        name: "Libra",
        is_zodiac: true,
        is_hero: false,
        ra0: 15.25,
        dec0: -19.0,
        rot_deg: 0.0,
        screen_cx: 0.215,
        screen_cy: 0.785,
        deg_to_hf: 0.0085,
        polar_north: false,
        stars: LIBRA_STARS,
        edges: LIBRA_EDGES,
        primary_edges: LIBRA_EDGES.len(),
    },
    SkyConstellation {
        name: "Scorpius",
        is_zodiac: true,
        is_hero: false,
        ra0: 16.85,
        dec0: -31.5,
        rot_deg: 0.0,
        screen_cx: 0.330,
        screen_cy: 0.790,
        deg_to_hf: 0.0102,
        polar_north: false,
        stars: SCORPIUS_STARS,
        edges: SCORPIUS_EDGES,
        primary_edges: SCORPIUS_EDGES.len(),
    },
    SkyConstellation {
        name: "Sagittarius",
        is_zodiac: true,
        is_hero: false,
        ra0: 18.60,
        dec0: -29.5,
        rot_deg: 0.0,
        screen_cx: 0.465,
        screen_cy: 0.855,
        deg_to_hf: 0.0125,
        polar_north: false,
        stars: SAGITTARIUS_STARS,
        edges: SAGITTARIUS_EDGES,
        primary_edges: SAGITTARIUS_EDGES.len(),
    },
    SkyConstellation {
        name: "Capricornus",
        is_zodiac: true,
        is_hero: false,
        ra0: 21.05,
        dec0: -19.5,
        rot_deg: 0.0,
        screen_cx: 0.648,
        screen_cy: 0.815,
        deg_to_hf: 0.0102,
        polar_north: false,
        stars: CAPRICORNUS_STARS,
        edges: CAPRICORNUS_EDGES,
        primary_edges: CAPRICORNUS_EDGES.len(),
    },
    SkyConstellation {
        name: "Aquarius",
        is_zodiac: true,
        is_hero: false,
        ra0: 22.30,
        dec0: -7.0,
        rot_deg: 0.0,
        screen_cx: 0.815,
        screen_cy: 0.765,
        deg_to_hf: 0.0095,
        polar_north: false,
        stars: AQUARIUS_STARS,
        edges: AQUARIUS_EDGES,
        primary_edges: AQUARIUS_EDGES.len(),
    },
    SkyConstellation {
        name: "Pisces",
        is_zodiac: true,
        is_hero: false,
        ra0: 0.55,
        dec0: 12.5,
        rot_deg: -6.0,
        screen_cx: 0.875,
        screen_cy: 0.550,
        deg_to_hf: 0.0066,
        polar_north: false,
        stars: PISCES_STARS,
        edges: PISCES_EDGES,
        primary_edges: PISCES_EDGES.len(),
    },
];

/// Spectral color RGB `[core, halo]` for astronomical star types (in `0.0..=255.0`).
#[inline]
pub fn spectral_colors(spectral: SpectralClass) -> ([f32; 3], [f32; 3]) {
    match spectral {
        SpectralClass::BlueWhite => ([220.0, 236.0, 255.0], [108.0, 174.0, 255.0]),
        SpectralClass::White => ([248.0, 250.0, 255.0], [178.0, 206.0, 255.0]),
        SpectralClass::Gold => ([255.0, 230.0, 176.0], [255.0, 174.0, 74.0]),
        SpectralClass::RedGiant => ([255.0, 196.0, 148.0], [255.0, 96.0, 44.0]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn real_sky_catalog_contains_all_12_zodiac_plus_hero_landmarks() {
        let names: HashSet<&str> = SKY_CONSTELLATIONS.iter().map(|c| c.name).collect();
        let required = [
            "Aries",
            "Taurus",
            "Gemini",
            "Cancer",
            "Leo",
            "Virgo",
            "Libra",
            "Scorpius",
            "Sagittarius",
            "Capricornus",
            "Aquarius",
            "Pisces",
            "Orion",
            "Ursa Major",
            "Ursa Minor",
            "Cassiopeia",
            "Cygnus",
        ];
        for r in required {
            assert!(names.contains(r), "missing constellation {r}");
        }
        assert_eq!(
            SKY_CONSTELLATIONS.iter().filter(|c| c.is_zodiac).count(),
            12,
            "must contain all 12 zodiac constellations"
        );
        // Polaris must exist in Ursa Minor and M42 + Belt stars in Orion
        let orion = SKY_CONSTELLATIONS.iter().find(|c| c.name == "Orion").unwrap();
        assert!(orion.is_hero);
        for star_name in ["Betelgeuse", "Rigel", "Bellatrix", "Saiph", "Mintaka", "Alnilam", "Alnitak"] {
            assert!(orion.stars.iter().any(|s| s.name == star_name), "missing {star_name} in Orion");
        }
        let umi = SKY_CONSTELLATIONS.iter().find(|c| c.name == "Ursa Minor").unwrap();
        assert!(umi.stars.iter().any(|s| s.name == "Polaris"));
        let taurus = SKY_CONSTELLATIONS.iter().find(|c| c.name == "Taurus").unwrap();
        assert!(taurus.stars.iter().any(|s| s.name.contains("M45")));
    }

    #[test]
    fn real_sky_catalog_has_valid_coordinates_edges_and_spectral_variety() {
        let mut spectral_seen = [false; 4];
        for c in SKY_CONSTELLATIONS {
            assert!(!c.stars.is_empty(), "{} has no stars", c.name);
            assert!(!c.edges.is_empty(), "{} has no edges", c.name);
            assert!(c.primary_edges <= c.edges.len(), "{} primary_edges out of range", c.name);
            let pts = c.project_normalized_16_9();
            for (idx, &(nx, ny)) in pts.iter().enumerate() {
                assert!(
                    (0.01..=0.99).contains(&nx) && (0.01..=0.99).contains(&ny),
                    "{} star #{} ({}) projected out of 16:9 bounds: ({nx:.3}, {ny:.3})",
                    c.name,
                    idx,
                    c.stars[idx].name
                );
            }
            for &(a, b) in c.edges {
                assert!(a < c.stars.len() && b < c.stars.len() && a != b, "{} invalid edge ({a}, {b})", c.name);
            }
            for s in c.stars {
                match s.spectral {
                    SpectralClass::BlueWhite => spectral_seen[0] = true,
                    SpectralClass::White => spectral_seen[1] = true,
                    SpectralClass::Gold => spectral_seen[2] = true,
                    SpectralClass::RedGiant => spectral_seen[3] = true,
                }
            }
        }
        assert!(spectral_seen.iter().all(|&v| v), "all 4 spectral star classes must be represented");
    }
}
