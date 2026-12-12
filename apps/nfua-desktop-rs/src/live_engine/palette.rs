//! Colour themes of the procedural live scenes (`wallpaper.live_color`).
//!
//! Every scene asks for its colours once per frame (a handful of RGB vectors: never per pixel),
//! so a palette costs nothing in the pixel loops, and `hue_shift` turns the same vectors through
//! 360° with one `sin_cos` per frame.

/// `wallpaper.live_color`: colour theme of the procedural live scenes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LiveColor {
    /// Each scene's signature colours (Cyan Ice crystal, dark-cyan / gold silk, white stars).
    #[default]
    Default,
    /// Northern Lights: arctic emerald + glacial teal fading into high-altitude violet.
    Borealis,
    /// Derived from the shell accent colour.
    Accent,
    Crimson,
    Emerald,
    Violet,
    Gold,
    /// Continuous 360° hue rotation driven by the scene clock.
    HueShift,
}

impl LiveColor {
    pub const ALL: [LiveColor; 8] = [
        LiveColor::Default,
        LiveColor::Borealis,
        LiveColor::Accent,
        LiveColor::HueShift,
        LiveColor::Crimson,
        LiveColor::Emerald,
        LiveColor::Violet,
        LiveColor::Gold,
    ];

    /// Config value of the theme.
    pub fn key(self) -> &'static str {
        match self {
            LiveColor::Default => "default",
            LiveColor::Borealis => "borealis",
            LiveColor::Accent => "accent",
            LiveColor::Crimson => "crimson",
            LiveColor::Emerald => "emerald",
            LiveColor::Violet => "violet",
            LiveColor::Gold => "gold",
            LiveColor::HueShift => "hue_shift",
        }
    }

    /// Parse a config value (case-insensitive, `-` = `_`); anything unknown is `Default`.
    pub fn parse(s: &str) -> Self {
        let k = s.trim().to_ascii_lowercase().replace('-', "_");
        LiveColor::ALL.into_iter().find(|c| c.key() == k).unwrap_or_default()
    }
}

/// Hue rotation per unit of the scene clock: `live_phase` advances `0.45 · live_speed` per second,
/// so this is ≈ 1.94°/s at speed 1 (~3 min slow ambient cycle), and 1000 phase units (the clock's
/// wrap) are exactly 12 turns — the rotation never jumps when the clock wraps.
const HUE_DEG_PER_PHASE: f32 = 360.0 * 12.0 / 1000.0;

/// Hue angle (degrees, `0..360`) of the `hue_shift` theme at scene clock `phase`.
pub fn hue_shift_deg(phase: f32) -> f32 {
    (phase.rem_euclid(1000.0) * HUE_DEG_PER_PHASE).rem_euclid(360.0)
}

pub type Rgb = [f32; 3];

pub fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t]
}

pub fn scale(a: Rgb, s: f32) -> Rgb {
    a.map(|c| c * s)
}

pub fn rgb(c: [u8; 3]) -> Rgb {
    c.map(f32::from)
}

const WHITE: Rgb = [255.0; 3];

/// HSV → RGB (0..255), `h` in degrees.
pub fn hsv(h: f32, s: f32, v: f32) -> Rgb {
    let h = h.rem_euclid(360.0) / 60.0;
    let c = v * s;
    let x = c * (1.0 - (h % 2.0 - 1.0).abs());
    let m = v - c;
    let (r, g, b) = match h as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    [(r + m) * 255.0, (g + m) * 255.0, (b + m) * 255.0]
}

/// Luminance-preserving hue rotation matrix (`deg` > 0 turns red → yellow → green).
pub fn hue_matrix(deg: f32) -> [[f32; 3]; 3] {
    let (s, c) = deg.to_radians().sin_cos();
    [
        [0.213 + c * 0.787 - s * 0.213, 0.715 - c * 0.715 - s * 0.715, 0.072 - c * 0.072 + s * 0.928],
        [0.213 - c * 0.213 + s * 0.143, 0.715 + c * 0.285 + s * 0.140, 0.072 - c * 0.072 - s * 0.283],
        [0.213 - c * 0.213 - s * 0.787, 0.715 - c * 0.715 + s * 0.715, 0.072 + c * 0.928 + s * 0.072],
    ]
}

pub fn apply(m: &[[f32; 3]; 3], c: Rgb) -> Rgb {
    let row = |r: &[f32; 3]| (r[0] * c[0] + r[1] * c[1] + r[2] * c[2]).clamp(0.0, 255.0);
    [row(&m[0]), row(&m[1]), row(&m[2])]
}

/// Brighten a colour so its strongest channel is 255 (black stays black).
fn full_value(c: Rgb) -> Rgb {
    let mx = c[0].max(c[1]).max(c[2]);
    if mx < 1.0 {
        c
    } else {
        scale(c, 255.0 / mx)
    }
}

/// The two anchor colours of a themed scene: the saturated `glow` and the bright `core`, plus a
/// `second` hue that accompanies them (fill light, second ribbon). `None` = `Default` (each scene
/// keeps its own signature colours).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tones {
    pub glow: Rgb,
    pub core: Rgb,
    pub second: Rgb,
}

/// Prism hue of the `hue_shift` theme at `phase`: cyan → emerald → gold → crimson → violet → cyan,
/// with the brightest hues (yellow) dimmed a little so the luminance stays even.
pub fn prism(phase: f32) -> Tones {
    let h = 190.0 - hue_shift_deg(phase);
    let g = hsv(h, 0.92, 1.0);
    let luma = 0.2126 * g[0] + 0.7152 * g[1] + 0.0722 * g[2];
    let glow = scale(g, (170.0 / luma.max(1.0)).clamp(0.8, 1.0));
    Tones { glow, core: mix(glow, WHITE, 0.58), second: hsv(h - 70.0, 0.62, 0.86) }
}

pub fn tones(color: LiveColor, accent: [u8; 3], phase: f32) -> Option<Tones> {
    let t = |glow: [u8; 3], core: [u8; 3], second: [u8; 3]| Tones { glow: rgb(glow), core: rgb(core), second: rgb(second) };
    Some(match color {
        LiveColor::Default => return None,
        LiveColor::Borealis => t([0x14, 0xf1, 0x95], [0x6e, 0xe7, 0xff], [0xa8, 0x55, 0xf7]),
        LiveColor::Crimson => t([0xff, 0x2e, 0x63], [0xff, 0x9e, 0xb5], [0xff, 0x8a, 0x3c]),
        LiveColor::Emerald => t([0x10, 0xe8, 0x7a], [0x98, 0xff, 0xd0], [0x00, 0xb4, 0xd8]),
        LiveColor::Violet => t([0xb0, 0x4c, 0xff], [0xe2, 0xb8, 0xff], [0xff, 0x6e, 0xc8]),
        LiveColor::Gold => t([0xff, 0xb7, 0x03], [0xff, 0xe8, 0x9e], [0xff, 0x6a, 0x2a]),
        LiveColor::Accent => {
            let glow = full_value(rgb(accent));
            let second = apply(&hue_matrix(-45.0), scale(glow, 0.85));
            Tones { glow, core: mix(glow, WHITE, 0.55), second }
        }
        LiveColor::HueShift => prism(phase),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_color_parses_round_trips_and_defaults() {
        for c in LiveColor::ALL {
            assert_eq!(LiveColor::parse(c.key()), c);
        }
        assert_eq!(LiveColor::parse(" Hue-Shift "), LiveColor::HueShift);
        assert_eq!(LiveColor::parse("BOREALIS"), LiveColor::Borealis);
        assert_eq!(LiveColor::parse("rainbow"), LiveColor::Default);
        assert_eq!(LiveColor::parse(""), LiveColor::Default);
        assert_eq!(LiveColor::default().key(), "default");
    }

    #[test]
    fn hue_shift_wraps_seamlessly_and_cycles_the_prism() {
        assert!(hue_shift_deg(0.0).abs() < 1e-3);
        assert!(hue_shift_deg(999.999) > 359.9 || hue_shift_deg(999.999) < 0.1);
        // ≈ 14°/s at speed 1 (phase advances 0.45 per second).
        assert!((HUE_DEG_PER_PHASE * 0.45 - 1.944).abs() < 0.05);
        let dom = |c: Rgb| (0..3).max_by(|&a, &b| c[a].total_cmp(&c[b])).unwrap();
        let start = prism(0.0).glow;
        assert!(start[2] > 200.0 && start[1] > 150.0 && start[0] < 60.0, "cyan first: {start:?}");
        // Cyan → green → (gold) → red → blue/violet as the clock runs.
        let step = 1.0 / HUE_DEG_PER_PHASE;
        assert_eq!(dom(prism(60.0 * step).glow), 1, "emerald");
        assert_eq!(dom(prism(190.0 * step).glow), 0, "crimson");
        assert_eq!(dom(prism(280.0 * step).glow), 2, "violet");
    }
}
